//! Screen capture common code: changed-tile maps, the latest-frame hub and
//! the adaptive capture thread. Platform capture backends live in
//! `capture_windows.rs` (pooled GDI DIB BitBlt) and `capture_linux.rs` (X11
//! GetImage); each exposes a `CaptureSession` that returns a `CapturedBuffer`
//! with BGRA pixels.
//!
//! Each captured frame is compared tile-by-tile against the previous frame;
//! changed tiles travel with the frame so the encoder can skip a second
//! full-frame diff. Frames are published through FrameHub.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::app::AppShared;
use crate::monitors::{DisplayLayout, DisplayMode};
use crate::scheduler::TILE_SIZE;

#[cfg(target_os = "windows")]
#[path = "capture_windows.rs"]
mod backend;
#[cfg(target_os = "linux")]
#[path = "capture_linux.rs"]
mod backend;
#[cfg(not(any(target_os = "windows", target_os = "linux")))]
#[path = "capture_unsupported.rs"]
mod backend;

use backend::CaptureSession;

/// Maximum number of capture tiles tracked in a fixed ChangeMap (1024 tiles of
/// 128 px cover up to 4096×4096; larger grids fall back to "all dirty").
pub const MAX_CHANGE_WORDS: usize = 16;
pub const MAX_CHANGE_TILES: usize = MAX_CHANGE_WORDS * 64;

/// Which 128 px tiles differ between two consecutive frames. Fixed size so
/// it travels inside RawFrame without allocating.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChangeMap {
    pub tile_size: u32,
    pub cols: u16,
    pub rows: u16,
    /// Grid was too large to track; treat every tile as dirty.
    pub overflow: bool,
    words: [u64; MAX_CHANGE_WORDS],
}

impl ChangeMap {
    fn grid(width: u32, height: u32, tile_size: u32) -> (u16, u16, bool) {
        let ts = tile_size.max(1);
        let cols = width.div_ceil(ts);
        let rows = height.div_ceil(ts);
        let overflow = cols as usize * rows as usize > MAX_CHANGE_TILES
            || cols > u16::MAX as u32
            || rows > u16::MAX as u32;
        (
            cols.min(u16::MAX as u32) as u16,
            rows.min(u16::MAX as u32) as u16,
            overflow,
        )
    }

    pub fn all(width: u32, height: u32, tile_size: u32) -> Self {
        let (cols, rows, overflow) = Self::grid(width, height, tile_size);
        let mut map = Self {
            tile_size,
            cols,
            rows,
            overflow,
            words: [0; MAX_CHANGE_WORDS],
        };
        if !overflow {
            let count = cols as usize * rows as usize;
            for idx in 0..count {
                map.words[idx >> 6] |= 1u64 << (idx & 63);
            }
        }
        map
    }

    pub fn empty(width: u32, height: u32, tile_size: u32) -> Self {
        let (cols, rows, overflow) = Self::grid(width, height, tile_size);
        Self {
            tile_size,
            cols,
            rows,
            overflow,
            words: [0; MAX_CHANGE_WORDS],
        }
    }

    /// Compare two tightly packed BGRA frames tile by tile.
    pub fn from_diff(prev: &[u8], next: &[u8], width: u32, height: u32, tile_size: u32) -> Self {
        let (cols, rows, overflow) = Self::grid(width, height, tile_size);
        let mut map = Self {
            tile_size,
            cols,
            rows,
            overflow,
            words: [0; MAX_CHANGE_WORDS],
        };
        if overflow {
            return map;
        }
        let ts = tile_size.max(1);
        let stride = width as usize * 4;
        for row in 0..rows as u32 {
            let ty = row * ts;
            let th = (height.saturating_sub(ty)).min(ts);
            for col in 0..cols as u32 {
                let tx = col * ts;
                let tw = (width.saturating_sub(tx)).min(ts);
                let row_bytes = tw as usize * 4;
                let x_off = tx as usize * 4;
                let mut different = false;
                for y in ty..ty + th {
                    let off = y as usize * stride + x_off;
                    let a = &prev[off..off + row_bytes];
                    let b = &next[off..off + row_bytes];
                    if a != b {
                        different = true;
                        break;
                    }
                }
                if different {
                    let idx = (row * cols as u32 + col) as usize;
                    map.words[idx >> 6] |= 1u64 << (idx & 63);
                }
            }
        }
        map
    }

    /// True when the map describes the same tile grid as the stream frame.
    pub fn matches_dimensions(&self, width: u32, height: u32, tile_size: u32) -> bool {
        if self.overflow || self.tile_size != tile_size {
            return false;
        }
        let (cols, rows, overflow) = Self::grid(width, height, tile_size);
        !overflow && self.cols == cols && self.rows == rows
    }

    pub fn any(&self) -> bool {
        self.overflow || self.words.iter().any(|&w| w != 0)
    }

    pub fn count(&self) -> usize {
        if self.overflow {
            self.cols as usize * self.rows as usize
        } else {
            self.words.iter().map(|w| w.count_ones() as usize).sum()
        }
    }

    pub fn contains(&self, idx: usize) -> bool {
        if self.overflow {
            return idx < self.cols as usize * self.rows as usize;
        }
        if idx >= MAX_CHANGE_TILES {
            return false;
        }
        self.words[idx >> 6] & (1u64 << (idx & 63)) != 0
    }

