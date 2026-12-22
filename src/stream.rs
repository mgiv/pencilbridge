//! Screen-stream encoder: resize, tile diffing, pen-prioritised scheduling,
//! SIMD-accelerated JPEG encoding (TurboJPEG) and a throttled desktop preview.
//!
//! Buffer design:
//! - Native streams (source resolution == stream resolution, e.g. 1080p Crisp
//!   on a 1080p display) encode JPEG straight from the pooled capture surface
//!   with zero resize and zero frame copy. Dirty tiles come from the capture
//!   thread's ChangeMap and are tracked in one fixed-size bitmap.
//! - Downscaled presets keep exactly two reusable resized buffers (current
//!   frame and last-sent baseline) and resize into them without allocating.
//! - Every heap buffer in the hot path is reused; idle/zero-client periods
//!   release the stream working set immediately and sleep frees the rest.

use std::cell::RefCell;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use fast_image_resize::images::{CroppedImageMut, Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use rayon::prelude::*;
use turbojpeg::{Compressor, OutputBuf, PixelFormat, Subsamp};

use crate::app::{AppShared, fit_dimensions};
use crate::capture::{ChangeMap, RawFrame, StreamWork};
use crate::monitors::DisplayMode;
use crate::protocol::{encode_band_packet, encode_full_packet, encode_tile_packet};
use crate::scheduler::{
    FoveatedScheduler, FramePlan, PenFocus, PlanContext, PlannedTile, Tile, TileGrid,
};

/// Fallback width of the desktop mirror preview (pixels) until the Rune
/// window reports the mirror's actual presented physical width.
pub const PREVIEW_WIDTH: u32 = 1024;
/// Narrowest preview generated even for a very small window.
pub const MIN_PREVIEW_WIDTH: u32 = 320;
/// Minimum time between preview updates pushed to the desktop UI (~5 Hz).
pub const PREVIEW_INTERVAL_MS: u64 = 200;
/// Upper bound on parallel tile-encoding workers (plus the pipeline thread).
const MAX_TILE_WORKERS: usize = 4;
/// Complete frames at least this tall are split into four horizontal JPEG
/// bands encoded in parallel (roughly 3x faster at 1080p with the same quality).
pub const BAND_COUNT: usize = 4;
pub const BAND_MIN_HEIGHT: u32 = 480;
/// Complete frames (single JPEG or bands) are paced to at most ~33 fps even
/// while the pen cadence is 60 fps; tile updates keep the full 60 fps cadence.
/// This keeps 1080p motion inside Wi-Fi bandwidth instead of saturating it.
pub const FULL_FRAME_MIN_INTERVAL_MS: u64 = 30;

/// Band frames are only used when every connected client advertised support.
fn band_full_allowed(shared: &AppShared) -> bool {
    let band = shared.band_clients.load(Ordering::Acquire);
    band > 0 && band >= shared.clients.load(Ordering::Acquire)
}

/// True when a complete frame may be sent now (the first frame is always due).
fn full_frame_due(last_full_at: Option<Instant>, now: Instant) -> bool {
    last_full_at.is_none_or(|t| {
        now.saturating_duration_since(t) >= Duration::from_millis(FULL_FRAME_MIN_INTERVAL_MS)
    })
}

/// Split a frame height into up to four horizontal band ranges (index, y, h).
fn band_ranges(height: u32, bands: usize) -> Vec<(u16, u16, u16)> {
    let bands = bands.max(1);
    let mut out = Vec::with_capacity(bands);
    let bh = ((height / bands as u32) & !1).max(2);
    let mut y = 0u32;
    for i in 0..bands {
        if y >= height {
            break;
        }
        let remaining = height - y;
        let h = if i + 1 == bands {
            remaining
        } else {
            bh.min(remaining)
        };
        out.push((out.len() as u16, y as u16, h as u16));
        y += h;
    }
    out
}

/// A complete frame ready to broadcast to every WebSocket client.
/// Bytes are immutable and shared zero-copy by the broadcast channel and all
/// WebSocket senders.
pub struct EncodedPacket {
    pub seq: u32,
    pub kind: PacketKind,
    /// True for a single-JPEG Full frame and for the first band of a band
    /// frame: the point where a newly connected or lagging client may start.
    pub is_frame_start: bool,
    pub bytes: Bytes,
    pub bytes_len: u32,
    pub frame_id: u64,
    pub hot_tiles: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PacketKind {
    Full,
    Tile,
    Band,
}

/// RGBA preview shown inside the Rune desktop UI (stored behind Arc in AppShared).
#[derive(Clone)]
pub struct PreviewFrame {
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

fn stream_resize_options() -> ResizeOptions {
    // Lanczos3 downscaling keeps UI text and ink crisp; alpha is ignored.
    ResizeOptions::new().use_alpha(false)
}

fn preview_resize_options() -> ResizeOptions {
    // The preview is generated at the mirror's device-pixel size, so a proper
    // convolution downscale keeps text and ink crisp instead of the aliased
    // fixed 2x2 interpolation kernel (`Interpolation(Bilinear)`).
    ResizeOptions::new()
        .use_alpha(false)
        .resize_alg(ResizeAlg::Convolution(FilterType::Lanczos3))
}

/// Resize tightly packed BGRA pixels into a fresh Vec.
pub fn resize_bgra(
    resizer: &mut Resizer,
    src_w: u32,
    src_h: u32,
    src: &[u8],
    dst_w: u32,
    dst_h: u32,
) -> Result<Vec<u8>, String> {
    let expected = src_w as usize * src_h as usize * 4;
    if src.len() < expected || dst_w == 0 || dst_h == 0 {
        return Err("invalid resize dimensions or buffer".into());
    }
    let mut out = Vec::new();
    resize_into_bgra(
        resizer,
        src_w,
        src_h,
        &src[..expected],
        dst_w,
        dst_h,
        &mut out,
        stream_resize_options(),
    )?;
    Ok(out)
}

fn resize_into_bgra(
    resizer: &mut Resizer,
    src_w: u32,
    src_h: u32,
    src: &[u8],
    dst_w: u32,
    dst_h: u32,
    dst: &mut Vec<u8>,
    options: ResizeOptions,
) -> Result<(), String> {
    let expected = src_w as usize * src_h as usize * 4;
    if src.len() < expected || dst_w == 0 || dst_h == 0 {
        return Err("invalid resize dimensions or buffer".into());
    }
    let needed = dst_w as usize * dst_h as usize * 4;
    if dst.len() != needed {
        dst.clear();
        dst.resize(needed, 0);
    }
    if src_w == dst_w && src_h == dst_h {
        dst.copy_from_slice(&src[..expected]);
        return Ok(());
    }
    let src_img = ImageRef::new(src_w, src_h, &src[..expected], PixelType::U8x4)
        .map_err(|e| format!("resize source: {e}"))?;
    let mut dst_img = Image::from_slice_u8(dst_w, dst_h, &mut dst[..needed], PixelType::U8x4)
        .map_err(|e| format!("resize destination: {e}"))?;
    resizer
        .resize(&src_img, &mut dst_img, &options)
        .map_err(|e| format!("resize: {e}"))?;
    Ok(())
}

/// Resize one destination tile region of a downscaled stream directly from a
/// source-cropped view into a reusable full-frame buffer. Cropping maps the
/// source region onto the tile with the same sampling grid as a full-frame
/// resize, so a pen-stroke update only pays for the dirty tile(s) instead of
/// resizing the entire 1080p desktop.
#[allow(clippy::too_many_arguments)]
fn resize_tile_into_bgra(
    resizer: &mut Resizer,
    src_w: u32,
    src_h: u32,
    src: &[u8],
    dst_w: u32,
    dst_h: u32,
    dst: &mut [u8],
    tile: &Tile,
) -> Result<(), String> {
    let src_needed = src_w as usize * src_h as usize * 4;
    let dst_needed = dst_w as usize * dst_h as usize * 4;
    if src.len() < src_needed || dst.len() < dst_needed || dst_w == 0 || dst_h == 0 {
        return Err("invalid tile resize dimensions or buffer".into());
    }
    if tile.w == 0 || tile.h == 0 {
        return Ok(());
    }
    let src_img = ImageRef::new(src_w, src_h, &src[..src_needed], PixelType::U8x4)
        .map_err(|e| format!("tile resize source: {e}"))?;
    let mut dst_img = Image::from_slice_u8(dst_w, dst_h, &mut dst[..dst_needed], PixelType::U8x4)
        .map_err(|e| format!("tile resize destination: {e}"))?;
    let mut dst_tile = CroppedImageMut::new(&mut dst_img, tile.x, tile.y, tile.w, tile.h)
        .map_err(|e| format!("tile resize crop: {e}"))?;
    let sx = src_w as f64 / dst_w as f64;
    let sy = src_h as f64 / dst_h as f64;
    let left = tile.x as f64 * sx;
    let top = tile.y as f64 * sy;
    let width = (tile.w as f64 * sx).min(src_w as f64 - left);
    let height = (tile.h as f64 * sy).min(src_h as f64 - top);
    let options = stream_resize_options().crop(left, top, width, height);
    resizer
        .resize(&src_img, &mut dst_tile, &options)
        .map_err(|e| format!("tile resize: {e}"))?;
    Ok(())
}

/// True when every pixel of a tile has identical bytes in both BGRA buffers.
fn tile_pixels_equal(a: &[u8], b: &[u8], stride_px: u32, tile: &Tile) -> bool {
    let stride = stride_px as usize * 4;
    let row_bytes = tile.w as usize * 4;
    for row in 0..tile.h as usize {
        let off = (tile.y as usize + row) * stride + tile.x as usize * 4;
        if a.get(off..off + row_bytes) != b.get(off..off + row_bytes) {
            return false;
        }
    }
    true
}

/// Thread-local TurboJPEG compressor + reusable output buffer. Pool threads
/// keep one each for the life of the pool; the pipeline thread uses its own.
struct JpegScratch {
    compressor: Compressor,
    buf: turbojpeg::OwnedBuf,
}

impl JpegScratch {
    fn new() -> Result<Self, String> {
        let compressor = Compressor::new().map_err(|e| format!("JPEG init: {e}"))?;
        Ok(Self {
            compressor,
            buf: turbojpeg::OwnedBuf::default(),
        })
    }

    /// Encode a rectangle of a strided BGRA frame directly into JPEG, with no
    /// intermediate tile copy. The fourth byte is ignored (BGRX).
    fn encode_region(
        &mut self,
        frame: &[u8],
        pitch_px: u32,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        quality: u8,
        chroma_444: bool,
    ) -> Result<&[u8], String> {
        if width == 0 || height == 0 || width > u16::MAX as u32 || height > u16::MAX as u32 {
            return Err("invalid JPEG dimensions".into());
        }
        if pitch_px < width || x.saturating_add(width) > pitch_px {
            return Err("invalid JPEG rectangle".into());
        }
        let pitch = pitch_px as usize * 4;
        let start = y as usize * pitch + x as usize * 4;
        let min_len = pitch
            .checked_mul(height as usize - 1)
            .and_then(|v| v.checked_add(width as usize * 4))
            .ok_or_else(|| "JPEG rectangle overflow".to_owned())?;
        if start
            .checked_add(min_len)
            .is_none_or(|end| end > frame.len())
        {
            return Err("JPEG input buffer is too short".into());
        }
        self.compressor
            .set_quality(quality.clamp(1, 100) as i32)
            .map_err(|e| format!("JPEG quality: {e}"))?;
        let subsamp = if chroma_444 {
            Subsamp::None
        } else {
            Subsamp::Sub2x2
        };
        self.compressor
            .set_subsamp(subsamp)
            .map_err(|e| format!("JPEG subsampling: {e}"))?;
        let image = turbojpeg::Image {
            pixels: &frame[start..],
            width: width as usize,
            pitch,
            height: height as usize,
            format: PixelFormat::BGRX,
        };
        let owned = std::mem::take(&mut self.buf);
        let mut out = OutputBuf::owned(owned);
        self.compressor
            .compress(image, &mut out)
            .map_err(|e| format!("JPEG encode: {e}"))?;
        self.buf = out.into_owned();
        Ok(&self.buf)
    }
}

thread_local! {
    static JPEG_SCRATCH: RefCell<Option<JpegScratch>> = const { RefCell::new(None) };
}

fn with_jpeg_scratch<R>(
    f: impl FnOnce(&mut JpegScratch) -> Result<R, String>,
) -> Result<R, String> {
    JPEG_SCRATCH.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            *slot = Some(JpegScratch::new()?);
        }
        f(slot.as_mut().expect("JPEG scratch initialized"))
    })
}

/// Encode tightly packed BGRA pixels as JPEG (standalone convenience helper).
pub fn encode_jpeg(
    bgra: &[u8],
    width: u32,
    height: u32,
    quality: u8,
    full_chroma: bool,
) -> Result<Vec<u8>, String> {
    let needed = width as usize * height as usize * 4;
    if width == 0 || height == 0 || bgra.len() < needed {
        return Err("invalid JPEG dimensions or short buffer".into());
    }
    with_jpeg_scratch(|scratch| {
        scratch
            .encode_region(
                &bgra[..needed],
                width,
                0,
                0,
                width,
                height,
                quality,
                full_chroma,
            )
            .map(|jpeg| jpeg.to_vec())
    })
}

/// Tile indices whose pixels differ from the last sent frame.
#[allow(dead_code)]
pub fn find_dirty_tiles(
    frame: &[u8],
    sent: &[u8],
    stride_px: u32,
    grid: &TileGrid,
    has_sent: bool,
) -> Vec<usize> {
    let mut dirty = Vec::new();
    find_dirty_tiles_into(frame, sent, stride_px, grid, has_sent, &mut dirty);
    dirty
}

fn find_dirty_tiles_into(
    frame: &[u8],
    sent: &[u8],
    stride_px: u32,
    grid: &TileGrid,
    has_sent: bool,
    out: &mut Vec<usize>,
) {
    out.clear();
    if !has_sent {
        out.extend(0..grid.tiles.len());
        return;
    }
    let stride = stride_px as usize * 4;
    for tile in &grid.tiles {
        let x_off = tile.x as usize * 4;
        let row_bytes = tile.w as usize * 4;
        let y0 = tile.y as usize;
        let different = (0..tile.h as usize).any(|row| {
            let off = (y0 + row) * stride + x_off;
            frame.get(off..off + row_bytes) != sent.get(off..off + row_bytes)
        });
        if different {
            out.push(tile.index as usize);
        }
    }
}

#[cfg(test)]
fn extract_tile(frame: &[u8], stride_px: u32, tile: &Tile) -> Vec<u8> {
    let stride = stride_px as usize * 4;
    let row_bytes = tile.w as usize * 4;
    let mut out = Vec::with_capacity(row_bytes * tile.h as usize);
    for row in 0..tile.h as usize {
        let off = (tile.y as usize + row) * stride + tile.x as usize * 4;
        out.extend_from_slice(&frame[off..off + row_bytes]);
    }
    out
}

fn copy_tile_into(dst: &mut [u8], src: &[u8], stride_px: u32, tile: &Tile) {
    let stride = stride_px as usize * 4;
    let row_bytes = tile.w as usize * 4;
    for row in 0..tile.h as usize {
        let off = (tile.y as usize + row) * stride + tile.x as usize * 4;
        dst[off..off + row_bytes].copy_from_slice(&src[off..off + row_bytes]);
    }
}

fn preview_dims(sw: u32, sh: u32, target_w: u32) -> (u32, u32) {
    let target = (target_w.max(2)) & !1;
    if sw > target {
        let scale = target as f32 / sw as f32;
        let h = ((sh as f32 * scale).round() as u32).max(2) & !1;
        (target, h.max(2))
    } else {
        ((sw & !1).max(2), (sh & !1).max(2))
    }
}

/// Build a downscaled RGBA preview in a reusable buffer at the mirror's
/// physical width.
fn make_preview(
    resizer: &mut Resizer,
    src_w: u32,
    src_h: u32,
    src: &[u8],
    target_w: u32,
    rgba: &mut Vec<u8>,
) -> Result<(u32, u32), String> {
    let (pw, ph) = preview_dims(src_w, src_h, target_w);
    resize_into_bgra(
        resizer,
        src_w,
        src_h,
        src,
        pw,
        ph,
        rgba,
        preview_resize_options(),
    )?;
    let count = (pw as usize * ph as usize).min(rgba.len() / 4);
    for i in 0..count {
        let p = i * 4;
        rgba.swap(p, p + 2);
        rgba[p + 3] = 255;
    }
    Ok((pw, ph))
}

enum PreviewCommand {
    Frame {
        frame: Arc<RawFrame>,
        target_width: u32,
    },
    Release,
}

#[derive(Default)]
struct PreviewPending {
    command: Option<PreviewCommand>,
    stop: bool,
}

struct PreviewShared {
    pending: Mutex<PreviewPending>,
    cv: Condvar,
}

/// Dedicated worker that resizes and publishes the desktop mirror preview.
/// The stream pipeline only hands it the latest due raw frame (a cheap Arc
/// clone); the multi-millisecond Lanczos3 downscale to device resolution runs
/// here so a sharp preview never stalls pen packets on the hot path.
struct PreviewWorker {
    shared: Arc<AppShared>,
    state: Arc<PreviewShared>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl PreviewWorker {
    fn spawn(shared: Arc<AppShared>) -> Self {
        let state = Arc::new(PreviewShared {
            pending: Mutex::new(PreviewPending::default()),
            cv: Condvar::new(),
        });
        let worker_shared = shared.clone();
        let worker_state = state.clone();
        let handle = std::thread::Builder::new()
            .name("pb-preview".into())
            .spawn(move || run_preview_worker(worker_shared, worker_state))
            .ok();
        Self {
            shared,
            state,
            handle,
        }
    }

    /// Queue a frame as the latest preview candidate (overwriting any older
    /// pending candidate). Returns false if the worker thread was not started.
    fn request(&self, frame: Arc<RawFrame>) -> bool {
        if self.handle.is_none() {
            return false;
        }
        let target_width = self.shared.preview_target_width();
        {
            let mut pending = self.state.pending.lock().unwrap_or_else(|e| e.into_inner());
            pending.command = Some(PreviewCommand::Frame {
                frame,
                target_width,
            });
        }
        self.state.cv.notify_one();
        true
    }

    /// Drop the worker's resizer and preview buffer (idle sleep / shutdown).
    fn release(&self) {
        if self.handle.is_none() {
            return;
        }
        {
            let mut pending = self.state.pending.lock().unwrap_or_else(|e| e.into_inner());
            pending.command = Some(PreviewCommand::Release);
        }
        self.state.cv.notify_one();
    }
}

impl Drop for PreviewWorker {
    fn drop(&mut self) {
        {
            let mut pending = self.state.pending.lock().unwrap_or_else(|e| e.into_inner());
            pending.stop = true;
            pending.command = None;
        }
        self.state.cv.notify_all();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn run_preview_worker(shared: Arc<AppShared>, state: Arc<PreviewShared>) {
    let mut resizer: Option<Resizer> = None;
    let mut rgba: Vec<u8> = Vec::new();
    let mut seq: u64 = 0;
    loop {
        let command = {
            let mut pending = state.pending.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if pending.stop {
                    return;
                }
                if let Some(command) = pending.command.take() {
                    break command;
                }
                pending = state.cv.wait(pending).unwrap_or_else(|e| e.into_inner());
            }
        };
        match command {
            PreviewCommand::Release => {
                resizer = None;
                rgba = Vec::new();
            }
            PreviewCommand::Frame {
                frame,
                target_width,
            } => {
                if !shared.is_ui_visible() || shared.is_sleeping() {
                    continue;
                }
                if resizer.is_none() {
                    resizer = Some(Resizer::new());
                }
                seq = seq.wrapping_add(1).max(1);
                match make_preview(
                    resizer.as_mut().expect("preview resizer"),
                    frame.width,
                    frame.height,
                    frame.pixels(),
                    target_width,
                    &mut rgba,
                ) {
                    Ok((width, height)) => {
                        // The window may have hidden or gone to idle sleep
                        // while the resize ran; never publish stale work then.
                        if !shared.is_ui_visible() || shared.is_sleeping() {
                            continue;
                        }
                        let preview = PreviewFrame {
                            seq,
                            width,
                            height,
                            rgba: rgba.clone(),
                        };
                        *shared.preview.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some(Arc::new(preview));
                    }
                    Err(e) => shared.set_stream_error(Some(format!("Preview failed: {e}"))),
                }
            }
        }
    }
}

fn next_seq(seq: &mut u32) -> u32 {
    let s = (*seq).max(1);
    *seq = s.wrapping_add(1);
    if *seq == 0 {
        *seq = 1;
    }
    s
}

struct StatsWindow {
    start: Instant,
    output_ticks: u64,
    bytes: u64,
    encode_us: u64,
}

impl StatsWindow {
    fn new() -> Self {
        Self {
            start: Instant::now(),
            output_ticks: 0,
            bytes: 0,
            encode_us: 0,
        }
    }