    pub fn set(&mut self, idx: usize) {
        if self.overflow {
            return;
        }
        if idx < MAX_CHANGE_TILES && (idx as u32) < self.cols as u32 * self.rows as u32 {
            self.words[idx >> 6] |= 1u64 << (idx & 63);
        } else {
            self.overflow = true;
        }
    }

    pub fn clear(&mut self, idx: usize) {
        if idx < MAX_CHANGE_TILES {
            self.words[idx >> 6] &= !(1u64 << (idx & 63));
        }
    }

    /// Union another map with the same tile grid into this one.
    pub fn or(&mut self, other: &Self) {
        if other.overflow {
            self.overflow = true;
            return;
        }
        for (a, b) in self.words.iter_mut().zip(other.words.iter()) {
            *a |= *b;
        }
    }

    /// Map dirty tiles from this source grid into a destination grid after a
    /// width/height scale. Every destination tile overlapped by a dirty source
    /// tile is marked (conservative: a later per-tile comparison drops false
    /// positives). Returns false when the grids cannot be mapped (overflow or
    /// mismatched dimensions/tile size), in which case the caller should treat
    /// every destination tile as dirty.
    pub fn remap_scaled_into(
        &self,
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
        dst: &mut Self,
    ) -> bool {
        let ts = self.tile_size.max(1);
        if ts != dst.tile_size.max(1)
            || src_w == 0
            || src_h == 0
            || dst_w == 0
            || dst_h == 0
            || self.overflow
        {
            return false;
        }
        let src_cols = src_w.div_ceil(ts) as usize;
        let src_rows = src_h.div_ceil(ts) as usize;
        if src_cols > u16::MAX as usize
            || src_rows > u16::MAX as usize
            || src_cols != self.cols as usize
            || src_rows != self.rows as usize
        {
            return false;
        }
        // A destination map with overflow already means "all dirty".
        if dst.overflow {
            return true;
        }
        let cols = dst.cols as usize;
        let rows = dst.rows as usize;
        if cols == 0 || rows == 0 {
            return true;
        }
        let tile_count = cols.saturating_mul(rows).min(MAX_CHANGE_TILES);
        let denom_x = src_w as u64 * ts as u64;
        let denom_y = src_h as u64 * ts as u64;
        for (word_idx, &word) in self.words.iter().enumerate() {
            let mut bits = word;
            while bits != 0 {
                let bit = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let idx = word_idx * 64 + bit;
                let col = idx % src_cols;
                let row = idx / src_cols;
                if row >= src_rows {
                    continue;
                }
                let sx0 = (col as u64 * ts as u64).min(src_w as u64);
                let sx1 = ((col as u64 + 1) * ts as u64).min(src_w as u64);
                let sy0 = (row as u64 * ts as u64).min(src_h as u64);
                let sy1 = ((row as u64 + 1) * ts as u64).min(src_h as u64);
                if sx0 >= sx1 || sy0 >= sy1 {
                    continue;
                }
                let dx0 = (sx0 * dst_w as u64 / denom_x) as usize;
                let dx1 = (sx1 * dst_w as u64).div_ceil(denom_x) as usize;
                let dy0 = (sy0 * dst_h as u64 / denom_y) as usize;
                let dy1 = (sy1 * dst_h as u64).div_ceil(denom_y) as usize;
                for dy in dy0.min(rows)..dy1.min(rows) {
                    for dx in dx0.min(cols)..dx1.min(cols) {
                        let di = dy * cols + dx;
                        if di < MAX_CHANGE_TILES && di < tile_count {
                            dst.words[di >> 6] |= 1u64 << (di & 63);
                        } else {
                            dst.overflow = true;
                            return true;
                        }
                    }
                }
            }
        }
        true
    }

    pub fn indices_into(&self, out: &mut Vec<usize>) {
        out.clear();
        if self.overflow {
            let count = self.cols as usize * self.rows as usize;
            out.extend(0..count);
            return;
        }
        for (word_idx, &word) in self.words.iter().enumerate() {
            let mut w = word;
            while w != 0 {
                let bit = w.trailing_zeros() as usize;
                out.push(word_idx * 64 + bit);
                w &= w - 1;
            }
        }
    }
}

/// A captured display frame, tightly packed BGRA (4 bytes per pixel).
pub struct RawFrame {
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub captured_at: Instant,
    /// Tiles that changed relative to the previously captured frame (plus any
    /// skipped frames carried by FrameHub). None for unknown provenance.
    pub changes: Option<ChangeMap>,
    storage: FrameStorage,
}

enum FrameStorage {
    Owned(Arc<Vec<u8>>),
    Captured(Arc<backend::CapturedBuffer>),
}

impl RawFrame {
    pub fn pixels(&self) -> &[u8] {
        match &self.storage {
            FrameStorage::Owned(v) => v.as_slice(),
            FrameStorage::Captured(surface) => surface.bytes(),
        }
    }
}

/// What woke the pipeline.
pub enum StreamWork {
    Frame {
        frame: Arc<RawFrame>,
        keyframe: bool,
    },
    Keyframe,
    Timeout,
    Shutdown,
}

struct FrameHubState {
    latest: Option<Arc<RawFrame>>,
    next_seq: u64,
    keyframe_requested: bool,
    /// A keyframe request wants a fresh capture even if the screen is static.
    force_capture: bool,
    /// Sequence number last handed to the pipeline; frames newer than this
    /// were never seen and their change maps are carried into the next frame.
    taken_seq: u64,
    /// Previous owned frame used only by tests/benchmarks calling publish(Vec).
    owned_prev: Option<(u32, u32, Arc<Vec<u8>>)>,
    shutdown: bool,
}