    fn flush_if_due(&mut self, shared: &AppShared) {
        let elapsed = self.start.elapsed();
        if elapsed < Duration::from_millis(1000) {
            return;
        }
        let ms = elapsed.as_millis().max(1) as u64;
        if self.output_ticks > 0 {
            let fps_x10 =
                (self.output_ticks as u128 * 10_000 / ms as u128).min(u32::MAX as u128) as u32;
            shared.stream_fps_x10.store(fps_x10, Ordering::Relaxed);
            let kbps = (self.bytes as u128 * 8 / ms as u128).min(u64::MAX as u128) as u64;
            shared.bandwidth_kbps.store(kbps, Ordering::Relaxed);
            let enc_ms_x100 = (self.encode_us as u128 * 100 / (self.output_ticks as u128 * 1000))
                .min(u64::MAX as u128) as u64;
            shared.encode_ms_x100.store(enc_ms_x100, Ordering::Relaxed);
        } else {
            shared.stream_fps_x10.store(0, Ordering::Relaxed);
            shared.bandwidth_kbps.store(0, Ordering::Relaxed);
            shared.encode_ms_x100.store(0, Ordering::Relaxed);
        }
        *self = Self::new();
    }
}

struct TilePool {
    pool: rayon::ThreadPool,
}

impl TilePool {
    fn new() -> Result<Self, String> {
        let threads = std::thread::available_parallelism()
            .map(|n| (n.get() / 2).clamp(2, MAX_TILE_WORKERS))
            .unwrap_or(2);
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("pb-tile-{i}"))
            .build()
            .map(|pool| Self { pool })
            .map_err(|e| format!("tile pool: {e}"))
    }
}

/// Encoder thread entry point.
pub fn run_pipeline(shared: Arc<AppShared>) {
    let preview = PreviewWorker::spawn(shared.clone());
    let mut stream_resizer: Option<Resizer> = None;
    // Latest raw frame waiting for the preview worker's next 5 Hz slot. Only
    // an Arc clone is kept here; resizing and publishing happen off-thread.
    let mut pending_preview: Option<Arc<RawFrame>> = None;
    let mut last_preview_request: Option<Instant> = None;

    let mut tile_pool: Option<TilePool> = None;
    let mut last_capture_seq: u64 = 0;
    let mut has_sent = false;
    let mut pending_keyframe = false;
    let mut last_full_at: Option<Instant> = None;
    let mut had_clients = false;
    let mut config_key: (DisplayMode, usize, u8) = (DisplayMode::Single, usize::MAX, 255);
    let mut grid: Option<TileGrid> = None;
    let mut scheduler = FoveatedScheduler::new(0);
    let mut work_buf: Vec<u8> = Vec::new();
    let mut sent_buf: Vec<u8> = Vec::new();
    let mut pending: Option<ChangeMap> = None;
    let mut dirty_indices: Vec<usize> = Vec::new();
    let mut seq_counter: u32 = 1;
    let mut stats = StatsWindow::new();

    loop {
        if shared.shutdown.load(Ordering::Acquire) {
            break;
        }
        if shared.maybe_enter_sleep() {
            // Idle sleep: drop every heavy buffer and block until a client
            // connects again. Waking starts clean, so the first frame is full.
            stream_resizer = None;
            pending_preview = None;
            preview.release();
            tile_pool = None;
            grid = None;
            work_buf = Vec::new();
            sent_buf = Vec::new();
            pending = None;
            dirty_indices = Vec::new();
            has_sent = false;
            pending_keyframe = false;
            last_full_at = None;
            had_clients = false;
            config_key = (DisplayMode::Single, usize::MAX, 255);
            scheduler = FoveatedScheduler::new(0);
            stats = StatsWindow::new();
            crate::app::trim_working_set();
            if shared.park_buffer() {
                shared.wait_while_sleeping();
            }
            if shared.shutdown.load(Ordering::Acquire) {
                break;
            }
            last_capture_seq = 0;
            last_preview_request = None;
            continue;
        }
        // Hand the newest frame to the dedicated preview worker once the
        // 5 Hz slot is due. The worker resizes/publishes on its own thread so
        // a sharp device-resolution preview never stalls stream encoding.
        if let Some(preview_raw) = pending_preview.take() {
            if shared.is_ui_visible() {
                let due = last_preview_request
                    .is_none_or(|t| t.elapsed() >= Duration::from_millis(PREVIEW_INTERVAL_MS));
                if due {
                    last_preview_request = Some(Instant::now());
                    if !preview.request(preview_raw) {
                        // Thread creation failed: skip previews rather than
                        // blocking the live stream path.
                        last_preview_request = None;
                    }
                } else {
                    pending_preview = Some(preview_raw);
                }
            }
        }
        stats.flush_if_due(&shared);
        let timeout = if shared.is_ui_visible() && pending_preview.is_some() {
            let remaining = last_preview_request
                .map(|t| Duration::from_millis(PREVIEW_INTERVAL_MS).saturating_sub(t.elapsed()))
                .unwrap_or(Duration::ZERO);
            remaining.clamp(Duration::from_millis(1), Duration::from_millis(250))
        } else {
            Duration::from_millis(250)
        };
        let work = shared.frames.wait_for_work(last_capture_seq, timeout);
        let (raw, keyframe) = match work {
            StreamWork::Shutdown => break,
            StreamWork::Timeout => continue,
            StreamWork::Keyframe => {
                // Capture has been asked for a fresh forced frame; process it as
                // a full frame as soon as it arrives.
                pending_keyframe = true;
                continue;
            }
            StreamWork::Frame { frame, keyframe } => {
                last_capture_seq = frame.seq;
                (frame, keyframe)
            }
        };

        // Remember the newest captured frame for the desktop mirror preview;
        // the top of the next loop turn hands it to the worker when due. This
        // is only an Arc clone — never resize or publish on this thread.
        if shared.is_ui_visible() {
            pending_preview = Some(raw.clone());
        } else {
            pending_preview = None;
        }

        // Stream clients: without subscribers there is nothing to encode or
        // resize; drop the stream working set as soon as the last one leaves.
        let has_clients = shared.stream_tx.receiver_count() > 0;
        if !has_clients {
            if had_clients {
                work_buf = Vec::new();
                sent_buf = Vec::new();
                stream_resizer = None;
                tile_pool = None;
                grid = None;
                pending = None;
                dirty_indices = Vec::new();
                has_sent = false;
                pending_keyframe = false;
                last_full_at = None;
                config_key = (DisplayMode::Single, usize::MAX, 255);
                scheduler = FoveatedScheduler::new(0);
                stats = StatsWindow::new();
                shared.stream_fps_x10.store(0, Ordering::Relaxed);
                shared.bandwidth_kbps.store(0, Ordering::Relaxed);
                shared.encode_ms_x100.store(0, Ordering::Relaxed);
                shared.last_tick_tiles.store(0, Ordering::Relaxed);
                shared.last_tick_hot.store(0, Ordering::Relaxed);
                shared.last_tick_full.store(false, Ordering::Relaxed);
            }
            had_clients = false;
            continue;
        }
        had_clients = true;

        let quality = shared.current_quality();
        let Some(layout) = shared.current_layout() else {
            continue;
        };
        if raw.width != layout.width || raw.height != layout.height {
            // Stale frame from the previously selected display/mode.
            continue;
        }
        let (sw, sh) = fit_dimensions(
            layout.width,
            layout.height,
            quality.max_width(),
            quality.max_height(),
        );
        let (mode, selected_monitor) = shared.display_signature();
        let key = (mode, selected_monitor, quality as u8);
        let grid_mismatch = grid
            .as_ref()
            .is_none_or(|g| g.width != sw || g.height != sh);
        if key != config_key || grid_mismatch {
            config_key = key;
            has_sent = false;
            pending = None;
            dirty_indices.clear();
            grid = None;
            sent_buf = Vec::new();
            work_buf = Vec::new();
            stream_resizer = None;
            scheduler = FoveatedScheduler::new(0);
        }
        if grid.is_none() {
            let new_grid = TileGrid::new(sw, sh);
            scheduler = FoveatedScheduler::new(new_grid.tiles.len());
            grid = Some(new_grid);
        }
        let grid = grid.as_ref().expect("grid initialized");

        let force_keyframe = keyframe || pending_keyframe;
        pending_keyframe = false;
        let force_full = force_keyframe || !has_sent;
        let native = raw.width == sw && raw.height == sh;

        if !force_full {
            if pending
                .as_ref()
                .is_none_or(|p| !p.matches_dimensions(sw, sh, grid.tile_size))
            {
                pending = Some(ChangeMap::empty(sw, sh, grid.tile_size));
            }
            if native {
                // Accumulate changed tiles from the capture map (already carried
                // across skipped frames by FrameHub) and list tiles still dirty.
                let p = pending.as_mut().expect("pending set");
                match raw.changes.as_ref() {
                    Some(ch) if ch.matches_dimensions(sw, sh, grid.tile_size) => p.or(ch),
                    _ => *p = ChangeMap::all(sw, sh, grid.tile_size),
                }
                p.indices_into(&mut dirty_indices);
            } else {
                // Downscaled presets: map source dirty tiles onto the stream
                // grid, resize only those destination tiles into work_buf, and
                // drop candidates whose resized pixels equal the sent baseline.
                {
                    let p = pending.as_mut().expect("pending set");
                    let mapped = raw
                        .changes
                        .as_ref()
                        .is_some_and(|ch| ch.remap_scaled_into(raw.width, raw.height, sw, sh, p));
                    if !mapped {
                        *p = ChangeMap::all(sw, sh, grid.tile_size);
                    }
                    p.indices_into(&mut dirty_indices);
                }
                let needed = sw as usize * sh as usize * 4;
                if work_buf.len() != needed || sent_buf.len() != needed {
                    // Rebuild both baseline buffers with one full resize if they
                    // are unexpectedly missing; the next frame takes the full path.
                    if stream_resizer.is_none() {
                        stream_resizer = Some(Resizer::new());
                    }
                    if let Err(e) = resize_into_bgra(
                        stream_resizer.as_mut().expect("stream resizer"),
                        raw.width,
                        raw.height,
                        raw.pixels(),
                        sw,
                        sh,
                        &mut work_buf,
                        stream_resize_options(),
                    ) {
                        shared.set_stream_error(Some(format!("Resize failed: {e}")));
                        continue;
                    }
                    sent_buf.clear();
                    sent_buf.extend_from_slice(&work_buf);
                    has_sent = false;
                } else {
                    if stream_resizer.is_none() {
                        stream_resizer = Some(Resizer::new());
                    }
                    let resizer = stream_resizer.as_mut().expect("stream resizer");
                    let mut kept = 0usize;
                    let mut failed = false;
                    for read in 0..dirty_indices.len() {
                        let idx = dirty_indices[read];
                        let Some(tile) = grid.tiles.get(idx) else {
                            continue;
                        };
                        if let Err(e) = resize_tile_into_bgra(
                            resizer,
                            raw.width,
                            raw.height,
                            raw.pixels(),
                            sw,
                            sh,
                            &mut work_buf,
                            tile,
                        ) {
                            shared.set_stream_error(Some(format!("Resize failed: {e}")));
                            failed = true;
                            break;
                        }
                        if tile_pixels_equal(&work_buf, &sent_buf, sw, tile) {
                            if let Some(p) = pending.as_mut() {
                                p.clear(idx);
                            }
                        } else {
                            dirty_indices[kept] = idx;
                            kept += 1;
                        }
                    }
                    if failed {
                        continue;
                    }
                    dirty_indices.truncate(kept);
                }
            }
            if dirty_indices.is_empty() {
                continue;
            }
        }
        let pen = shared.input.pen_snapshot();
        let cursor = shared.input.cursor_snapshot();
        let focus = PenFocus::from_normalized(pen.active, pen.x, pen.y, pen.vx, pen.vy, sw, sh);
        let cursor_focus = PenFocus::from_normalized(
            cursor.active,
            cursor.x,
            cursor.y,
            cursor.vx,
            cursor.vy,
            sw,
            sh,
        );
        let plan: FramePlan = if force_full {
            FramePlan {
                full: true,
                tiles: Vec::new(),
            }
        } else {
            let allow_full = full_frame_due(last_full_at, Instant::now());
            let plan_ctx = PlanContext {
                focus,
                cursor: cursor_focus,
                full_ratio: if allow_full {
                    quality.full_ratio()
                } else {
                    2.0
                },
            };
            scheduler.plan(grid, &dirty_indices, &plan_ctx)
        };

        // Full-frame paths (keyframe, first frame, or motion collapse) resize
        // the whole frame only when one is actually about to be encoded.
        if !native && (force_full || plan.full) {
            if stream_resizer.is_none() {
                stream_resizer = Some(Resizer::new());
            }
            if let Err(e) = resize_into_bgra(
                stream_resizer.as_mut().expect("stream resizer"),
                raw.width,
                raw.height,
                raw.pixels(),
                sw,
                sh,
                &mut work_buf,
                stream_resize_options(),
            ) {
                shared.set_stream_error(Some(format!("Resize failed: {e}")));
                continue;
            }
        }
        let frame_slice: &[u8] = if native {
            raw.pixels()
        } else {
            work_buf.as_slice()
        };

        let encode_start = Instant::now();
        let mut sent_packets = 0u32;
        let mut hot_sent = 0u32;
        let mut tick_bytes = 0u64;
        let mut had_error = false;

        if plan.full {
            let full_q = quality.full_quality();
            let chroma = quality.full_chroma();
            let mut use_bands = band_full_allowed(&shared) && sh >= BAND_MIN_HEIGHT && sw >= 128;
            if use_bands && tile_pool.is_none() {
                match TilePool::new() {
                    Ok(pool) => tile_pool = Some(pool),
                    Err(e) => {
                        shared.set_stream_error(Some(format!("Tile encoder pool failed: {e}")));
                        had_error = true;
                        use_bands = false;
                    }
                }
            }
            if use_bands {
                // Encode four horizontal bands in parallel and send them in order;
                // band-capable clients composite them into one full frame.
                let frame_seq = next_seq(&mut seq_counter);
                let ranges = band_ranges(sh, BAND_COUNT);
                let count = ranges.len();
                let pool = tile_pool.as_ref().expect("tile pool present");
                let results: Vec<Result<Vec<u8>, String>> = pool.pool.install(|| {
                    ranges
                        .par_iter()
                        .map(|&(band_index, y, band_h)| {
                            with_jpeg_scratch(|scratch| {
                                let jpeg = scratch.encode_region(
                                    frame_slice,
                                    sw,
                                    0,
                                    y as u32,
                                    sw,
                                    band_h as u32,
                                    full_q,
                                    chroma,
                                )?;
                                Ok(encode_band_packet(
                                    frame_seq,
                                    band_index,
                                    count as u16,
                                    sw as u16,
                                    sh as u16,
                                    grid.tile_size as u16,
                                    full_q,
                                    y,
                                    band_h,
                                    jpeg,
                                ))
                            })
                        })
                        .collect()
                });
                let first_error = results.iter().find_map(|r| r.as_ref().err().cloned());
                if let Some(e) = first_error {
                    shared.set_stream_error(Some(format!("Full-frame encode failed: {e}")));
                    had_error = true;
                } else {
                    let mut frame_bytes = 0u64;
                    for (band_index, packet_bytes) in results.into_iter().enumerate() {
                        let bytes = Bytes::from(packet_bytes.expect("checked ok"));
                        let len = bytes.len();
                        frame_bytes += len as u64;
                        let packet = Arc::new(EncodedPacket {
                            seq: frame_seq,
                            kind: PacketKind::Band,
                            is_frame_start: band_index == 0,
                            bytes,
                            bytes_len: len as u32,
                            frame_id: raw.seq,
                            hot_tiles: 0,
                        });
                        let _ = shared.stream_tx.send(packet);
                    }
                    tick_bytes = frame_bytes;
                    sent_packets = 1;
                    scheduler.mark_all_sent();
                    if !native {
                        std::mem::swap(&mut work_buf, &mut sent_buf);
                        let needed = sw as usize * sh as usize * 4;
                        if work_buf.len() != needed {
                            work_buf.resize(needed, 0);
                        }
                    }
                    pending = Some(ChangeMap::empty(sw, sh, grid.tile_size));
                    has_sent = true;
                }
            } else {
                let seq = next_seq(&mut seq_counter);
                let encoded = with_jpeg_scratch(|scratch| {
                    let jpeg =
                        scratch.encode_region(frame_slice, sw, 0, 0, sw, sh, full_q, chroma)?;
                    Ok(encode_full_packet(
                        seq,
                        sw as u16,
                        sh as u16,
                        grid.tile_size as u16,
                        full_q,
                        jpeg,
                    ))
                });
                match encoded {
                    Ok(bytes) => {
                        let bytes = Bytes::from(bytes);
                        let len = bytes.len();
                        let packet = Arc::new(EncodedPacket {
                            seq,
                            kind: PacketKind::Full,
                            is_frame_start: true,
                            bytes,
                            bytes_len: len as u32,
                            frame_id: raw.seq,
                            hot_tiles: 0,
                        });
                        tick_bytes = len as u64;
                        let _ = shared.stream_tx.send(packet);
                        sent_packets = 1;
                        scheduler.mark_all_sent();
                        if !native {
                            std::mem::swap(&mut work_buf, &mut sent_buf);
                            let needed = sw as usize * sh as usize * 4;
                            if work_buf.len() != needed {
                                work_buf.resize(needed, 0);
                            }
                        }
                        pending = Some(ChangeMap::empty(sw, sh, grid.tile_size));
                        has_sent = true;
                    }
                    Err(e) => {
                        shared.set_stream_error(Some(format!("Full-frame encode failed: {e}")));
                        had_error = true;
                    }
                }
            }
        } else {
            let planned = &plan.tiles;
            let pool_ready = if planned.len() > 1 {
                if tile_pool.is_none() {
                    match TilePool::new() {
                        Ok(pool) => tile_pool = Some(pool),
                        Err(e) => {
                            shared.set_stream_error(Some(format!("Tile encoder pool failed: {e}")));
                            had_error = true;
                        }
                    }
                }
                tile_pool.is_some()
            } else {
                true
            };
            if pool_ready {
                let tick_ms = if crate::capture::pointer_input_fresh(&shared) {
                    quality.active_interval_ms()
                } else {
                    quality.idle_interval_ms()
                };
                let bg_budget = ((quality.bg_budget_per_sec() as u128 * tick_ms as u128) / 1000)
                    .max(16_384) as u64;
                let seqs: Vec<u32> = (0..planned.len())
                    .map(|_| next_seq(&mut seq_counter))
                    .collect();
                let near_q = quality.near_quality();
                let far_q = quality.far_quality();
                let full_chroma = quality.full_chroma();
                let encode_one = |pos: usize, plan_tile: &PlannedTile| -> Result<Vec<u8>, String> {
                    let Some(tile) = grid.tiles.get(plan_tile.index) else {
                        return Err("planned tile index out of range".into());
                    };
                    let q = if plan_tile.hot { near_q } else { far_q };
                    // Hot tiles use 4:4:4 chroma; background tiles use 4:2:0
                    // unless the preset always encodes 4:4:4.
                    let chroma_444 = plan_tile.hot || full_chroma;
                    with_jpeg_scratch(|scratch| {
                        let jpeg = scratch.encode_region(
                            frame_slice,
                            sw,
                            tile.x,
                            tile.y,
                            tile.w,
                            tile.h,
                            q,
                            chroma_444,
                        )?;
                        Ok(encode_tile_packet(
                            seqs[pos],
                            tile.index,
                            tile.x as u16,
                            tile.y as u16,
                            tile.w as u16,
                            tile.h as u16,
                            jpeg,
                        ))
                    })
                };
                // A single dirty tile (the common pen-stroke sample) encodes
                // inline without waking a worker pool; bursts fan out in parallel.
                let results: Vec<Result<Vec<u8>, String>> = if planned.len() <= 1 {
                    planned
                        .iter()
                        .enumerate()
                        .map(|(pos, plan_tile)| encode_one(pos, plan_tile))
                        .collect()
                } else {
                    tile_pool
                        .as_ref()
                        .expect("tile pool ready")
                        .pool
                        .install(|| {
                            planned
                                .par_iter()
                                .enumerate()
                                .map(|(pos, plan_tile)| encode_one(pos, plan_tile))
                                .collect()
                        })
                };
                let mut bg_used: u64 = 0;
                let mut bg_sent = 0u32;
                for (pos, (plan_tile, result)) in planned.iter().zip(results).enumerate() {
                    if !plan_tile.hot && bg_sent >= 1 && bg_used >= bg_budget {
                        break;
                    }
                    let Some(tile) = grid.tiles.get(plan_tile.index) else {
                        continue;
                    };
                    match result {
                        Ok(packet_bytes) => {
                            let bytes = Bytes::from(packet_bytes);
                            let len = bytes.len();
                            let packet = Arc::new(EncodedPacket {
                                seq: seqs[pos],
                                kind: PacketKind::Tile,
                                is_frame_start: false,
                                bytes,
                                bytes_len: len as u32,
                                frame_id: raw.seq,
                                hot_tiles: if plan_tile.hot { 1 } else { 0 },
                            });
                            tick_bytes += len as u64;
                            let _ = shared.stream_tx.send(packet);
                            if !native {
                                copy_tile_into(&mut sent_buf, frame_slice, sw, tile);
                            }
                            if let Some(p) = pending.as_mut() {
                                p.clear(plan_tile.index);
                            }
                            scheduler.mark_sent(plan_tile.index);
                            sent_packets += 1;
                            if plan_tile.hot {
                                hot_sent += 1;
                            } else {
                                bg_sent += 1;
                                bg_used += len as u64;
                            }
                        }
                        Err(e) => {
                            shared.set_stream_error(Some(format!("Tile encode failed: {e}")));
                            had_error = true;
                        }
                    }
                }
            }
        }

        let encode_us = encode_start.elapsed().as_micros() as u64;
        if sent_packets > 0 {
            if plan.full {
                last_full_at = Some(Instant::now());
            }
            let now_ms = shared.now_ms();
            shared.last_packet_ms.store(now_ms, Ordering::Relaxed);
            shared
                .last_tick_tiles
                .store(if plan.full { 0 } else { sent_packets }, Ordering::Relaxed);
            shared.last_tick_hot.store(hot_sent, Ordering::Relaxed);
            shared.last_tick_full.store(plan.full, Ordering::Relaxed);
            stats.output_ticks += 1;
            stats.bytes += tick_bytes;
            stats.encode_us += encode_us;
            if !had_error {
                shared.set_stream_error(None);
            }
        }
        stats.flush_if_due(&shared);
    }
    shared.stream_fps_x10.store(0, Ordering::Relaxed);
    shared.bandwidth_kbps.store(0, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{AppShared, Quality};
    use crate::input::{MouseButton, PointerAction, PointerKind};
    use crate::monitors::MonitorInfo;
    use crate::protocol::{PacketView, parse_packet};

    fn test_monitor(w: u32, h: u32) -> MonitorInfo {
        MonitorInfo {
            index: 0,
            device: "TEST".into(),
            x: 0,
            y: 0,
            width: w,
            height: h,
            primary: true,
        }
    }

    fn solid_bgra(w: u32, h: u32, color: [u8; 4]) -> Vec<u8> {
        let mut v = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..(w as usize * h as usize) {
            v.extend_from_slice(&color);
        }
        v
    }

    fn fill_rect(bgra: &mut [u8], w: u32, x0: u32, y0: u32, rw: u32, rh: u32, color: [u8; 4]) {
        for y in y0..y0 + rh {
            for x in x0..x0 + rw {
                let i = ((y * w + x) * 4) as usize;
                bgra[i..i + 4].copy_from_slice(&color);
            }
        }
    }

    fn recv_until<F: Fn(&PacketView<'_>) -> bool>(
        rx: &mut tokio::sync::broadcast::Receiver<Arc<EncodedPacket>>,
        timeout: Duration,
        pred: F,
    ) -> Option<Arc<EncodedPacket>> {
        let start = Instant::now();
        while start.elapsed() < timeout {
            match rx.try_recv() {
                Ok(pkt) => {
                    let matches = parse_packet(pkt.bytes.as_ref()).as_ref().is_some_and(&pred);
                    if matches {
                        return Some(pkt);
                    }
                }
                Err(tokio::sync::broadcast::error::TryRecvError::Empty) => {
                    std::thread::sleep(Duration::from_millis(4))
                }
                Err(_) => return None,
            }
        }
        None
    }

    fn wait_until(mut cond: impl FnMut() -> bool, timeout: Duration) -> bool {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if cond() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        cond()
    }

    #[test]
    fn jpeg_encoder_outputs_valid_headers_and_bgrx_colors() {
        let img = solid_bgra(64, 48, [20, 40, 80, 255]); // B=20, G=40, R=80
        let jpeg = encode_jpeg(&img, 64, 48, 95, true).unwrap();
        assert_eq!(&jpeg[..2], &[0xFF, 0xD8]);
        assert_eq!(&jpeg[jpeg.len() - 2..], &[0xFF, 0xD9]);
        let decoded = turbojpeg::decompress(&jpeg, PixelFormat::RGB).unwrap();
        assert_eq!((decoded.width, decoded.height), (64, 48));
        let p = &decoded.pixels[..3];
        assert!((p[0] as i32 - 80).abs() <= 6, "red channel: {p:?}");
        assert!((p[1] as i32 - 40).abs() <= 6, "green channel: {p:?}");
        assert!((p[2] as i32 - 20).abs() <= 6, "blue channel: {p:?}");
        assert!(encode_jpeg(&img, 0, 10, 75, true).is_err());
        assert!(encode_jpeg(&img[0..10], 64, 48, 75, true).is_err());
    }

    #[test]
    fn tile_diff_extract_and_copy_work_on_uneven_grid() {
        let grid = TileGrid::new(300, 140); // 3 cols x 2 rows, right/bottom edges partial
        assert_eq!(grid.tiles.len(), 6);
        let (w, h) = (300u32, 140u32);
        let mut frame = solid_bgra(w, h, [0, 0, 0, 255]);
        let sent = solid_bgra(w, h, [0, 0, 0, 255]);
        assert!(find_dirty_tiles(&frame, &sent, w, &grid, true).is_empty());
        assert_eq!(
            find_dirty_tiles(&frame, &sent, w, &grid, false),
            vec![0, 1, 2, 3, 4, 5]
        );
        let idx = ((130 * w + 280) * 4) as usize;
        frame[idx] = 255;
        assert_eq!(find_dirty_tiles(&frame, &sent, w, &grid, true), vec![5]);
        let tile = &grid.tiles[5];
        assert_eq!((tile.x, tile.y, tile.w, tile.h), (256, 128, 44, 12));
        let extracted = extract_tile(&frame, w, tile);
        assert_eq!(extracted.len(), (44 * 12 * 4) as usize);
        assert_eq!(
            extracted[((130 - 128) * 44 + (280 - 256)) as usize * 4],
            255
        );
        let mut updated = sent.clone();
        copy_tile_into(&mut updated, &frame, w, tile);
        assert_eq!(updated, frame);
    }

    #[test]
    fn strided_tile_encode_matches_full_frame_pixels() {
        let (w, h) = (300u32, 140u32);
        let mut frame = solid_bgra(w, h, [30, 60, 90, 255]);
        fill_rect(&mut frame, w, 256, 128, 44, 12, [250, 10, 20, 255]);
        let grid = TileGrid::new(w, h);
        let tile = &grid.tiles[5];
        let extracted = extract_tile(&frame, w, tile);
        let from_tile = encode_jpeg(&extracted, tile.w, tile.h, 92, true).unwrap();
        let direct = with_jpeg_scratch(|s| {
            s.encode_region(&frame, w, tile.x, tile.y, tile.w, tile.h, 92, true)
                .map(|j| j.to_vec())
        })
        .unwrap();
        assert_eq!(
            from_tile, direct,
            "strided region encode must match an extracted tile"
        );
        assert!(
            with_jpeg_scratch(|s| s
                .encode_region(&frame, w, 290, 130, 44, 12, 80, true)
                .map(|_| ()))
            .is_err()
        );
    }

    #[test]
    fn pipeline_sends_full_then_pen_prioritised_tiles_then_full_again() {
        let (w, h) = (512u32, 256u32); // native at Balanced: 512x256, 4x2 tiles of 128
        let shared = AppShared::new_live(
            vec![test_monitor(w, h)],
            "TESTAB".into(),
            0,
            "127.0.0.1".into(),
            Quality::Balanced,
            0,
            false,
        );
        let mut rx = shared.stream_tx.subscribe();
        let pipe_shared = shared.clone();
        let handle = std::thread::spawn(move || run_pipeline(pipe_shared));

        let mut frame = solid_bgra(w, h, [10, 20, 30, 255]);
        // Place the pen at the top-left tile (tile 0, centre 64,64).
        shared.input.handle_pointer(
            1,
            PointerAction::Down,
            0.1,
            0.2,
            MouseButton::Left,
            PointerKind::Pen,
            0.6,
            &test_monitor(w, h),
        );
        shared.frames.publish(w, h, frame.clone());
        let full = recv_until(&mut rx, Duration::from_secs(2), |p| {
            matches!(p, PacketView::Full { .. })
        })
        .expect("initial full frame");
        match parse_packet(full.bytes.as_ref()) {
            Some(PacketView::Full {
                width,
                height,
                tile_size,
                quality,
                jpeg,
                ..
            }) => {
                assert_eq!((width, height, tile_size), (512, 256, 128));
                assert_eq!(quality, Quality::Balanced.full_quality());
                assert_eq!(&jpeg[..2], &[0xFF, 0xD8]);
            }
            other => panic!("unexpected packet: {other:?}"),
        }

        // Two tiles change: hot tile 0 (pen inside it) and far tile 7. No full frame.
        fill_rect(&mut frame, w, 10, 10, 8, 8, [240, 240, 240, 255]);
        fill_rect(&mut frame, w, 480, 240, 10, 10, [240, 40, 40, 255]);
        shared.frames.publish(w, h, frame.clone());
        let first = recv_until(&mut rx, Duration::from_secs(2), |p| {
            matches!(p, PacketView::Tile { .. })
        })
        .expect("first tile");
        let second = recv_until(&mut rx, Duration::from_secs(2), |p| {
            matches!(p, PacketView::Tile { .. })
        })
        .expect("second tile");
        let index_of = |p: &Arc<EncodedPacket>| match parse_packet(p.bytes.as_ref()) {
            Some(PacketView::Tile { index, x, y, .. }) => (index, x, y),
            _ => panic!("expected tile"),
        };
        let (first_idx, fx, fy) = index_of(&first);
        let (second_idx, sx, sy) = index_of(&second);
        assert_eq!(
            (first_idx, fx, fy),
            (0, 0, 0),
            "the pen tile must arrive first"
        );
        assert_eq!(
            (second_idx, sx, sy),
            (7, 384, 128),
            "far changed tile follows"
        );
        assert!(first.seq > full.seq && second.seq > first.seq);

        // No further packets should be produced while the frame is unchanged.
        std::thread::sleep(Duration::from_millis(150));
        while let Ok(p) = rx.try_recv() {
            panic!("unexpected extra packet of {} bytes", p.bytes.len());
        }

        // A large change covering most tiles switches to a single full frame.
        let mut all = frame.clone();
        for tile in &TileGrid::new(w, h).tiles {
            fill_rect(
                &mut all,
                w,
                tile.x + 4,
                tile.y + 4,
                12,
                12,
                [5, 200, 120, 255],
            );
        }
        shared.frames.publish(w, h, all);
        let next_full = recv_until(&mut rx, Duration::from_secs(2), |p| {
            matches!(p, PacketView::Full { .. })
        })
        .expect("full frame after broad change");
        assert!(next_full.seq > second.seq);

        shared.shutdown();
        handle.join().unwrap();
    }

    #[test]
    fn pipeline_switches_between_single_and_side_by_side_canvases() {
        let left = crate::monitors::MonitorInfo {
            index: 0,
            device: "LEFT".into(),
            x: 0,
            y: 0,
            width: 320,
            height: 180,
            primary: true,
        };
        let right = crate::monitors::MonitorInfo {
            index: 1,
            device: "RIGHT".into(),
            x: 320,
            y: 0,
            width: 320,
            height: 360,
            primary: false,
        };
        let shared = AppShared::new_live(
            vec![left, right],
            "TESTAB".into(),
            0,
            "127.0.0.1".into(),
            Quality::Balanced,
            0,
            false,
        );
        let mut rx = shared.stream_tx.subscribe();
        let pipe_shared = shared.clone();
        let handle = std::thread::spawn(move || run_pipeline(pipe_shared));

        shared
            .frames
            .publish(320, 180, solid_bgra(320, 180, [10, 20, 30, 255]));
        let first = recv_until(&mut rx, Duration::from_secs(2), |p| {
            matches!(p, PacketView::Full { .. })
        })
        .expect("single-display full frame");
        match parse_packet(first.bytes.as_ref()) {
            Some(PacketView::Full { width, height, .. }) => assert_eq!((width, height), (320, 180)),
            other => panic!("unexpected packet: {other:?}"),
        }

        // Switch to side-by-side: the 640x360 composite becomes a 640x360 full frame.
        shared.set_side_by_side(true);
        shared
            .frames
            .publish(640, 360, solid_bgra(640, 360, [40, 50, 60, 255]));
        let side = recv_until(&mut rx, Duration::from_secs(2), |p| {
            matches!(p, PacketView::Full { .. })
        })
        .expect("side-by-side full frame");
        match parse_packet(side.bytes.as_ref()) {
            Some(PacketView::Full { width, height, .. }) => {
                assert_eq!((width, height), (640, 360))
            }
            other => panic!("unexpected packet: {other:?}"),
        }
        assert_eq!(shared.stream_dimensions(), (640, 360));

        // Selecting the portrait right monitor returns to a single 320x360 stream.
        shared.set_monitor(1);
        shared
            .frames
            .publish(320, 360, solid_bgra(320, 360, [70, 80, 90, 255]));
        let picked = recv_until(&mut rx, Duration::from_secs(2), |p| {
            matches!(p, PacketView::Full { .. })
        })
        .expect("selected monitor full frame");
        match parse_packet(picked.bytes.as_ref()) {
            Some(PacketView::Full { width, height, .. }) => {
                assert_eq!((width, height), (320, 360))
            }
            other => panic!("unexpected packet: {other:?}"),
        }
        assert!(picked.seq > side.seq);

        shared.shutdown();
        handle.join().unwrap();
    }

    #[test]
    fn pipeline_prioritises_tiles_near_the_system_cursor() {
        let (w, h) = (512u32, 256u32); // native at Balanced: 4x2 tiles
        let monitor = test_monitor(w, h);
        let shared = AppShared::new_live(
            vec![monitor.clone()],
            "TESTAB".into(),
            0,
            "127.0.0.1".into(),
            Quality::Balanced,
            0,
            false,
        );
        let mut rx = shared.stream_tx.subscribe();
        let pipe_shared = shared.clone();
        let handle = std::thread::spawn(move || run_pipeline(pipe_shared));

        let mut frame = solid_bgra(w, h, [10, 20, 30, 255]);
        shared.frames.publish(w, h, frame.clone());
        let _full = recv_until(&mut rx, Duration::from_secs(2), |p| {
            matches!(p, PacketView::Full { .. })
        })
        .expect("initial full frame");

        // Synthesize a cursor at the bottom-right tile (tile 7); no OS input.
        assert!(
            shared
                .input
                .update_cursor_position(&monitor, Some((500, 250)))
        );
        // Change the far top-left tile 0 and the cursor tile 7. The cursor
        // tile must be hot and arrive first even with no tablet pointer.
        fill_rect(&mut frame, w, 8, 8, 8, 8, [240, 240, 240, 255]);
        fill_rect(&mut frame, w, 480, 232, 8, 8, [240, 40, 40, 255]);
        shared.frames.publish(w, h, frame);
        let first = recv_until(&mut rx, Duration::from_secs(2), |p| {
            matches!(p, PacketView::Tile { .. })
        })
        .expect("first tile");
        let second = recv_until(&mut rx, Duration::from_secs(2), |p| {
            matches!(p, PacketView::Tile { .. })
        })
        .expect("second tile");
        let index_of = |p: &Arc<EncodedPacket>| match parse_packet(p.bytes.as_ref()) {
            Some(PacketView::Tile { index, .. }) => index,
            _ => panic!("expected tile"),
        };
        assert_eq!(index_of(&first), 7, "cursor tile must arrive first");
        assert_eq!(index_of(&second), 0, "far background tile follows");
        assert_eq!(first.hot_tiles, 1);
        assert_eq!(second.hot_tiles, 0);

        shared.shutdown();
        handle.join().unwrap();
    }

    #[test]
    fn scaled_preset_resizes_into_reused_buffers_and_streams() {
        let (w, h) = (1920u32, 1080u32);
        let shared = AppShared::new_live(
            vec![test_monitor(w, h)],
            "TESTAB".into(),
            0,
            "127.0.0.1".into(),
            Quality::Saver, // 1024x576 cap -> exercises the downscale path
            0,
            false,
        );
        let mut rx = shared.stream_tx.subscribe();
        let pipe_shared = shared.clone();
        let handle = std::thread::spawn(move || run_pipeline(pipe_shared));

        let mut frame = solid_bgra(w, h, [20, 30, 40, 255]);
        shared.frames.publish(w, h, frame.clone());
        let full = recv_until(&mut rx, Duration::from_secs(3), |p| {
            matches!(p, PacketView::Full { .. })
        })
        .expect("initial full frame");
        match parse_packet(full.bytes.as_ref()) {
            Some(PacketView::Full { width, height, .. }) => {
                assert_eq!((width, height), (1024, 576))
            }
            other => panic!("unexpected packet: {other:?}"),
        }
        // Small change: stays on the tile path and updates only the changed tile.
        fill_rect(&mut frame, w, 10, 10, 8, 8, [250, 250, 250, 255]);
        shared.frames.publish(w, h, frame);
        let tile = recv_until(&mut rx, Duration::from_secs(2), |p| {
            matches!(p, PacketView::Tile { .. })
        })
        .expect("tile update after small change");
        assert!(tile.bytes.len() < full.bytes.len());

        shared.shutdown();
        handle.join().unwrap();
    }

    #[test]
    fn keyframe_request_produces_full_frame_even_with_small_change() {
        let (w, h) = (256u32, 128u32);
        let shared = AppShared::new_live(
            vec![test_monitor(w, h)],
            "TESTAB".into(),
            0,
            "127.0.0.1".into(),
            Quality::Saver,
            0,
            false,
        );
        let mut rx = shared.stream_tx.subscribe();
        let pipe_shared = shared.clone();
        let handle = std::thread::spawn(move || run_pipeline(pipe_shared));

        let mut frame = solid_bgra(w, h, [10, 20, 30, 255]);
        shared.frames.publish(w, h, frame.clone());
        let _full = recv_until(&mut rx, Duration::from_secs(2), |p| {
            matches!(p, PacketView::Full { .. })
        })
        .expect("initial full frame");

        // Request a keyframe, then wait so the pipeline consumes the Keyframe
        // wake-up before a new frame with only one changed pixel is published.
        shared.frames.request_keyframe();
        std::thread::sleep(Duration::from_millis(40));
        fill_rect(&mut frame, w, 4, 4, 4, 4, [250, 250, 250, 255]);
        shared.frames.publish(w, h, frame);
        let next = recv_until(&mut rx, Duration::from_secs(2), |p| {
            matches!(p, PacketView::Full { .. } | PacketView::Tile { .. })
        })
        .expect("packet after keyframe request");
        assert!(
            matches!(
                parse_packet(next.bytes.as_ref()),
                Some(PacketView::Full { .. })
            ),
            "a keyframe request must force a full frame, got {:?}",
            parse_packet(next.bytes.as_ref()).map(|p| match p {
                PacketView::Full { .. } => "full",
                PacketView::Tile { .. } => "tile",
                PacketView::Band { .. } => "band",
            })
        );
        shared.shutdown();
        handle.join().unwrap();
    }

    #[test]
    fn preview_pauses_while_hidden_and_resumes_when_visible() {
        let (w, h) = (128u32, 64u32);
        let shared = AppShared::new_live(
            vec![test_monitor(w, h)],
            "TESTAB".into(),
            0,
            "127.0.0.1".into(),
            Quality::Saver,
            0,
            false,
        );
        shared.set_ui_visible(false);
        let pipe_shared = shared.clone();
        let handle = std::thread::spawn(move || run_pipeline(pipe_shared));

        shared
            .frames
            .publish(w, h, solid_bgra(w, h, [10, 20, 30, 255]));
        std::thread::sleep(Duration::from_millis(120));
        assert!(
            shared.preview.lock().unwrap().is_none(),
            "hidden window must skip preview work"
        );

        shared.set_ui_visible(true);
        shared
            .frames
            .publish(w, h, solid_bgra(w, h, [40, 50, 60, 255]));
        assert!(
            wait_until(
                || shared.preview.lock().unwrap().is_some(),
                Duration::from_secs(2)
            ),
            "visible window should receive a preview"
        );
        let first_seq = shared.preview.lock().unwrap().as_ref().unwrap().seq;

        shared.set_ui_visible(false);
        std::thread::sleep(Duration::from_millis(PREVIEW_INTERVAL_MS + 40));
        shared
            .frames
            .publish(w, h, solid_bgra(w, h, [70, 80, 90, 255]));
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(
            shared.preview.lock().unwrap().as_ref().unwrap().seq,
            first_seq,
            "hidden window must stop preview updates again"
        );

        shared.shutdown();
        handle.join().unwrap();
    }

    #[test]
    fn pipeline_parks_when_idle_and_wakes_with_a_full_frame_for_a_new_client() {
        let (w, h) = (128u32, 64u32);
        let shared = AppShared::new_live(
            vec![test_monitor(w, h)],
            "TESTAB".into(),
            0,
            "127.0.0.1".into(),
            Quality::Saver,
            0,
            false,
        );
        shared.idle_sleep_after_ms.store(60, Ordering::Relaxed);
        let pipe_shared = shared.clone();
        let handle = std::thread::spawn(move || run_pipeline(pipe_shared));

        // No client yet: the frame only feeds the desktop preview, then the
        // pipeline parks after the idle timeout and drops the raw buffers.
        shared
            .frames
            .publish(w, h, solid_bgra(w, h, [10, 20, 30, 255]));
        let start = Instant::now();
        while !(shared.is_sleeping() && shared.frames.latest().is_none())
            && start.elapsed() < Duration::from_secs(3)
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            shared.is_sleeping(),
            "pipeline should enter idle sleep without clients"
        );
        assert!(
            shared.frames.latest().is_none(),
            "sleeping drops the buffered raw frame"
        );
        let snap = shared.snapshot();
        assert!(snap.sleeping);
        assert_eq!(snap.clients, 0);
        assert_eq!(snap.stream_fps, 0.0);
        assert_eq!(snap.bandwidth_mbps, 0.0);

        // A client connects: subscribe first, then wake, as the WS handler does.
        let mut rx = shared.stream_tx.subscribe();
        shared.client_connected();
        assert!(
            !shared.is_sleeping(),
            "a client connection wakes the pipeline"
        );
        shared
            .frames
            .publish(w, h, solid_bgra(w, h, [40, 50, 60, 255]));
        let full = recv_until(&mut rx, Duration::from_secs(2), |p| {
            matches!(p, PacketView::Full { .. })
        })
        .expect("full frame after waking");
        assert!(matches!(
            parse_packet(full.bytes.as_ref()),
            Some(PacketView::Full {
                width: 128,
                height: 64,
                ..
            })
        ));

        // Last client leaves: the pipeline parks again after the timeout.
        shared.client_disconnected();
        drop(rx);
        let start = Instant::now();
        while !(shared.is_sleeping() && shared.frames.latest().is_none())
            && start.elapsed() < Duration::from_secs(3)
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            shared.is_sleeping(),
            "pipeline should sleep again once the client is gone"
        );
        assert!(shared.frames.latest().is_none());

        shared.shutdown();
        handle.join().unwrap();
    }