/// Latest-frame mailbox between capture and encoder, with coalesced keyframe
/// and shutdown signalling.
pub struct FrameHub {
    state: Mutex<FrameHubState>,
    cv: Condvar,
}

impl FrameHub {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(FrameHubState {
                latest: None,
                next_seq: 1,
                keyframe_requested: false,
                force_capture: false,
                taken_seq: 0,
                owned_prev: None,
                shutdown: false,
            }),
            cv: Condvar::new(),
        }
    }

    /// Publish an owned BGRA frame (tests, benchmarks, synthetic fixtures).
    /// Change tiles are computed against the previously published owned frame.
    pub fn publish(&self, width: u32, height: u32, bgra: Vec<u8>) -> Arc<RawFrame> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let bytes = Arc::new(bgra);
        let changes = match &st.owned_prev {
            Some((pw, ph, prev)) if *pw == width && *ph == height && prev.len() == bytes.len() => {
                ChangeMap::from_diff(prev, &bytes, width, height, TILE_SIZE)
            }
            _ => ChangeMap::all(width, height, TILE_SIZE),
        };
        st.owned_prev = Some((width, height, bytes.clone()));
        let mut changes = changes;
        self.publish_frame(
            st,
            width,
            height,
            FrameStorage::Owned(bytes),
            Some(&mut changes),
        )
    }

    /// Publish a pooled capture surface together with its changed-tile map.
    fn publish_captured(
        &self,
        width: u32,
        height: u32,
        surface: Arc<backend::CapturedBuffer>,
        mut changes: ChangeMap,
    ) -> Arc<RawFrame> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.publish_frame(
            st,
            width,
            height,
            FrameStorage::Captured(surface),
            Some(&mut changes),
        )
    }

    fn publish_frame(
        &self,
        mut st: std::sync::MutexGuard<'_, FrameHubState>,
        width: u32,
        height: u32,
        storage: FrameStorage,
        changes: Option<&mut ChangeMap>,
    ) -> Arc<RawFrame> {
        // If an unconsumed frame is being replaced, its changed tiles were
        // never seen by the pipeline: merge them into the new frame's map.
        let changes = changes.map(|ch| {
            let same_grid = ch.matches_dimensions(width, height, TILE_SIZE);
            let mut overflow_all = false;
            if let Some(old) = st.latest.as_ref() {
                if old.seq > st.taken_seq {
                    if let Some(old_ch) = old.changes.as_ref() {
                        if same_grid && old_ch.matches_dimensions(width, height, TILE_SIZE) {
                            ch.or(old_ch);
                        } else {
                            overflow_all = true;
                        }
                    }
                }
            }
            if overflow_all {
                ChangeMap::all(width, height, TILE_SIZE)
            } else {
                *ch
            }
        });
        let seq = st.next_seq.max(1);
        st.next_seq = seq.wrapping_add(1).max(1);
        let frame = Arc::new(RawFrame {
            seq,
            width,
            height,
            changes,
            captured_at: Instant::now(),
            storage,
        });
        st.latest = Some(frame.clone());
        drop(st);
        self.cv.notify_all();
        frame
    }

    pub fn latest(&self) -> Option<Arc<RawFrame>> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .latest
            .clone()
    }

    /// Drop the buffered raw frame so idle sleep holds no full-screen buffer.
    pub fn clear_latest(&self) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).latest = None;
    }

    /// Ask the encoder to emit a self-contained full frame even if nothing
    /// changed, and ask capture to produce a fresh frame right away.
    pub fn request_keyframe(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.keyframe_requested = true;
        st.force_capture = true;
        drop(st);
        self.cv.notify_all();
    }

    /// True while a keyframe request needs a fresh (possibly unchanged) capture.
    pub fn force_pending(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .force_capture
    }

    /// Capture consumes the forced-capture request on the next tick.
    fn take_force_capture(&self) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::replace(&mut st.force_capture, false)
    }

    pub fn request_shutdown(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.shutdown = true;
        drop(st);
        self.cv.notify_all();
    }

    pub fn is_shutdown(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .shutdown
    }

    /// Block until a frame newer than last_seen is available, a keyframe is
    /// requested, shutdown begins, or timeout elapses.
    pub fn wait_for_work(&self, last_seen: u64, timeout: Duration) -> StreamWork {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if st.shutdown {
                return StreamWork::Shutdown;
            }
            let new_frame = st.latest.as_ref().filter(|f| f.seq > last_seen).cloned();
            let keyframe = st.keyframe_requested;
            if new_frame.is_some() || keyframe {
                st.keyframe_requested = false;
                return match new_frame {
                    Some(frame) => {
                        st.taken_seq = frame.seq;
                        StreamWork::Frame { frame, keyframe }
                    }
                    None => StreamWork::Keyframe,
                };
            }
            let (guard, result) = self
                .cv
                .wait_timeout(st, timeout)
                .unwrap_or_else(|e| e.into_inner());
            st = guard;
            if result.timed_out() {
                let still_nothing = !st.shutdown
                    && !st.keyframe_requested
                    && st.latest.as_ref().is_none_or(|f| f.seq <= last_seen);
                if still_nothing {
                    return StreamWork::Timeout;
                }
            }
        }
    }
}

impl Default for FrameHub {
    fn default() -> Self {
        Self::new()
    }
}

/// How soon the next capture should run.
///
/// - While pointer input samples are arriving (fresh pen sample or fresh OS
///   cursor movement): the fast active cadence. Pen input wakes capture
///   immediately and cursor motion is detected by the cursor poll, so this
///   only bounds how soon after a burst sample the next capture can run.
/// - While a stream client is connected and the screen is changing: the preset cadence.
/// - Static screen with a client: a relaxed 100 ms poll (backing off once the
///   fresh input window ends so a paused pen does not keep BitBlt at 250 Hz);
///   the real cursor is still polled more often so motion wakes capture at once.
/// - No client: 120 ms (250 ms while the desktop window is hidden in the tray),
///   plus an immediate capture whenever a keyframe/wake is requested.
fn desired_interval(
    shared: &AppShared,
    pointer_input_fresh: bool,
    recent_change: bool,
) -> Duration {
    let q = shared.current_quality();
    if pointer_input_fresh {
        return Duration::from_millis(q.active_interval_ms());
    }
    if shared.clients.load(Ordering::Relaxed) == 0 {
        return if shared.is_ui_visible() {
            Duration::from_millis(120)
        } else {
            Duration::from_millis(250)
        };
    }
    if recent_change {
        Duration::from_millis(q.idle_interval_ms())
    } else {
        Duration::from_millis(100)
    }
}

const RECENT_CHANGE_WINDOW: Duration = Duration::from_millis(900);
/// Pointer samples arriving within this age keep capture on the fast active
/// cadence. Older samples still act as pen focus for the scheduler, but no
/// longer force rapid whole-screen polling by themselves.
pub(crate) const PEN_INPUT_RECENT_MS: u64 = 24;
/// Real-cursor movement within this age keeps capture on the fast cadence.
pub(crate) const CURSOR_INPUT_RECENT_MS: u64 = 32;
/// How often the capture thread samples the real OS cursor while a stream
/// client is connected, so mouse motion on a static screen wakes capture
/// immediately instead of waiting for the relaxed 100 ms idle poll.
const CURSOR_POLL_MS: u64 = 8;

pub(crate) fn pointer_input_fresh(shared: &AppShared) -> bool {
    let pen = shared.input.pen_snapshot();
    if pen.active && pen.age_ms <= PEN_INPUT_RECENT_MS {
        return true;
    }
    let cursor = shared.input.cursor_snapshot();
    cursor.active && cursor.age_ms <= CURSOR_INPUT_RECENT_MS
}

/// Compose per-monitor BGRA captures into the side-by-side canvas described
/// by `layout`. Panels are placed at their canvas rectangles (top-aligned);
/// uncovered canvas below shorter displays is opaque black.
pub(crate) fn compose_side_by_side(
    layout: &DisplayLayout,
    sources: &[&[u8]],
    out: &mut Vec<u8>,
) -> Result<(), String> {
    if layout.panels.is_empty() {
        return Err("no display panels to compose".into());
    }
    if layout.panels.len() != sources.len() {
        return Err(format!(
            "expected {} panel captures, got {}",
            layout.panels.len(),
            sources.len()
        ));
    }
    let canvas_w = layout.width as usize;
    let canvas_h = layout.height as usize;
    let needed = canvas_w
        .checked_mul(canvas_h)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| "composite canvas is too large".to_owned())?;
    out.clear();
    out.resize(needed, 0);
    for pixel in out.chunks_exact_mut(4) {
        pixel[3] = 255;
    }
    for (i, panel) in layout.panels.iter().enumerate() {
        let pw = panel.width as usize;
        let ph = panel.height as usize;
        let row_bytes = pw * 4;
        let src_needed = pw
            .checked_mul(ph)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| format!("panel {i} is too large"))?;
        let src = sources[i];
        if src.len() < src_needed {
            return Err(format!(
                "panel {i} capture too small ({} < {src_needed})",
                src.len()
            ));
        }
        let px = panel.x as usize;
        let py = panel.y as usize;
        if px + pw > canvas_w || py + ph > canvas_h {
            return Err(format!("panel {i} lies outside the composite canvas"));
        }
        for row in 0..ph {
            let dst_off = ((py + row) * canvas_w + px) * 4;
            let src_off = row * row_bytes;
            out[dst_off..dst_off + row_bytes].copy_from_slice(&src[src_off..src_off + row_bytes]);
        }
    }
    Ok(())
}

fn layout_capture_status(layout: &DisplayLayout) -> String {
    match layout.mode {
        DisplayMode::Single => layout
            .panels
            .first()
            .map(|p| format!("{} · capturing", p.monitor.label()))
            .unwrap_or_else(|| "Capturing".into()),
        DisplayMode::SideBySide => format!(
            "Side by side · {} display{} · capturing",
            layout.panels.len(),
            if layout.panels.len() == 1 { "" } else { "s" }
        ),
    }
}