    #[test]
    fn complete_frame_pacing_helper_respects_the_minimum_interval() {
        let t0 = Instant::now();
        assert!(full_frame_due(None, t0), "first frame is always due");
        assert!(!full_frame_due(Some(t0), t0 + Duration::from_millis(16)));
        assert!(!full_frame_due(Some(t0), t0 + Duration::from_millis(29)));
        assert!(full_frame_due(Some(t0), t0 + Duration::from_millis(30)));
    }

    #[test]
    fn band_frames_require_every_client_to_opt_in() {
        let shared = AppShared::new_live(
            vec![test_monitor(1920, 1080)],
            "TESTAB".into(),
            0,
            "127.0.0.1".into(),
            Quality::Crisp,
            0,
            false,
        );
        assert!(!band_full_allowed(&shared));
        shared.clients.store(1, Ordering::Relaxed);
        assert!(
            !band_full_allowed(&shared),
            "legacy client keeps single Full frames"
        );
        shared.band_clients.store(1, Ordering::Relaxed);
        assert!(band_full_allowed(&shared));
        shared.clients.store(2, Ordering::Relaxed);
        assert!(
            !band_full_allowed(&shared),
            "one legacy client disables bands"
        );
        shared.band_clients.store(2, Ordering::Relaxed);
        assert!(band_full_allowed(&shared));
        let ranges = band_ranges(1080, BAND_COUNT);
        assert_eq!(
            ranges,
            vec![(0, 0, 270), (1, 270, 270), (2, 540, 270), (3, 810, 270)]
        );
        let ranges = band_ranges(810, BAND_COUNT);
        assert_eq!(ranges.iter().map(|r| r.2).sum::<u16>(), 810);
        assert_eq!(ranges[0].1, 0);
        for pair in ranges.windows(2) {
            assert_eq!(pair[1].1, pair[0].1 + pair[0].2);
        }
    }

    #[test]
    fn band_capable_client_gets_parallel_band_frames_then_tiles() {
        let (w, h) = (1024u32, 576u32);
        let shared = AppShared::new_live(
            vec![test_monitor(w, h)],
            "TESTAB".into(),
            0,
            "127.0.0.1".into(),
            Quality::Saver, // native 1024x576, tall enough for four bands
            0,
            false,
        );
        shared.clients.store(1, Ordering::Relaxed);
        shared.band_clients.store(1, Ordering::Relaxed);
        let mut rx = shared.stream_tx.subscribe();
        let pipe_shared = shared.clone();
        let handle = std::thread::spawn(move || run_pipeline(pipe_shared));

        let mut frame = solid_bgra(w, h, [30, 40, 50, 255]);
        shared.frames.publish(w, h, frame.clone());
        let mut bands = Vec::new();
        let start = Instant::now();
        while bands.len() < BAND_COUNT && start.elapsed() < Duration::from_secs(2) {
            match rx.try_recv() {
                Ok(pkt) => bands.push(pkt),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty) => {
                    std::thread::sleep(Duration::from_millis(2))
                }
                Err(_) => break,
            }
        }
        assert_eq!(
            bands.len(),
            BAND_COUNT,
            "a band-capable client should receive four bands"
        );
        let mut expected_y = 0u16;
        for (i, pkt) in bands.iter().enumerate() {
            assert!(matches!(pkt.kind, PacketKind::Band));
            assert_eq!(pkt.is_frame_start, i == 0);
            match parse_packet(pkt.bytes.as_ref()) {
                Some(PacketView::Band {
                    seq,
                    index,
                    count,
                    width,
                    height,
                    tile_size,
                    quality,
                    y,
                    band_h,
                    jpeg,
                }) => {
                    assert_eq!((index, count), (i as u16, BAND_COUNT as u16));
                    assert_eq!((width, height, tile_size), (1024, 576, 128));
                    assert_eq!(quality, Quality::Saver.full_quality());
                    assert_eq!(y, expected_y);
                    assert!(band_h > 0);
                    expected_y += band_h;
                    assert_eq!(&jpeg[..2], &[0xFF, 0xD8]);
                    assert_eq!(seq, bands[0].seq, "bands share one frame sequence");
                }
                other => panic!("expected band packet, got {other:?}"),
            }
        }
        assert_eq!(expected_y, 576, "bands must tile the full frame height");
        assert!(bands[0].bytes.len() > 100);