/// Capture thread entry point. Recreates platform capture resources when the
/// selected display mode/monitor changes, composes side-by-side panels when
/// enabled, publishes only frames whose pixels changed (or forced keyframes),
/// and stops when AppShared::shutdown is requested.
pub fn run_capture(shared: Arc<AppShared>) {
    let mut current_key: Option<(DisplayMode, usize)> = None;
    let mut layout: Option<DisplayLayout> = None;
    let mut sessions: Vec<CaptureSession> = Vec::new();
    let mut last_published: Option<Arc<RawFrame>> = None;
    let mut last_change = Instant::now() - Duration::from_secs(5);
    let mut frames_in_window: u64 = 0;
    let mut window_start = Instant::now();
    let mut last_capture_at = Instant::now() - Duration::from_secs(1);
    let mut next_frame_at = Instant::now();
    let mut wake_seen = shared.capture_wake_epoch();

    loop {
        if shared.shutdown.load(Ordering::Acquire) {
            break;
        }
        if shared.is_sleeping() {
            // Idle sleep: release the screen DC, DIB pool and last raw frame, then
            // block until a client connects again or the app shuts down.
            sessions.clear();
            current_key = None;
            layout = None;
            last_published = None;
            shared.capture_fps_x10.store(0, Ordering::Relaxed);
            if shared.park_buffer() {
                crate::app::trim_working_set();
                shared.wait_while_sleeping();
            }
            let resume = Instant::now();
            last_change = resume - Duration::from_secs(5);
            last_capture_at = resume - Duration::from_secs(1);
            next_frame_at = resume;
            frames_in_window = 0;
            window_start = resume;
            continue;
        }
        if !shared.is_capture_demanded() {
            // Hidden window and no tablet: nobody consumes frames. Release the
            // screen DC, DIB pool and buffered frame, then park until a client
            // connects or the desktop window becomes visible again.
            sessions.clear();
            current_key = None;
            layout = None;
            last_published = None;
            shared.frames.clear_latest();
            shared.capture_fps_x10.store(0, Ordering::Relaxed);
            crate::app::trim_working_set();
            shared.wait_for_capture_demand();
            let resume = Instant::now();
            last_change = resume - Duration::from_secs(5);
            last_capture_at = resume - Duration::from_secs(1);
            next_frame_at = resume;
            frames_in_window = 0;
            window_start = resume;
            continue;
        }
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(window_start);
        if elapsed >= Duration::from_millis(1000) {
            let fps_x10 =
                (frames_in_window as u128 * 10_000 / elapsed.as_millis().max(1) as u128) as u32;
            shared.capture_fps_x10.store(fps_x10, Ordering::Relaxed);
            frames_in_window = 0;
            window_start = now;
        }

        let wanted = shared.display_signature();
        if current_key != Some(wanted) {
            current_key = Some(wanted);
            sessions.clear();
            layout = None;
            last_published = None;
            last_change = now - Duration::from_secs(5);
            let Some(new_layout) = shared.current_layout() else {
                current_key = None;
                shared.set_capture_error("No display is available to capture");
                std::thread::sleep(Duration::from_millis(200));
                continue;
            };
            let mut init_error = None;
            for panel in &new_layout.panels {
                match CaptureSession::new(&panel.monitor) {
                    Ok(sess) => sessions.push(sess),
                    Err(err) => {
                        init_error = Some(err);
                        break;
                    }
                }
            }
            if let Some(err) = init_error {
                sessions.clear();
                current_key = None;
                shared.set_capture_error(format!("Capture init failed: {err}"));
                std::thread::sleep(Duration::from_millis(250));
                continue;
            }
            shared.set_capture_status(layout_capture_status(&new_layout));
            layout = Some(new_layout);
            last_capture_at = Instant::now() - Duration::from_secs(1);
            next_frame_at = Instant::now();
        }

        // Sample the real OS cursor (read-only) for hot-tile scheduling and
        // capture wake. With a client connected the light cursor poll runs
        // between captures so mouse motion on a static screen triggers an
        // immediate capture; without one the normal cadence is enough.
        let cursor_now = Instant::now();
        let has_stream_clients = shared.stream_tx.receiver_count() > 0;
        let mut cursor_moved = false;
        if let (Some(sess), Some(active_layout)) = (sessions.first(), layout.as_ref()) {
            cursor_moved = shared
                .input
                .update_cursor_position_layout(active_layout, sess.cursor_position());
        }
        if cursor_moved && has_stream_clients && cursor_now < next_frame_at {
            next_frame_at = cursor_now;
        }

        // Conditions can become more urgent while we sleep (pen touch, cursor
        // motion, a new client, or a forced keyframe frame); pull the next
        // capture earlier.
        if !sessions.is_empty() {
            let recent = now.saturating_duration_since(last_change) < RECENT_CHANGE_WINDOW;
            let desired = desired_interval(&shared, pointer_input_fresh(&shared), recent);
            let candidate = last_capture_at + desired;
            if candidate < next_frame_at {
                next_frame_at = candidate;
            }
            if shared.frames.force_pending() && next_frame_at > now {
                next_frame_at = now;
            }
        }

        let now = Instant::now();
        if now < next_frame_at {
            // Sleep until the next scheduled capture, wake early when pointer
            // input/keyframe/visibility asks for one sooner, and keep a light
            // cursor poll cadence while clients are streaming.
            let mut wait_for = next_frame_at - now;
            if has_stream_clients && !sessions.is_empty() {
                wait_for = wait_for.min(Duration::from_millis(CURSOR_POLL_MS));
            }
            wake_seen = shared.wait_capture_wake(wake_seen, wait_for);
            continue;
        }

        let Some(active_layout) = layout.as_ref() else {
            continue;
        };
        if sessions.is_empty() {
            continue;
        }
        let tick_start = Instant::now();
        last_capture_at = tick_start;
        if active_layout.mode == DisplayMode::Single {
            let Some(sess) = sessions.first() else {
                continue;
            };
            let surface = match sess.capture() {
                Ok(Some(surface)) => surface,
                Ok(None) => {
                    // All pooled surfaces are in flight (pipeline is behind): drop
                    // this tick without consuming a pending forced-capture request.
                    next_frame_at = Instant::now() + Duration::from_millis(3);
                    continue;
                }
                Err(err) => {
                    shared.set_capture_error(format!("Capture failed: {err}"));
                    next_frame_at = Instant::now() + Duration::from_millis(250);
                    continue;
                }
            };
            // Consume the forced-capture flag only after a frame was captured, so a
            // skipped or failed tick can never lose a wake-up/keyframe request.
            let forced = shared.frames.take_force_capture();
            frames_in_window += 1;
            let changes = match last_published
                .as_ref()
                .filter(|f| f.width == active_layout.width && f.height == active_layout.height)
            {
                Some(prev) => ChangeMap::from_diff(
                    prev.pixels(),
                    surface.bytes(),
                    active_layout.width,
                    active_layout.height,
                    TILE_SIZE,
                ),
                None => ChangeMap::all(active_layout.width, active_layout.height, TILE_SIZE),
            };
            let changed = changes.any();
            if changed || forced {
                last_change = Instant::now();
                let frame = shared.frames.publish_captured(
                    active_layout.width,
                    active_layout.height,
                    surface,
                    changes,
                );
                last_published = Some(frame);
                let had_error = shared
                    .capture_error
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_some();
                if had_error {
                    shared.set_capture_status(layout_capture_status(active_layout));
                }
            }
            // If unchanged and not forced, dropping the surface returns it to the pool.
        } else {
            // Side by side: capture every panel, then compose into one canvas.
            let mut surfaces = Vec::with_capacity(sessions.len());
            let mut busy = false;
            let mut failed = false;
            for sess in &sessions {
                match sess.capture() {
                    Ok(Some(surface)) => surfaces.push(surface),
                    Ok(None) => {
                        busy = true;
                        break;
                    }
                    Err(err) => {
                        shared.set_capture_error(format!("Capture failed: {err}"));
                        next_frame_at = Instant::now() + Duration::from_millis(250);
                        failed = true;
                        break;
                    }
                }
            }
            if failed {
                continue;
            }
            if busy {
                next_frame_at = Instant::now() + Duration::from_millis(3);
                continue;
            }
            // Consume the forced-capture flag only after every panel was captured.
            let forced = shared.frames.take_force_capture();
            frames_in_window += 1;
            let sources: Vec<&[u8]> = surfaces.iter().map(|s| s.bytes()).collect();
            let mut composed = Vec::new();
            if let Err(err) = compose_side_by_side(active_layout, &sources, &mut composed) {
                shared.set_capture_error(format!("Compose failed: {err}"));
                next_frame_at = Instant::now() + Duration::from_millis(250);
                continue;
            }
            let changes = match last_published
                .as_ref()
                .filter(|f| f.width == active_layout.width && f.height == active_layout.height)
            {
                Some(prev) => ChangeMap::from_diff(
                    prev.pixels(),
                    &composed,
                    active_layout.width,
                    active_layout.height,
                    TILE_SIZE,
                ),
                None => ChangeMap::all(active_layout.width, active_layout.height, TILE_SIZE),
            };
            let changed = changes.any();
            if changed || forced {
                last_change = Instant::now();
                let frame =
                    shared
                        .frames
                        .publish(active_layout.width, active_layout.height, composed);
                last_published = Some(frame);
                let had_error = shared
                    .capture_error
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_some();
                if had_error {
                    shared.set_capture_status(layout_capture_status(active_layout));
                }
            }
        }
        let spent = tick_start.elapsed();
        let recent = last_change.elapsed() < RECENT_CHANGE_WINDOW;
        let interval = desired_interval(&shared, pointer_input_fresh(&shared), recent);
        next_frame_at = tick_start + interval.max(spent);
    }
    shared.capture_fps_x10.store(0, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn change_map_marks_changed_tiles_and_supports_union_and_clear() {
        let (w, h) = (300u32, 140u32); // 3 cols x 2 rows => 6 tiles
        let a = vec![0u8; (w * h * 4) as usize];
        let mut b = a.clone();
        assert!(!ChangeMap::from_diff(&a, &b, w, h, TILE_SIZE).any());
        let idx = ((130 * w + 280) * 4) as usize; // tile (col 2, row 1) => index 5
        b[idx] = 255;
        let map = ChangeMap::from_diff(&a, &b, w, h, TILE_SIZE);
        assert!(map.any());
        assert_eq!(map.count(), 1);
        assert!(map.contains(5));
        assert!(!map.contains(0));
        assert!(map.matches_dimensions(w, h, TILE_SIZE));
        assert!(!map.matches_dimensions(512, 256, TILE_SIZE));
        let mut indices = Vec::new();
        map.indices_into(&mut indices);
        assert_eq!(indices, vec![5]);

        let mut union = ChangeMap::empty(w, h, TILE_SIZE);
        union.set(0);
        union.or(&map);
        indices.clear();
        union.indices_into(&mut indices);
        assert_eq!(indices, vec![0, 5]);
        union.clear(0);
        union.clear(5);
        assert!(!union.any());

        let all = ChangeMap::all(w, h, TILE_SIZE);
        assert_eq!(all.count(), 6);
    }

    #[test]
    fn hub_coalesces_frames_and_reports_newest() {
        let hub = FrameHub::new();
        let f1 = hub.publish(2, 1, vec![1; 8]);
        let f2 = hub.publish(2, 1, vec![2; 8]);
        assert_eq!(f1.seq, 1);
        assert_eq!(f2.seq, 2);
        match hub.wait_for_work(0, Duration::from_millis(10)) {
            StreamWork::Frame { frame, keyframe } => {
                assert_eq!(frame.seq, 2);
                assert_eq!(frame.pixels(), &vec![2; 8]);
                assert!(!keyframe);
            }
            _ => panic!("expected frame"),
        }
        match hub.wait_for_work(2, Duration::from_millis(5)) {
            StreamWork::Timeout => {}
            _ => panic!("expected timeout"),
        }
    }

    #[test]
    fn hub_carries_unconsumed_change_tiles_into_the_next_frame() {
        let (w, h) = (256u32, 128u32); // 2x1 tiles of 128 px
        let base = vec![0u8; (w * h * 4) as usize];
        let hub = FrameHub::new();
        hub.publish(w, h, base.clone());
        assert!(matches!(
            hub.wait_for_work(0, Duration::from_millis(5)),
            StreamWork::Frame { .. }
        ));

        // Frame B changes tile 0; it is never consumed before frame C arrives.
        let mut b = base.clone();
        for i in 0..128 * 4 {
            b[i] = 10;
        }
        hub.publish(w, h, b.clone());
        // Frame C changes tile 1 relative to B. The pipeline last saw the base
        // frame, so C must report both tile 0 (carried) and tile 1.
        let mut c = b.clone();
        let tile1 = 128 * 4;
        for i in tile1..tile1 + 128 * 4 {
            c[i] = 20;
        }
        let fc = hub.publish(w, h, c);
        match hub.wait_for_work(1, Duration::from_millis(5)) {
            StreamWork::Frame { frame, .. } => {
                assert_eq!(frame.seq, fc.seq);
                let ch = frame.changes.expect("changes");
                assert!(ch.contains(0), "unconsumed tile 0 change must be carried");
                assert!(ch.contains(1), "new tile 1 change must be present");
            }
            _ => panic!("expected frame"),
        }
    }

    #[test]
    fn hub_delivers_keyframe_without_new_frame_and_shutdown() {
        let hub = FrameHub::new();
        hub.publish(2, 1, vec![7; 8]);
        assert!(matches!(
            hub.wait_for_work(0, Duration::from_millis(5)),
            StreamWork::Frame { .. }
        ));
        hub.request_keyframe();
        assert!(hub.force_pending(), "keyframe requests a fresh capture");
        assert!(matches!(
            hub.wait_for_work(1, Duration::from_millis(5)),
            StreamWork::Keyframe
        ));
        // The request was consumed, but the forced capture remains until capture takes it.
        assert!(matches!(
            hub.wait_for_work(1, Duration::from_millis(5)),
            StreamWork::Timeout
        ));
        assert!(hub.take_force_capture());
        assert!(!hub.take_force_capture());
        // A request arriving together with a new frame is reported as a keyframe frame.
        hub.request_keyframe();
        let _ = hub.take_force_capture();
        hub.publish(2, 1, vec![8; 8]);
        match hub.wait_for_work(1, Duration::from_millis(5)) {
            StreamWork::Frame { frame, keyframe } => {
                assert_eq!(frame.seq, 2);
                assert!(keyframe);
            }
            _ => panic!("expected keyframe frame"),
        }
        hub.publish(2, 1, vec![9; 8]);
        hub.request_shutdown();
        assert!(matches!(
            hub.wait_for_work(0, Duration::from_millis(5)),
            StreamWork::Shutdown
        ));
    }

    #[test]
    fn hub_clear_latest_frees_the_buffer_without_disturbing_sequence_numbers() {
        let hub = FrameHub::new();
        let first = hub.publish(2, 1, vec![1; 8]);
        assert!(hub.latest().is_some());
        hub.clear_latest();
        assert!(hub.latest().is_none());
        assert!(matches!(
            hub.wait_for_work(first.seq, Duration::from_millis(5)),
            StreamWork::Timeout
        ));
        let next = hub.publish(2, 1, vec![2; 8]);
        assert_eq!(next.seq, first.seq + 1);
    }

    #[test]
    fn hub_starts_publishing_at_seq_one_or_recovers_from_zero() {
        let hub = FrameHub::new();
        {
            let mut st = hub.state.lock().unwrap();
            st.next_seq = 0;
        }
        let f = hub.publish(1, 1, vec![0; 4]);
        assert_eq!(f.seq, 1);
    }

    #[test]
    fn remap_scaled_marks_destination_tiles_overlapping_dirty_source_tiles() {
        // 1920x1080 -> 1440x810 (scale 0.75): source tile (1,1) spans
        // x 128..256 / y 128..256, which becomes 96..192 -> dest tiles 0 and 1
        // in both axes (2x2 tiles). Destination grid is 12x7.
        let mut src = ChangeMap::empty(1920, 1080, TILE_SIZE);
        src.set(1 * 15 + 1);
        let mut dst = ChangeMap::empty(1440, 810, TILE_SIZE);
        assert!(src.remap_scaled_into(1920, 1080, 1440, 810, &mut dst));
        let mut indices = Vec::new();
        dst.indices_into(&mut indices);
        indices.sort_unstable();
        assert_eq!(indices, vec![0, 1, 12, 13]);

        // A source tile that lands inside one destination tile maps to
        // exactly that tile: source (7,4) -> x 672..768, y 384..480 -> dest
        // tile (5,3) (x 640..768, y 384..512).
        let mut src = ChangeMap::empty(1920, 1080, TILE_SIZE);
        src.set(4 * 15 + 7);
        let mut dst = ChangeMap::empty(1440, 810, TILE_SIZE);
        assert!(src.remap_scaled_into(1920, 1080, 1440, 810, &mut dst));
        dst.indices_into(&mut indices);
        assert_eq!(indices, vec![3 * 12 + 5]);

        // Unsupported source grids report failure so the caller marks all.
        let mut dst = ChangeMap::empty(1440, 810, TILE_SIZE);
        assert!(!src.remap_scaled_into(800, 600, 1440, 810, &mut dst));
        let overflow = ChangeMap::all(5000, 5000, TILE_SIZE);
        assert!(!overflow.remap_scaled_into(5000, 5000, 1440, 810, &mut dst));
    }

    #[test]
    fn fresh_pointer_input_uses_fast_cadence_then_backs_off_to_idle() {
        use crate::app::Quality;
        use crate::input::{MouseButton, PointerAction, PointerKind};

        let monitor = crate::monitors::MonitorInfo {
            index: 0,
            device: "TEST".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            primary: true,
        };
        let shared = AppShared::new_live(
            vec![monitor.clone()],
            "TESTAB".into(),
            0,
            "127.0.0.1".into(),
            Quality::Balanced,
            0,
            false,
        );
        shared.client_connected();
        assert_eq!(
            desired_interval(&shared, pointer_input_fresh(&shared), false),
            Duration::from_millis(100),
            "static screen waits for the relaxed poll"
        );
        assert_eq!(
            desired_interval(&shared, pointer_input_fresh(&shared), true),
            Duration::from_millis(33),
            "recent screen changes use the preset idle cadence"
        );
        // input_enabled=false still updates the pen tracker without touching
        // the real OS mouse sink.
        shared.input.handle_pointer(
            1,
            PointerAction::Down,
            0.5,
            0.5,
            MouseButton::Left,
            PointerKind::Pen,
            0.5,
            &monitor,
        );
        assert!(pointer_input_fresh(&shared));
        assert_eq!(
            desired_interval(&shared, pointer_input_fresh(&shared), false),
            Duration::from_millis(4),
            "fresh pointer samples wake capture on the fast cadence"
        );

        // Real OS cursor motion (fed synthetically here, no OS injection) also
        // drives the fast cadence; a stationary cursor does not.
        let cursor_shared = AppShared::new_live(
            vec![monitor.clone()],
            "TESTAB".into(),
            0,
            "127.0.0.1".into(),
            Quality::Balanced,
            0,
            false,
        );
        cursor_shared.client_connected();
        assert!(
            cursor_shared
                .input
                .update_cursor_position(&monitor, Some((100, 100)))
        );
        assert!(pointer_input_fresh(&cursor_shared));
        assert_eq!(
            desired_interval(&cursor_shared, pointer_input_fresh(&cursor_shared), false),
            Duration::from_millis(4),
            "fresh cursor movement uses the fast cadence"
        );
        assert!(
            !cursor_shared
                .input
                .update_cursor_position(&monitor, Some((100, 100)))
        );
        // A cursor outside the selected monitor is not an active focus.
        assert!(
            !cursor_shared.input.update_cursor_position(
                &monitor,
                Some((monitor.x + monitor.width as i32 + 5, 100))
            )
        );
        assert!(!cursor_shared.input.cursor_snapshot().active);
        assert!(!pointer_input_fresh(&cursor_shared));
    }

    #[test]
    fn side_by_side_composition_places_panels_and_pads_shorter_display() {
        let left = crate::monitors::MonitorInfo {
            index: 0,
            device: "LEFT".into(),
            x: 0,
            y: 0,
            width: 2,
            height: 2,
            primary: true,
        };
        let right = crate::monitors::MonitorInfo {
            index: 1,
            device: "RIGHT".into(),
            x: 2,
            y: 0,
            width: 2,
            height: 3,
            primary: false,
        };
        let layout = DisplayLayout::side_by_side(&[right, left]);
        assert_eq!(layout.width, 4);
        assert_eq!(layout.height, 3);
        assert_eq!(layout.panels[0].monitor.index, 0);
        assert_eq!(layout.panels[0].x, 0);
        assert_eq!(layout.panels[1].monitor.index, 1);
        assert_eq!(layout.panels[1].x, 2);

        let left_src = vec![10u8, 20, 30, 255].repeat(2 * 2);
        let right_src = vec![40u8, 50, 60, 255].repeat(2 * 3);
        let mut out = Vec::new();
        compose_side_by_side(&layout, &[&left_src, &right_src], &mut out).unwrap();
        assert_eq!(out.len(), 4 * 3 * 4);
        let px = |x: usize, y: usize| -> [u8; 4] {
            let o = (y * 4 + x) * 4;
            [out[o], out[o + 1], out[o + 2], out[o + 3]]
        };
        assert_eq!(px(0, 0), [10, 20, 30, 255]);
        assert_eq!(px(1, 1), [10, 20, 30, 255]);
        // Shorter left panel: uncovered bottom row is opaque black.
        assert_eq!(px(0, 2), [0, 0, 0, 255]);
        assert_eq!(px(1, 2), [0, 0, 0, 255]);
        // Right panel spans all three rows.
        assert_eq!(px(2, 0), [40, 50, 60, 255]);
        assert_eq!(px(3, 2), [40, 50, 60, 255]);

        assert!(compose_side_by_side(&layout, &[&left_src], &mut out).is_err());
        assert!(compose_side_by_side(&layout, &[&[0u8; 4], &right_src], &mut out).is_err());
    }
}