        // After the full frame, a small change goes back to a single Tile packet.
        fill_rect(&mut frame, w, 8, 8, 8, 8, [245, 245, 245, 255]);
        shared.frames.publish(w, h, frame);
        let tile = recv_until(&mut rx, Duration::from_secs(2), |p| {
            matches!(p, PacketView::Tile { .. })
        })
        .expect("tile update after small change");
        assert!(!tile.is_frame_start);

        shared.shutdown();
        handle.join().unwrap();
    }

    #[test]
    fn scaled_tile_crop_resize_matches_full_frame_resize_exactly() {
        let (w, h) = (1920u32, 1080u32);
        let mut src = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                let a = ((x * 7 + y * 3) & 255) as u8;
                src[i] = a;
                src[i + 1] = a.rotate_left(1) ^ (x & 31) as u8;
                src[i + 2] = 255 - a;
                src[i + 3] = 255;
            }
        }
        for (sw, sh) in [(1440u32, 810u32), (1024, 576)] {
            let mut full_resizer = Resizer::new();
            let full = resize_bgra(&mut full_resizer, w, h, &src, sw, sh).unwrap();
            let mut tile_resizer = Resizer::new();
            let mut work = vec![0u8; (sw * sh * 4) as usize];
            let grid = TileGrid::new(sw, sh);
            for tile in &grid.tiles {
                resize_tile_into_bgra(&mut tile_resizer, w, h, &src, sw, sh, &mut work, tile)
                    .unwrap();
            }
            assert_eq!(
                work, full,
                "{sw}x{sh} tile-cropped resize must match full resize"
            );
        }
    }

    #[test]
    fn downscaled_tile_update_resizes_only_the_changed_destination_tile() {
        // 1152x648 -> Saver 1024x576 (non-native path).
        let (w, h) = (1152u32, 648u32);
        let shared = AppShared::new_live(
            vec![test_monitor(w, h)],
            "TESTAB".into(),
            0,
            "127.0.0.1".into(),
            Quality::Saver,
            0,
            false,
        );
        shared.set_ui_visible(false);
        let mut rx = shared.stream_tx.subscribe();
        let pipe_shared = shared.clone();
        let handle = std::thread::spawn(move || run_pipeline(pipe_shared));

        let mut frame = solid_bgra(w, h, [20, 30, 40, 255]);
        shared.frames.publish(w, h, frame.clone());
        let full = recv_until(&mut rx, Duration::from_secs(3), |p| {
            matches!(p, PacketView::Full { .. })
        })
        .expect("initial Downscaled full frame");
        match parse_packet(full.bytes.as_ref()) {
            Some(PacketView::Full { width, height, .. }) => {
                assert_eq!((width, height), (1024, 576))
            }
            other => panic!("unexpected packet: {other:?}"),
        }

        // Source pixels 500..508,500..508 lie within one source tile and map
        // into destination tile (3,3) (x/y 384..512) of the 1024x576 stream.
        fill_rect(&mut frame, w, 500, 500, 8, 8, [245, 245, 245, 255]);
        shared.frames.publish(w, h, frame.clone());
        let tile = recv_until(&mut rx, Duration::from_secs(2), |p| {
            matches!(p, PacketView::Tile { .. })
        })
        .expect("downscaled tile update");
        match parse_packet(tile.bytes.as_ref()) {
            Some(PacketView::Tile {
                index,
                x,
                y,
                w: tw,
                h: th,
                ..
            }) => {
                assert_eq!(index, 3 * 8 + 3);
                assert_eq!((x, y, tw, th), (384, 384, 128, 128));
            }
            other => panic!("unexpected packet: {other:?}"),
        }

        // A second small change elsewhere updates only its own tile as well.
        fill_rect(&mut frame, w, 100, 100, 6, 6, [10, 200, 90, 255]);
        shared.frames.publish(w, h, frame);
        let tile2 = recv_until(&mut rx, Duration::from_secs(2), |p| {
            matches!(p, PacketView::Tile { .. })
        })
        .expect("second downscaled tile update");
        match parse_packet(tile2.bytes.as_ref()) {
            Some(PacketView::Tile { index, x, y, .. }) => {
                assert_eq!(index, 0);
                assert_eq!((x, y), (0, 0));
            }
            other => panic!("unexpected packet: {other:?}"),
        }

        shared.shutdown();
        handle.join().unwrap();
    }

    #[test]
    fn preview_dims_follow_target_device_width_and_source_aspect() {
        assert_eq!(preview_dims(1920, 1080, 768), (768, 432));
        assert_eq!(preview_dims(1920, 1080, 1153), (1152, 648));
        assert_eq!(preview_dims(1440, 900, 768), (768, 480));
        assert_eq!(preview_dims(1366, 768, 1152), (1152, 648));
        // Never upscale past the captured monitor's native resolution.
        assert_eq!(preview_dims(1024, 768, 1536), (1024, 768));
    }

    #[test]
    fn preview_downscale_uses_lanczos3_convolution() {
        assert!(matches!(
            preview_resize_options().algorithm,
            ResizeAlg::Convolution(FilterType::Lanczos3)
        ));
        assert!(!preview_resize_options().mul_div_alpha);
    }

    #[test]
    fn preview_worker_renders_reported_device_width_rgba() {
        let (w, h) = (640u32, 360u32);
        let shared = AppShared::new_live(
            vec![test_monitor(w, h)],
            "TESTAB".into(),
            0,
            "127.0.0.1".into(),
            Quality::Saver,
            0,
            false,
        );
        shared.set_ui_visible(false);
        shared.set_preview_target_width(320);
        assert_eq!(shared.preview_target_width(), 320);
        let pipe_shared = shared.clone();
        let handle = std::thread::spawn(move || run_pipeline(pipe_shared));

        shared
            .frames
            .publish(w, h, solid_bgra(w, h, [10, 20, 30, 255]));
        std::thread::sleep(Duration::from_millis(80));
        assert!(
            shared.preview.lock().unwrap().is_none(),
            "hidden window must skip preview work"
        );

        shared.set_ui_visible(true);
        shared
            .frames
            .publish(w, h, solid_bgra(w, h, [10, 20, 30, 255]));
        assert!(
            wait_until(
                || shared.preview.lock().unwrap().is_some(),
                Duration::from_secs(2)
            ),
            "visible window should receive a preview from the worker thread"
        );
        let preview = shared.preview.lock().unwrap().as_ref().unwrap().clone();
        assert_eq!((preview.width, preview.height), (320, 180));
        assert_eq!(preview.rgba.len(), 320 * 180 * 4);
        assert_eq!(&preview.rgba[0..4], &[30, 20, 10, 255]);

        shared.shutdown();
        handle.join().unwrap();
    }
}
