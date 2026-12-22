//! Mouse/keyboard/scroll input injection, Apple Pencil activity tracking and
//! system-cursor focus tracking.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crate::monitors::{DisplayLayout, MonitorInfo};

// Platform-neutral mouse event flags. The numeric values intentionally match
// the Windows SendInput MOUSEEVENTF_* constants so the Windows backend can pass
// them straight through; the Linux backend decodes the same bits for XTest.
pub const FLAG_MOVE: u32 = 0x0001;
pub const FLAG_LEFTDOWN: u32 = 0x0002;
pub const FLAG_LEFTUP: u32 = 0x0004;
pub const FLAG_RIGHTDOWN: u32 = 0x0008;
pub const FLAG_RIGHTUP: u32 = 0x0010;
pub const FLAG_MIDDLEDOWN: u32 = 0x0020;
pub const FLAG_MIDDLEUP: u32 = 0x0040;
pub const FLAG_VIRTUALDESK: u32 = 0x4000;
pub const FLAG_ABSOLUTE: u32 = 0x8000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

impl MouseButton {
    pub fn parse(value: Option<&str>) -> Self {
        match value.unwrap_or("left").to_ascii_lowercase().as_str() {
            "right" => Self::Right,
            "middle" => Self::Middle,
            _ => Self::Left,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Middle => "middle",
        }
    }

    pub fn down_flag(self) -> u32 {
        match self {
            Self::Left => FLAG_LEFTDOWN,
            Self::Right => FLAG_RIGHTDOWN,
            Self::Middle => FLAG_MIDDLEDOWN,
        }
    }

    pub fn up_flag(self) -> u32 {
        match self {
            Self::Left => FLAG_LEFTUP,
            Self::Right => FLAG_RIGHTUP,
            Self::Middle => FLAG_MIDDLEUP,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum PointerKind {
    Pen,
    Mouse,
    Touch,
    Unknown,
}

impl PointerKind {
    pub fn parse(value: Option<&str>) -> Self {
        match value.unwrap_or("").to_ascii_lowercase().as_str() {
            "pen" => Self::Pen,
            "mouse" => Self::Mouse,
            "touch" => Self::Touch,
            _ => Self::Unknown,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Pen => "Apple Pencil",
            Self::Mouse => "Mouse",
            Self::Touch => "Touch",
            Self::Unknown => "Pointer",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointerAction {
    Down,
    Move,
    Up,
    Hover,
    Cancel,
}

impl PointerAction {
    pub fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "down" => Some(Self::Down),
            "move" => Some(Self::Move),
            "up" => Some(Self::Up),
            "hover" => Some(Self::Hover),
            "cancel" => Some(Self::Cancel),
            _ => None,
        }
    }

    pub fn releases(self) -> bool {
        matches!(self, Self::Up | Self::Cancel)
    }
}

/// One low-level mouse event: flags plus normalized absolute coordinates
/// (0..65535 across the virtual desktop when FLAG_ABSOLUTE is set).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MouseEvent {
    pub flags: u32,
    pub dx: i32,
    pub dy: i32,
}

/// One key press from the remote keyboard. `code` is the browser's physical
/// `KeyboardEvent.code` (preferred so shortcuts work across layouts) and `key`
/// is the logical key name or character fallback.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KeyInput {
    pub key: String,
    pub code: String,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub meta: bool,
}

impl KeyInput {
    /// Validate and parse a `key` client message. Returns None for empty or
    /// oversized fields so malformed messages are ignored.
    pub fn from_message(key: &str, code: Option<&str>, modifiers: &[String]) -> Option<Self> {
        let key = key.trim();
        let code = code.unwrap_or("").trim();
        if key.is_empty() || key.len() > 32 || code.len() > 32 {
            return None;
        }
        let mut out = Self {
            key: key.to_owned(),
            code: code.to_owned(),
            ..Self::default()
        };
        for modifier in modifiers {
            match modifier.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => out.ctrl = true,
                "alt" | "option" => out.alt = true,
                "shift" => out.shift = true,
                "meta" | "cmd" | "command" | "win" | "super" => out.meta = true,
                _ => {}
            }
        }
        Some(out)
    }
}

/// Maximum characters accepted in one `text` client message.
pub const MAX_TEXT_CHARS: usize = 1024;
/// Maximum wheel notches accepted in one `scroll` client message per axis.
pub const MAX_SCROLL_NOTCHES: i32 = 20;
/// Maximum simultaneous native touch contacts injected on the PC.
pub const MAX_TOUCH_CONTACTS: usize = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TouchAction {
    Down,
    Move,
    Up,
    Cancel,
}

impl TouchAction {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "down" | "start" => Some(Self::Down),
            "move" => Some(Self::Move),
            "up" | "end" => Some(Self::Up),
            "cancel" => Some(Self::Cancel),
            _ => None,
        }
    }
}

/// One touch contact from a browser `touch` message. Coordinates are
/// normalized over the composed stream canvas (0..1).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TouchPoint {
    pub id: u32,
    pub x: f32,
    pub y: f32,
    pub pressure: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TouchPhase {
    Down,
    Move,
    Up,
    Cancel,
}

/// One contact in a complete native touch frame. `id` is the backend contact
/// slot (0..MAX_TOUCH_CONTACTS) and x/y are physical desktop pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TouchContact {
    pub id: u32,
    pub x: i32,
    pub y: i32,
    pub pressure: f32,
    pub phase: TouchPhase,
}

/// Platform input backend, abstracted so state transitions can be unit tested
/// and so each OS only implements event injection and the virtual-screen rect.
/// Keyboard and scroll defaults report an error for backends without support.
pub trait MouseSink: Send + Sync {
    fn send(&self, events: &[MouseEvent]) -> Result<(), String>;
    /// Virtual screen rectangle: left, top, width, height.
    fn virtual_screen(&self) -> (i32, i32, i32, i32);

    /// Press and release one key (with any modifiers) once.
    fn send_key(&self, _key: &KeyInput) -> Result<(), String> {
        Err("keyboard input injection is not implemented on this platform yet".to_owned())
    }

    /// Type literal text (Unicode where the platform supports it).
    fn send_text(&self, _text: &str) -> Result<(), String> {
        Err("keyboard input injection is not implemented on this platform yet".to_owned())
    }

    /// Scroll by whole wheel notches: positive `dy` scrolls up, positive `dx`
    /// scrolls right.
    fn send_scroll(&self, _dx: i32, _dy: i32) -> Result<(), String> {
        Err("scroll input injection is not implemented on this platform yet".to_owned())
    }

    /// Whether this backend can inject native multi-touch contacts (Windows
    /// touch injection). Backends without it use the browser's fallback
    /// mouse/wheel remote gestures.
    fn supports_touch(&self) -> bool {
        false
    }

    /// Inject one complete native touch frame. Every active contact must be
    /// present; ending contacts use `Up`/`Cancel`, continuing contacts `Move`.
    fn send_touch(&self, _contacts: &[TouchContact]) -> Result<(), String> {
        Err("native touch input injection is not implemented on this platform yet".to_owned())
    }
}

#[cfg(target_os = "windows")]
#[path = "input_windows.rs"]
mod backend;
#[cfg(target_os = "linux")]
#[path = "input_linux.rs"]
mod backend;
#[cfg(not(any(target_os = "windows", target_os = "linux")))]
#[path = "input_unsupported.rs"]
mod backend;

/// Convert a monitor pixel to the 0..65535 absolute coordinate space of the
/// whole virtual desktop (used with MOUSEEVENTF_VIRTUALDESK).
pub fn to_virtual_absolute(px: i32, py: i32, virtual_rect: (i32, i32, i32, i32)) -> (i32, i32) {
    let (vx, vy, vw, vh) = virtual_rect;
    let x = norm_axis(px, vx, vw);
    let y = norm_axis(py, vy, vh);
    (x, y)
}

fn norm_axis(value: i32, origin: i32, size: i32) -> i32 {
    if size <= 1 {
        return 0;
    }
    let rel = (value as i64 - origin as i64).clamp(0, size as i64 - 1);
    let norm = ((rel * 65535 + ((size as i64 - 1) / 2)) / (size as i64 - 1)).clamp(0, 65535);
    norm as i32
}

fn move_event(flags: u32, nx: i32, ny: i32) -> MouseEvent {
    MouseEvent {
        flags: flags | FLAG_MOVE | FLAG_ABSOLUTE | FLAG_VIRTUALDESK,
        dx: nx,
        dy: ny,
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PenSnapshot {
    pub has_position: bool,
    pub x: f32,
    pub y: f32,
    pub vx: f32,
    pub vy: f32,
    pub active: bool,
    pub down: bool,
    pub pressure: f32,
    pub pointer: PointerKind,
    pub button: MouseButton,
    pub age_ms: u64,
}

impl Default for PenSnapshot {
    fn default() -> Self {
        Self {
            has_position: false,
            x: 0.5,
            y: 0.5,
            vx: 0.0,
            vy: 0.0,
            active: false,
            down: false,
            pressure: 0.0,
            pointer: PointerKind::Unknown,
            button: MouseButton::Left,
            age_ms: u64::MAX,
        }
    }
}

struct PenInner {
    has_position: bool,
    x: f32,
    y: f32,
    vx: f32,
    vy: f32,
    last_time: Option<Instant>,
    last_ms: u64,
    down: bool,
    pressure: f32,
    pointer: PointerKind,
    button: MouseButton,
}

/// Tracks the latest pointer sample from the tablet for UI status and for the
/// stream scheduler's pen-focus prediction.
pub struct PenTracker {
    started: Instant,
    inner: Mutex<PenInner>,
}

/// How long after the last pointer sample the pen is still considered active.
pub const PEN_ACTIVE_MS: u64 = 900;

impl PenTracker {
    pub fn new() -> Self {
        Self {
            started: Instant::now(),
            inner: Mutex::new(PenInner {
                has_position: false,
                x: 0.5,
                y: 0.5,
                vx: 0.0,
                vy: 0.0,
                last_time: None,
                last_ms: 0,
                down: false,
                pressure: 0.0,
                pointer: PointerKind::Unknown,
                button: MouseButton::Left,
            }),
        }
    }

    fn now_ms(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.started).as_millis() as u64
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update(
        &self,
        action: PointerAction,
        x: f32,
        y: f32,
        pressure: f32,
        pointer: PointerKind,
        button: MouseButton,
        now: Instant,
    ) {
        let x = if x.is_finite() {
            x.clamp(0.0, 1.0)
        } else {
            0.5
        };
        let y = if y.is_finite() {
            y.clamp(0.0, 1.0)
        } else {
            0.5
        };
        let mut p = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(last) = p.last_time {
            let dt = now.saturating_duration_since(last).as_secs_f32();
            if dt >= 0.003 && dt <= 0.15 && p.has_position && !matches!(action, PointerAction::Down)
            {
                let sx = ((x - p.x) / dt).clamp(-6.0, 6.0);
                let sy = ((y - p.y) / dt).clamp(-6.0, 6.0);
                p.vx = p.vx * 0.45 + sx * 0.55;
                p.vy = p.vy * 0.45 + sy * 0.55;
            } else if dt > 0.15 {
                p.vx = 0.0;
                p.vy = 0.0;
            }
        }
        match action {
            PointerAction::Down => {
                p.down = true;
                p.vx = 0.0;
                p.vy = 0.0;
            }
            PointerAction::Up | PointerAction::Cancel => {
                p.down = false;
                p.vx *= 0.35;
                p.vy *= 0.35;
            }
            PointerAction::Hover => {
                p.down = false;
            }
            PointerAction::Move => {}
        }
        p.x = x;
        p.y = y;
        p.has_position = true;
        p.last_time = Some(now);
        p.last_ms = self.now_ms(now);
        p.pressure = if pressure.is_finite() {
            pressure.clamp(0.0, 1.0)
        } else {
            0.0
        };
        p.pointer = pointer;
        p.button = button;
    }

    pub fn snapshot(&self, now: Instant) -> PenSnapshot {
        let p = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let now_ms = self.now_ms(now);
        let age_ms = now_ms.saturating_sub(p.last_ms);
        PenSnapshot {
            has_position: p.has_position,
            x: p.x,
            y: p.y,
            vx: p.vx,
            vy: p.vy,
            active: p.has_position && age_ms <= PEN_ACTIVE_MS,
            down: p.down,
            pressure: p.pressure,
            pointer: p.pointer,
            button: p.button,
            age_ms,
        }
    }
}

impl Default for PenTracker {
    fn default() -> Self {
        Self::new()
    }
}

/// Live focus snapshot for the real PC mouse cursor mapped onto the captured
/// display. `active` stays true while the cursor is visible inside that
/// monitor; `age_ms` is time since it last moved (the fast-cadence window).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CursorSnapshot {
    pub active: bool,
    pub x: f32,
    pub y: f32,
    pub vx: f32,
    pub vy: f32,
    pub age_ms: u64,
}

impl Default for CursorSnapshot {
    fn default() -> Self {
        Self {
            active: false,
            x: 0.5,
            y: 0.5,
            vx: 0.0,
            vy: 0.0,
            age_ms: u64::MAX,
        }
    }
}

struct CursorInner {
    layout: Option<DisplayLayout>,
    active: bool,
    x: f32,
    y: f32,
    vx: f32,
    vy: f32,
    last_time: Option<Instant>,
    last_motion: Option<Instant>,
    last_px: Option<(i32, i32)>,
}

/// Tracks the real OS cursor position (sampled by the capture thread) so the
/// stream scheduler can give the same hot-tile treatment to areas around the
/// mouse cursor as it does around the pen. Pure state: never injects input.
pub struct CursorTracker {
    inner: Mutex<CursorInner>,
}

/// Velocity from older movement is dropped after this age.
const CURSOR_VELOCITY_MAX_AGE_MS: u64 = 200;

impl CursorTracker {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(CursorInner {
                layout: None,
                active: false,
                x: 0.5,
                y: 0.5,
                vx: 0.0,
                vy: 0.0,
                last_time: None,
                last_motion: None,
                last_px: None,
            }),
        }
    }

    /// Feed the latest global cursor sample for the captured display layout.
    /// `None` means the cursor is hidden or unavailable. Returns true when the
    /// cursor lies inside one of the panels and moved since the previous sample
    /// (including first appearance).
    pub fn update(
        &self,
        layout: &DisplayLayout,
        position: Option<(i32, i32)>,
        now: Instant,
    ) -> bool {
        let mapped = position.and_then(|(px, py)| {
            layout
                .cursor_normalized(px, py)
                .map(|(nx, ny)| (px, py, nx, ny))
        });
        let mut p = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if p.layout.as_ref() != Some(layout) {
            p.layout = Some(layout.clone());
            p.active = false;
            p.vx = 0.0;
            p.vy = 0.0;
            p.last_time = None;
            p.last_motion = None;
            p.last_px = None;
        }
        let Some((px, py, nx, ny)) = mapped else {
            p.active = false;
            p.vx = 0.0;
            p.vy = 0.0;
            p.last_time = None;
            p.last_motion = None;
            p.last_px = None;
            return false;
        };
        let first = !p.active;
        let same_px = p.last_px == Some((px, py));
        let moved = first || !same_px;
        if first {
            p.vx = 0.0;
            p.vy = 0.0;
            p.last_motion = Some(now);
        } else if same_px {
            // Stationary cursor: no lookahead and no fast-capture window.
            p.vx = 0.0;
            p.vy = 0.0;
        } else {
            if let Some(last) = p.last_time {
                let dt = now.saturating_duration_since(last).as_secs_f32();
                if (0.0005..=0.20).contains(&dt) {
                    let sx = ((nx - p.x) / dt).clamp(-6.0, 6.0);
                    let sy = ((ny - p.y) / dt).clamp(-6.0, 6.0);
                    p.vx = p.vx * 0.45 + sx * 0.55;
                    p.vy = p.vy * 0.45 + sy * 0.55;
                } else {
                    p.vx = 0.0;
                    p.vy = 0.0;
                }
            }
            p.last_motion = Some(now);
        }
        p.active = true;
        p.x = nx;
        p.y = ny;
        p.last_time = Some(now);
        p.last_px = Some((px, py));
        moved
    }

    pub fn snapshot(&self, now: Instant) -> CursorSnapshot {
        let p = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !p.active {
            return CursorSnapshot::default();
        }
        let age_ms = p
            .last_motion
            .map(|t| now.saturating_duration_since(t).as_millis() as u64)
            .unwrap_or(u64::MAX);
        let stale = age_ms > CURSOR_VELOCITY_MAX_AGE_MS;
        CursorSnapshot {
            active: true,
            x: p.x,
            y: p.y,
            vx: if stale { 0.0 } else { p.vx },
            vy: if stale { 0.0 } else { p.vy },
            age_ms,
        }
    }

    pub fn reset(&self) {
        let mut p = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        p.layout = None;
        p.active = false;
        p.vx = 0.0;
        p.vy = 0.0;
        p.last_time = None;
        p.last_motion = None;
        p.last_px = None;
    }
}

impl Default for CursorTracker {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, Debug)]
struct ActivePress {
    client_id: u64,
    button: MouseButton,
}

#[derive(Default)]
struct InjectState {
    active: Option<ActivePress>,
    last_norm: Option<(i32, i32)>,
}

struct TouchContactState {
    client_id: u64,
    browser_id: u32,
    slot: u32,
    x_norm: f32,
    y_norm: f32,
    x_px: i32,
    y_px: i32,
    pressure: f32,
}

impl TouchContactState {
    fn contact(&self, phase: TouchPhase) -> TouchContact {
        TouchContact {
            id: self.slot,
            x: self.x_px,
            y: self.y_px,
            pressure: self.pressure,
            phase,
        }
    }
}

#[derive(Default)]
struct TouchState {
    contacts: Vec<TouchContactState>,
}

/// Owns the OS mouse/touch button state and turns authenticated pointer
/// messages into absolute input on the selected display(s).
pub struct InputHub {
    enabled: AtomicBool,
    state: Mutex<InjectState>,
    touches: Mutex<TouchState>,
    sink: Arc<dyn MouseSink>,
    pen: PenTracker,
    cursor: CursorTracker,
    last_error: Mutex<Option<String>>,
}

impl InputHub {
    pub fn new(enabled: bool) -> Self {
        Self::with_sink(enabled, backend::default_sink())
    }

    pub fn with_sink(enabled: bool, sink: Arc<dyn MouseSink>) -> Self {
        Self {
            enabled: AtomicBool::new(enabled),
            state: Mutex::new(InjectState::default()),
            touches: Mutex::new(TouchState::default()),
            sink,
            pen: PenTracker::new(),
            cursor: CursorTracker::new(),
            last_error: Mutex::new(None),
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Release);
        if !enabled {
            self.release_all();
        }
    }

    pub fn last_error(&self) -> Option<String> {
        self.last_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn record_error(&self, result: Result<(), String>) {
        if let Err(err) = result {
            *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(err);
        }
    }

    pub fn pen_snapshot(&self) -> PenSnapshot {
        self.pen.snapshot(Instant::now())
    }

    /// Feed the capture thread's latest real-cursor sample for the active
    /// display layout. Does not touch the OS input queue.
    pub fn update_cursor_position_layout(
        &self,
        layout: &DisplayLayout,
        position: Option<(i32, i32)>,
    ) -> bool {
        self.cursor.update(layout, position, Instant::now())
    }

    /// Feed the capture thread's latest real-cursor sample for one monitor.
    pub fn update_cursor_position(
        &self,
        monitor: &MonitorInfo,
        position: Option<(i32, i32)>,
    ) -> bool {
        self.cursor
            .update(&DisplayLayout::single(monitor), position, Instant::now())
    }

    pub fn reset_cursor(&self) {
        self.cursor.reset();
    }

    pub fn cursor_snapshot(&self) -> CursorSnapshot {
        self.cursor.snapshot(Instant::now())
    }

    /// True when the platform backend injects native touch contacts.
    pub fn supports_touch(&self) -> bool {
        self.sink.supports_touch()
    }

    fn free_touch_slot(contacts: &[TouchContactState]) -> Option<u32> {
        (0..MAX_TOUCH_CONTACTS as u32).find(|slot| contacts.iter().all(|c| c.slot != *slot))
    }

    fn sanitize_touch_point(point: &TouchPoint) -> TouchPoint {
        TouchPoint {
            id: point.id,
            x: if point.x.is_finite() {
                point.x.clamp(0.0, 1.0)
            } else {
                0.5
            },
            y: if point.y.is_finite() {
                point.y.clamp(0.0, 1.0)
            } else {
                0.5
            },
            pressure: if point.pressure.is_finite() {
                point.pressure.clamp(0.0, 1.0)
            } else {
                0.5
            },
        }
    }

    /// Forward a native multi-touch frame from an authenticated client. Points
    /// are normalized over the stream canvas and mapped through `layout` onto
    /// the physical displays. Each backend call receives every active contact so
    /// Windows InjectTouchInput can track multi-finger gestures atomically.
    pub fn handle_touch(
        &self,
        client_id: u64,
        action: TouchAction,
        points: &[TouchPoint],
        layout: &DisplayLayout,
    ) {
        let points: Vec<TouchPoint> = points
            .iter()
            .take(MAX_TOUCH_CONTACTS)
            .map(Self::sanitize_touch_point)
            .collect();
        if let Some(first) = points.first() {
            let pointer_action = match action {
                TouchAction::Down => PointerAction::Down,
                TouchAction::Move => PointerAction::Move,
                TouchAction::Up => PointerAction::Up,
                TouchAction::Cancel => PointerAction::Cancel,
            };
            self.pen.update(
                pointer_action,
                first.x,
                first.y,
                first.pressure,
                PointerKind::Touch,
                MouseButton::Left,
                Instant::now(),
            );
        }
        if !self.enabled() {
            return;
        }
        if points.is_empty() && action != TouchAction::Cancel {
            return;
        }
        let mut state = self.touches.lock().unwrap_or_else(|e| e.into_inner());
        match action {
            TouchAction::Down => {
                let mut new_slots: Vec<u32> = Vec::new();
                for p in &points {
                    if let Some(existing) = state
                        .contacts
                        .iter_mut()
                        .find(|c| c.client_id == client_id && c.browser_id == p.id)
                    {
                        let (px, py) = layout.point_pixel(p.x, p.y).unwrap_or((0, 0));
                        existing.x_norm = p.x;
                        existing.y_norm = p.y;
                        existing.x_px = px;
                        existing.y_px = py;
                        existing.pressure = p.pressure;
                    } else if let Some(slot) = Self::free_touch_slot(&state.contacts) {
                        let (px, py) = layout.point_pixel(p.x, p.y).unwrap_or((0, 0));
                        state.contacts.push(TouchContactState {
                            client_id,
                            browser_id: p.id,
                            slot,
                            x_norm: p.x,
                            y_norm: p.y,
                            x_px: px,
                            y_px: py,
                            pressure: p.pressure,
                        });
                        new_slots.push(slot);
                    }
                }
                if new_slots.is_empty() && points.is_empty() {
                    return;
                }
                let frame: Vec<TouchContact> = state
                    .contacts
                    .iter()
                    .map(|c| {
                        let phase = if new_slots.contains(&c.slot) {
                            TouchPhase::Down
                        } else {
                            TouchPhase::Move
                        };
                        c.contact(phase)
                    })
                    .collect();
                let result = self.sink.send_touch(&frame);
                if result.is_err() && !new_slots.is_empty() {
                    let failed = new_slots;
                    state
                        .contacts
                        .retain(|c| !(c.client_id == client_id && failed.contains(&c.slot)));
                }
                drop(state);
                self.record_error(result);
            }
            TouchAction::Move => {
                let mut updated = false;
                for p in &points {
                    if let Some(existing) = state
                        .contacts
                        .iter_mut()
                        .find(|c| c.client_id == client_id && c.browser_id == p.id)
                    {
                        let (px, py) = layout.point_pixel(p.x, p.y).unwrap_or((0, 0));
                        existing.x_norm = p.x;
                        existing.y_norm = p.y;
                        existing.x_px = px;
                        existing.y_px = py;
                        existing.pressure = p.pressure;
                        updated = true;
                    }
                }
                if !updated || state.contacts.is_empty() {
                    return;
                }
                let frame: Vec<TouchContact> = state
                    .contacts
                    .iter()
                    .map(|c| c.contact(TouchPhase::Move))
                    .collect();
                let result = self.sink.send_touch(&frame);
                drop(state);
                self.record_error(result);
            }
            TouchAction::Up => {
                let mut ended = Vec::new();
                for p in &points {
                    if let Some(pos) = state
                        .contacts
                        .iter()
                        .position(|c| c.client_id == client_id && c.browser_id == p.id)
                    {
                        let mut ended_state = state.contacts.remove(pos);
                        let (px, py) = layout.point_pixel(p.x, p.y).unwrap_or((0, 0));
                        ended_state.x_norm = p.x;
                        ended_state.y_norm = p.y;
                        ended_state.x_px = px;
                        ended_state.y_px = py;
                        if p.pressure > 0.0 {
                            ended_state.pressure = p.pressure;
                        }
                        ended.push(ended_state.contact(TouchPhase::Up));
                    }
                }
                if ended.is_empty() {
                    return;
                }
                let mut frame: Vec<TouchContact> = state
                    .contacts
                    .iter()
                    .map(|c| c.contact(TouchPhase::Move))
                    .collect();
                frame.extend(ended);
                let result = self.sink.send_touch(&frame);
                drop(state);
                self.record_error(result);
            }
            TouchAction::Cancel => {
                let only_ids: Option<Vec<u32>> = if points.is_empty() {
                    None
                } else {
                    Some(points.iter().map(|p| p.id).collect())
                };
                let mut remaining = Vec::with_capacity(state.contacts.len());
                let mut ended = Vec::new();
                for c in state.contacts.drain(..) {
                    let owned = c.client_id == client_id;
                    let matches = owned
                        && only_ids
                            .as_ref()
                            .is_none_or(|ids| ids.contains(&c.browser_id));
                    if matches {
                        ended.push(c.contact(TouchPhase::Cancel));
                    } else {
                        remaining.push(c);
                    }
                }
                state.contacts = remaining;
                if ended.is_empty() {
                    return;
                }
                let mut frame: Vec<TouchContact> = state
                    .contacts
                    .iter()
                    .map(|c| c.contact(TouchPhase::Move))
                    .collect();
                frame.extend(ended);
                let result = self.sink.send_touch(&frame);
                drop(state);
                self.record_error(result);
            }
        }
    }

    /// Lift every active touch contact (optionally only one client's) so a
    /// disconnect, pause or display switch can never leave a finger stuck down.
    fn release_touches(&self, client_id: Option<u64>, phase: TouchPhase) {
        let mut state = self.touches.lock().unwrap_or_else(|e| e.into_inner());
        let mut remaining = Vec::with_capacity(state.contacts.len());
        let mut ended = Vec::new();
        for c in state.contacts.drain(..) {
            if client_id.is_none_or(|id| c.client_id == id) {
                ended.push(c.contact(phase));
            } else {
                remaining.push(c);
            }
        }
        state.contacts = remaining;
        if ended.is_empty() {
            return;
        }
        let mut frame: Vec<TouchContact> = state
            .contacts
            .iter()
            .map(|c| c.contact(TouchPhase::Move))
            .collect();
        frame.extend(ended);
        let result = self.sink.send_touch(&frame);
        drop(state);
        self.record_error(result);
    }

    /// Forward one remote keyboard shortcut/key tap from an authenticated
    /// client. Honours the mouse-input pause switch (no injection while off).
    pub fn handle_key(&self, key: &KeyInput) {
        if !self.enabled() {
            return;
        }
        self.record_error(self.sink.send_key(key));
    }

    /// Type literal text from an authenticated client. Oversized messages are
    /// truncated to MAX_TEXT_CHARS.
    pub fn handle_text(&self, text: &str) {
        if !self.enabled() || text.is_empty() {
            return;
        }
        let text: String = text.chars().take(MAX_TEXT_CHARS).collect();
        self.record_error(self.sink.send_text(&text));
    }

    /// Deliver wheel scroll notches (positive dy = up, positive dx = right).
    pub fn handle_scroll(&self, dx: i32, dy: i32) {
        if !self.enabled() {
            return;
        }
        let dx = dx.clamp(-MAX_SCROLL_NOTCHES, MAX_SCROLL_NOTCHES);
        let dy = dy.clamp(-MAX_SCROLL_NOTCHES, MAX_SCROLL_NOTCHES);
        if dx == 0 && dy == 0 {
            return;
        }
        self.record_error(self.sink.send_scroll(dx, dy));
    }

    /// Seed a sample pen position for the offline preview/demo snapshot.
    pub fn seed_demo_pen(&self) {
        self.pen.update(
            PointerAction::Move,
            0.47,
            0.54,
            0.62,
            PointerKind::Pen,
            MouseButton::Left,
            Instant::now(),
        );
    }

    pub fn active_button(&self) -> Option<(u64, MouseButton)> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active
            .map(|a| (a.client_id, a.button))
    }

    /// Handle a pointer sample from a WebSocket client. Coordinates are
    /// normalized over the active display layout; `layout` maps them to the
    /// target monitor's physical pixels (including side-by-side panels).
    #[allow(clippy::too_many_arguments)]
    pub fn handle_pointer_with_layout(
        &self,
        client_id: u64,
        action: PointerAction,
        x_norm: f32,
        y_norm: f32,
        button: MouseButton,
        pointer: PointerKind,
        pressure: f32,
        layout: &DisplayLayout,
    ) {
        let x_norm = if x_norm.is_finite() {
            x_norm.clamp(0.0, 1.0)
        } else {
            0.5
        };
        let y_norm = if y_norm.is_finite() {
            y_norm.clamp(0.0, 1.0)
        } else {
            0.5
        };
        self.pen.update(
            action,
            x_norm,
            y_norm,
            pressure,
            pointer,
            button,
            Instant::now(),
        );
        if !self.enabled() {
            return;
        }
        let virtual_rect = self.sink.virtual_screen();
        if virtual_rect.2 <= 1 || virtual_rect.3 <= 1 {
            return;
        }
        let Some((px, py)) = layout.point_pixel(x_norm, y_norm) else {
            return;
        };
        let (nx, ny) = to_virtual_absolute(px, py, virtual_rect);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match action {
            PointerAction::Down => {
                if let Some(previous) = st.active.take() {
                    if let Some((lx, ly)) = st.last_norm {
                        self.record_error(self.sink.send(&[
                            move_event(0, lx, ly),
                            move_event(previous.button.up_flag(), lx, ly),
                        ]));
                    }
                }
                st.active = Some(ActivePress { client_id, button });
                st.last_norm = Some((nx, ny));
                self.record_error(self.sink.send(&[
                    move_event(0, nx, ny),
                    move_event(button.down_flag(), nx, ny),
                ]));
            }
            PointerAction::Move => {
                if st.active.as_ref().is_some_and(|a| a.client_id != client_id) {
                    return;
                }
                st.last_norm = Some((nx, ny));
                self.record_error(self.sink.send(&[move_event(0, nx, ny)]));
            }
            PointerAction::Hover => {
                // Hover never disturbs an in-progress press from another pointer.
                if st.active.is_some() {
                    return;
                }
                st.last_norm = Some((nx, ny));
                self.record_error(self.sink.send(&[move_event(0, nx, ny)]));
            }
            PointerAction::Up | PointerAction::Cancel => {
                if st.active.as_ref().is_some_and(|a| a.client_id == client_id) {
                    if let Some(active) = st.active.take() {
                        st.last_norm = Some((nx, ny));
                        self.record_error(self.sink.send(&[
                            move_event(0, nx, ny),
                            move_event(active.button.up_flag(), nx, ny),
                        ]));
                    }
                }
            }
        }
    }

    /// Handle a pointer sample from a WebSocket client on one monitor.
    #[allow(clippy::too_many_arguments)]
    pub fn handle_pointer(
        &self,
        client_id: u64,
        action: PointerAction,
        x_norm: f32,
        y_norm: f32,
        button: MouseButton,
        pointer: PointerKind,
        pressure: f32,
        monitor: &MonitorInfo,
    ) {
        self.handle_pointer_with_layout(
            client_id,
            action,
            x_norm,
            y_norm,
            button,
            pointer,
            pressure,
            &DisplayLayout::single(monitor),
        );
    }

    /// Release any held mouse button and lift all native touch contacts. Safe
    /// to call repeatedly.
    pub fn release_all(&self) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(active) = st.active.take() {
                if let Some((nx, ny)) = st.last_norm {
                    self.record_error(self.sink.send(&[
                        move_event(0, nx, ny),
                        move_event(active.button.up_flag(), nx, ny),
                    ]));
                }
            }
        }
        self.release_touches(None, TouchPhase::Up);
    }

    /// Called when a client disconnects: releases the button and any touch
    /// contacts owned by that client.
    pub fn client_disconnected(&self, client_id: u64) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.active.as_ref().is_some_and(|a| a.client_id == client_id) {
                if let Some(active) = st.active.take() {
                    if let Some((nx, ny)) = st.last_norm {
                        self.record_error(self.sink.send(&[
                            move_event(0, nx, ny),
                            move_event(active.button.up_flag(), nx, ny),
                        ]));
                    }
                }
            }
        }
        self.release_touches(Some(client_id), TouchPhase::Up);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct RecordingSink {
        screen: (i32, i32, i32, i32),
        batches: Mutex<Vec<Vec<MouseEvent>>>,
        keys: Mutex<Vec<KeyInput>>,
        texts: Mutex<Vec<String>>,
        scrolls: Mutex<Vec<(i32, i32)>>,
        touches: Mutex<Vec<Vec<TouchContact>>>,
    }

    impl RecordingSink {
        fn new(screen: (i32, i32, i32, i32)) -> Arc<Self> {
            Arc::new(Self {
                screen,
                batches: Mutex::new(Vec::new()),
                keys: Mutex::new(Vec::new()),
                texts: Mutex::new(Vec::new()),
                scrolls: Mutex::new(Vec::new()),
                touches: Mutex::new(Vec::new()),
            })
        }
        fn take(&self) -> Vec<Vec<MouseEvent>> {
            std::mem::take(&mut *self.batches.lock().unwrap())
        }
        fn take_keys(&self) -> Vec<KeyInput> {
            std::mem::take(&mut *self.keys.lock().unwrap())
        }
        fn take_texts(&self) -> Vec<String> {
            std::mem::take(&mut *self.texts.lock().unwrap())
        }
        fn take_scrolls(&self) -> Vec<(i32, i32)> {
            std::mem::take(&mut *self.scrolls.lock().unwrap())
        }
        fn take_touches(&self) -> Vec<Vec<TouchContact>> {
            std::mem::take(&mut *self.touches.lock().unwrap())
        }
    }

    impl MouseSink for RecordingSink {
        fn send(&self, events: &[MouseEvent]) -> Result<(), String> {
            self.batches.lock().unwrap().push(events.to_vec());
            Ok(())
        }
        fn virtual_screen(&self) -> (i32, i32, i32, i32) {
            self.screen
        }
        fn send_key(&self, key: &KeyInput) -> Result<(), String> {
            self.keys.lock().unwrap().push(key.clone());
            Ok(())
        }
        fn send_text(&self, text: &str) -> Result<(), String> {
            self.texts.lock().unwrap().push(text.to_owned());
            Ok(())
        }
        fn send_scroll(&self, dx: i32, dy: i32) -> Result<(), String> {
            self.scrolls.lock().unwrap().push((dx, dy));
            Ok(())
        }
        fn supports_touch(&self) -> bool {
            true
        }
        fn send_touch(&self, contacts: &[TouchContact]) -> Result<(), String> {
            self.touches.lock().unwrap().push(contacts.to_vec());
            Ok(())
        }
    }

    fn monitor() -> MonitorInfo {
        MonitorInfo {
            index: 1,
            device: "TEST".into(),
            x: 1920,
            y: 176,
            width: 1440,
            height: 900,
            primary: false,
        }
    }

    fn hub(sink: &Arc<RecordingSink>) -> InputHub {
        InputHub::with_sink(true, sink.clone())
    }

    #[test]
    fn absolute_coordinates_cover_the_virtual_desktop() {
        let v = (0, 0, 3360, 1190);
        assert_eq!(to_virtual_absolute(0, 0, v), (0, 0));
        assert_eq!(to_virtual_absolute(3359, 1189, v), (65535, 65535));
        let (x, y) = to_virtual_absolute(1920 + 720, 176 + 450, v);
        assert_eq!((x, y), (51507, 34504));
        // Negative virtual-screen origins (monitor left of primary) clamp correctly.
        let v = (-1920, 0, 3840, 1080);
        assert_eq!(to_virtual_absolute(-1920, 0, v), (0, 0));
        assert_eq!(to_virtual_absolute(-1, 539, v), (32759, 32737));
    }

    #[test]
    fn down_move_up_produces_absolute_mouse_sequence() {
        let sink = RecordingSink::new((0, 0, 3360, 1190));
        let hub = hub(&sink);
        let m = monitor();
        hub.handle_pointer(
            7,
            PointerAction::Down,
            0.5,
            0.5,
            MouseButton::Left,
            PointerKind::Pen,
            0.7,
            &m,
        );
        hub.handle_pointer(
            7,
            PointerAction::Move,
            0.75,
            0.5,
            MouseButton::Left,
            PointerKind::Pen,
            0.7,
            &m,
        );
        hub.handle_pointer(
            7,
            PointerAction::Up,
            0.75,
            0.5,
            MouseButton::Left,
            PointerKind::Pen,
            0.0,
            &m,
        );
        let batches = sink.take();
        assert_eq!(batches.len(), 3);
        // Down batch = move + left down at the mapped monitor location.
        let expected = to_virtual_absolute(1920 + 720, 176 + 450, (0, 0, 3360, 1190));
        assert_eq!(batches[0].len(), 2);
        assert_eq!(
            batches[0][0],
            MouseEvent {
                flags: FLAG_MOVE | FLAG_ABSOLUTE | FLAG_VIRTUALDESK,
                dx: expected.0,
                dy: expected.1
            }
        );
        assert_eq!(batches[0][1].flags & FLAG_LEFTDOWN, FLAG_LEFTDOWN);
        assert_eq!((batches[0][1].dx, batches[0][1].dy), expected);
        // Move batch = single move.
        assert_eq!(batches[1].len(), 1);
        let (mpx, mpy) = m.pixel_at(0.75, 0.5);
        assert_eq!((mpx, mpy), (2999, 626));
        let moved = to_virtual_absolute(mpx, mpy, (0, 0, 3360, 1190));
        assert_eq!((batches[1][0].dx, batches[1][0].dy), moved);
        // Up batch = move + left up; no left button remains.
        assert_eq!(batches[2].len(), 2);
        assert_eq!(batches[2][1].flags & FLAG_LEFTUP, FLAG_LEFTUP);
        assert_eq!(hub.active_button(), None);
        let all: Vec<MouseEvent> = batches.iter().flatten().copied().collect();
        assert_eq!(
            all.iter().filter(|e| e.flags & FLAG_LEFTDOWN != 0).count(),
            1
        );
        assert_eq!(all.iter().filter(|e| e.flags & FLAG_LEFTUP != 0).count(), 1);
        // Pen tracker reflects the last sample (released but still recently active).
        let pen = hub.pen_snapshot();
        assert!(pen.has_position && pen.active && !pen.down);
        assert_eq!(pen.pointer, PointerKind::Pen);
        assert!((pen.x - 0.75).abs() < 1e-6);
    }

    #[test]
    fn disabling_or_disconnecting_releases_a_held_button() {
        let sink = RecordingSink::new((0, 0, 3360, 1190));
        let hub = hub(&sink);
        let m = monitor();
        hub.handle_pointer(
            1,
            PointerAction::Down,
            0.2,
            0.2,
            MouseButton::Left,
            PointerKind::Pen,
            0.5,
            &m,
        );
        sink.take();
        hub.set_enabled(false);
        let batches = sink.take();
        assert_eq!(batches.len(), 1);
        assert!(batches[0].iter().any(|e| e.flags & FLAG_LEFTUP != 0));
        assert_eq!(hub.active_button(), None);
        // Input while disabled does not send mouse events.
        hub.handle_pointer(
            1,
            PointerAction::Down,
            0.3,
            0.3,
            MouseButton::Left,
            PointerKind::Pen,
            0.5,
            &m,
        );
        assert!(sink.take().is_empty());

        hub.set_enabled(true);
        hub.handle_pointer(
            2,
            PointerAction::Down,
            0.4,
            0.4,
            MouseButton::Right,
            PointerKind::Pen,
            0.5,
            &m,
        );
        sink.take();
        // Another client disconnecting must not release this client's press.
        hub.client_disconnected(1);
        assert!(sink.take().is_empty());
        assert_eq!(hub.active_button(), Some((2, MouseButton::Right)));
        hub.client_disconnected(2);
        let batches = sink.take();
        assert_eq!(batches.len(), 1);
        assert!(batches[0].iter().any(|e| e.flags & FLAG_RIGHTUP != 0));
        assert_eq!(hub.active_button(), None);
    }

    #[test]
    fn right_and_middle_buttons_and_hover_behaviour() {
        let sink = RecordingSink::new((0, 0, 3360, 1190));
        let hub = hub(&sink);
        let m = monitor();
        // Hover moves without pressing.
        hub.handle_pointer(
            1,
            PointerAction::Hover,
            0.1,
            0.1,
            MouseButton::Left,
            PointerKind::Pen,
            0.0,
            &m,
        );
        let b = sink.take();
        assert_eq!(b.len(), 1);
        assert_eq!(
            b[0][0].flags & (FLAG_LEFTDOWN | FLAG_RIGHTDOWN | FLAG_MIDDLEDOWN),
            0
        );
        // Right press.
        hub.handle_pointer(
            1,
            PointerAction::Down,
            0.2,
            0.2,
            MouseButton::Right,
            PointerKind::Pen,
            0.5,
            &m,
        );
        hub.handle_pointer(
            1,
            PointerAction::Up,
            0.2,
            0.2,
            MouseButton::Left,
            PointerKind::Pen,
            0.0,
            &m,
        );
        let b = sink.take();
        assert_eq!(b.len(), 2);
        assert!(b[0].iter().any(|e| e.flags & FLAG_RIGHTDOWN != 0));
        // Up releases the button that was pressed, regardless of the reported button name.
        assert!(b[1].iter().any(|e| e.flags & FLAG_RIGHTUP != 0));
        assert!(b[1].iter().all(|e| e.flags & FLAG_LEFTUP == 0));
        // Middle press while another pointer hover arrives: hover must not move the cursor mid-press.
        hub.handle_pointer(
            1,
            PointerAction::Down,
            0.5,
            0.5,
            MouseButton::Middle,
            PointerKind::Pen,
            0.5,
            &m,
        );
        sink.take();
        hub.handle_pointer(
            2,
            PointerAction::Hover,
            0.9,
            0.9,
            MouseButton::Left,
            PointerKind::Mouse,
            0.0,
            &m,
        );
        assert!(sink.take().is_empty());
        // A different client's move cannot drag; its down releases the previous press first.
        hub.handle_pointer(
            2,
            PointerAction::Move,
            0.8,
            0.8,
            MouseButton::Left,
            PointerKind::Pen,
            0.5,
            &m,
        );
        assert!(sink.take().is_empty());
        hub.handle_pointer(
            2,
            PointerAction::Down,
            0.8,
            0.8,
            MouseButton::Left,
            PointerKind::Pen,
            0.5,
            &m,
        );
        let b = sink.take();
        assert_eq!(b.len(), 2);
        assert!(b[0].iter().any(|e| e.flags & FLAG_MIDDLEUP != 0));
        assert!(b[1].iter().any(|e| e.flags & FLAG_LEFTDOWN != 0));
    }

    #[test]
    fn cursor_tracker_maps_monitor_pixels_and_predicts_motion() {
        let tracker = CursorTracker::new();
        let m = monitor(); // x=1920, y=176, 1440x900
        let layout = DisplayLayout::single(&m);
        let t0 = Instant::now();
        assert!(!tracker.update(&layout, None, t0));
        assert!(!tracker.snapshot(t0).active);

        // Entering the monitor is a move; centre maps to ~0.5, 0.5.
        assert!(tracker.update(&layout, Some((1920 + 719, 176 + 449)), t0));
        let s = tracker.snapshot(t0);
        assert!(s.active);
        assert!((s.x - 0.5).abs() < 0.001 && (s.y - 0.5).abs() < 0.001);
        assert_eq!(s.age_ms, 0);
        assert_eq!((s.vx, s.vy), (0.0, 0.0));

        // Re-sampling the same pixel is not movement and clears lookahead.
        assert!(!tracker.update(
            &layout,
            Some((1920 + 719, 176 + 449)),
            t0 + std::time::Duration::from_millis(8)
        ));
        let s = tracker.snapshot(t0 + std::time::Duration::from_millis(8));
        assert!(s.active);
        assert_eq!(s.age_ms, 8);
        assert_eq!(s.vx, 0.0);

        // Moving right produces positive normalized velocity and fresh age.
        let t1 = t0 + std::time::Duration::from_millis(16);
        assert!(tracker.update(&layout, Some((1920 + 759, 176 + 449)), t1));
        let s = tracker.snapshot(t1);
        assert!(s.active && s.vx > 0.0 && s.vy.abs() < 1e-6);
        assert_eq!(s.age_ms, 0);

        // Hiding/leaving the captured monitor drops focus entirely.
        assert!(!tracker.update(&layout, None, t1 + std::time::Duration::from_millis(8)));
        assert!(
            !tracker
                .snapshot(t1 + std::time::Duration::from_millis(8))
                .active
        );
        assert!(!tracker.update(
            &layout,
            Some((1920 + 1440, 176 + 10)),
            t1 + std::time::Duration::from_millis(16)
        ));
        assert!(!tracker.snapshot(t1).active);
    }

    fn two_monitors_side_by_side() -> (MonitorInfo, MonitorInfo, DisplayLayout) {
        let left = MonitorInfo {
            index: 0,
            device: "LEFT".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            primary: true,
        };
        let right = MonitorInfo {
            index: 1,
            device: "RIGHT".into(),
            x: 1920,
            y: 176,
            width: 1440,
            height: 900,
            primary: false,
        };
        let layout = DisplayLayout::side_by_side(&[left.clone(), right.clone()]);
        (left, right, layout)
    }

    #[test]
    fn cursor_tracker_maps_side_by_side_panels_into_the_composite() {
        let (_left, _right, layout) = two_monitors_side_by_side();
        let tracker = CursorTracker::new();
        let t0 = Instant::now();
        // Centre of the right-hand panel (physical x=1920+720, y=176+450).
        assert!(tracker.update(&layout, Some((1920 + 720, 176 + 450)), t0));
        let s = tracker.snapshot(t0);
        assert!(s.active);
        assert!((s.x - 0.786).abs() < 0.002, "x={}", s.x);
        assert!((s.y - 0.417).abs() < 0.002, "y={}", s.y);
        // Moving on the left panel updates the normalized composite position.
        assert!(tracker.update(
            &layout,
            Some((960 + 120, 540)),
            t0 + std::time::Duration::from_millis(16)
        ));
        let s = tracker.snapshot(t0 + std::time::Duration::from_millis(16));
        assert!(s.x > 0.0 && s.x < 1920.0 / 3360.0);
        assert!((s.y - 0.5).abs() < 0.002);
    }

    #[test]
    fn native_touch_frames_include_all_contacts_and_release_cleanly() {
        let (left, right, layout) = two_monitors_side_by_side();
        let sink = RecordingSink::new((0, 0, 3360, 1080));
        let hub = hub(&sink);
        let p1 = TouchPoint {
            id: 10,
            x: 0.1,
            y: 0.5,
            pressure: 0.5,
        };
        let p2 = TouchPoint {
            id: 11,
            x: 0.8,
            y: 0.5,
            pressure: 0.7,
        };

        hub.handle_touch(1, TouchAction::Down, &[p1], &layout);
        let frames = sink.take_touches();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].len(), 1);
        assert_eq!(frames[0][0].id, 0);
        assert_eq!(frames[0][0].phase, TouchPhase::Down);
        let expect1 = layout.point_pixel(p1.x, p1.y).unwrap();
        assert_eq!((frames[0][0].x, frames[0][0].y), expect1);
        assert!(expect1.0 >= left.x && expect1.0 < left.x + left.width as i32);

        // A second finger down sends both contacts: the first as UPDATE, the
        // second as DOWN (Windows requires every active contact per frame).
        hub.handle_touch(1, TouchAction::Down, &[p2], &layout);
        let frames = sink.take_touches();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].len(), 2);
        let first = frames[0].iter().find(|c| c.id == 0).unwrap();
        let second = frames[0].iter().find(|c| c.id == 1).unwrap();
        assert_eq!(first.phase, TouchPhase::Move);
        assert_eq!(second.phase, TouchPhase::Down);
        let expect2 = layout.point_pixel(p2.x, p2.y).unwrap();
        assert_eq!((second.x, second.y), expect2);
        assert!(expect2.0 >= right.x && expect2.0 < right.x + right.width as i32);

        // Moving both contacts produces one synchronized update frame.
        let p1m = TouchPoint { x: 0.12, ..p1 };
        let p2m = TouchPoint { x: 0.82, ..p2 };
        hub.handle_touch(1, TouchAction::Move, &[p1m, p2m], &layout);
        let frames = sink.take_touches();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].len(), 2);
        assert!(frames[0].iter().all(|c| c.phase == TouchPhase::Move));
        assert_eq!(
            (
                frames[0].iter().find(|c| c.id == 1).unwrap().x,
                frames[0].iter().find(|c| c.id == 1).unwrap().y
            ),
            layout.point_pixel(p2m.x, p2m.y).unwrap()
        );

        // Lifting one finger updates the remaining contact and lifts that slot.
        hub.handle_touch(1, TouchAction::Up, &[p1m], &layout);
        let frames = sink.take_touches();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].len(), 2);
        assert_eq!(
            frames[0].iter().find(|c| c.id == 0).unwrap().phase,
            TouchPhase::Up
        );
        assert_eq!(
            frames[0].iter().find(|c| c.id == 1).unwrap().phase,
            TouchPhase::Move
        );
        hub.handle_touch(1, TouchAction::Up, &[p2m], &layout);
        let frames = sink.take_touches();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].len(), 1);
        assert_eq!(frames[0][0].phase, TouchPhase::Up);

        // Cancel without points lifts every contact of that client.
        hub.handle_touch(1, TouchAction::Down, &[p1, p2], &layout);
        sink.take_touches();
        hub.handle_touch(1, TouchAction::Cancel, &[], &layout);
        let frames = sink.take_touches();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].len(), 2);
        assert!(frames[0].iter().all(|c| c.phase == TouchPhase::Cancel));
        hub.handle_touch(1, TouchAction::Move, &[p1m], &layout);
        assert!(sink.take_touches().is_empty());

        // Pausing lifts an active contact and ignores further touch input.
        hub.handle_touch(1, TouchAction::Down, &[p1], &layout);
        sink.take_touches();
        hub.set_enabled(false);
        let frames = sink.take_touches();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].len(), 1);
        assert_eq!(frames[0][0].phase, TouchPhase::Up);
        hub.handle_touch(1, TouchAction::Down, &[p1], &layout);
        assert!(sink.take_touches().is_empty());

        // Disconnecting one client lifts only its contacts; release_all lifts the rest.
        hub.set_enabled(true);
        let q1 = TouchPoint { id: 1, ..p1 };
        let q2 = TouchPoint { id: 2, ..p2 };
        hub.handle_touch(1, TouchAction::Down, &[q1], &layout);
        hub.handle_touch(2, TouchAction::Down, &[q2], &layout);
        sink.take_touches();
        hub.client_disconnected(1);
        let frames = sink.take_touches();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].len(), 2);
        assert_eq!(
            frames[0].iter().find(|c| c.id == 0).unwrap().phase,
            TouchPhase::Up
        );
        assert_eq!(
            frames[0].iter().find(|c| c.id == 1).unwrap().phase,
            TouchPhase::Move
        );
        hub.release_all();
        let frames = sink.take_touches();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0][0].id, 1);
        assert_eq!(frames[0][0].phase, TouchPhase::Up);
        assert_eq!(hub.pen_snapshot().pointer, PointerKind::Touch);
    }

    #[test]
    fn pointer_messages_map_to_the_panel_under_side_by_side_coordinates() {
        let (left, right, layout) = two_monitors_side_by_side();
        let sink = RecordingSink::new((0, 0, 3360, 1080));
        let hub = hub(&sink);
        // Right half of the composite -> right monitor pixel/absolute coords.
        hub.handle_pointer_with_layout(
            1,
            PointerAction::Down,
            0.8,
            0.5,
            MouseButton::Left,
            PointerKind::Pen,
            0.5,
            &layout,
        );
        let batches = sink.take();
        assert_eq!(batches.len(), 1);
        let (px, py) = layout.point_pixel(0.8, 0.5).unwrap();
        assert!(px >= right.x && px < right.x + right.width as i32);
        let expected = to_virtual_absolute(px, py, (0, 0, 3360, 1080));
        assert_eq!((batches[0][1].dx, batches[0][1].dy), expected);
        // Left half hits the left monitor.
        let (px, py) = layout.point_pixel(0.1, 0.5).unwrap();
        assert!(px >= left.x && px < left.x + left.width as i32);
        assert!(py >= left.y && py < left.y + left.height as i32);
        // Pen focus stays in composite normalized coordinates for the scheduler.
        let pen = hub.pen_snapshot();
        assert!((pen.x - 0.8).abs() < 1e-6);
        assert!((pen.y - 0.5).abs() < 1e-6);
    }

    #[test]
    fn remote_key_text_and_scroll_dispatch_to_the_sink_with_bounds() {
        let sink = RecordingSink::new((0, 0, 1920, 1080));
        let hub = hub(&sink);
        let key = KeyInput::from_message(
            "c",
            Some("KeyC"),
            &["ctrl".into(), "SHIFT".into(), "bogus".into()],
        )
        .expect("valid key");
        assert!(key.ctrl && key.shift && !key.alt && !key.meta);
        assert!(KeyInput::from_message("", None, &[]).is_none());
        assert!(KeyInput::from_message("x", Some(&"K".repeat(40)), &[]).is_none());

        hub.handle_key(&key);
        hub.handle_text(&"x".repeat(MAX_TEXT_CHARS + 5));
        hub.handle_text("");
        hub.handle_scroll(0, -2);
        hub.handle_scroll(99, -99);
        hub.handle_scroll(0, 0);

        assert_eq!(sink.take_keys(), vec![key.clone()]);
        let texts = sink.take_texts();
        assert_eq!(texts.len(), 1);
        assert_eq!(texts[0].chars().count(), MAX_TEXT_CHARS);
        assert_eq!(sink.take_scrolls(), vec![(0, -2), (20, -20)]);

        // Paused input drops remote keyboard and scroll messages too.
        hub.set_enabled(false);
        hub.handle_key(&key);
        hub.handle_text("ignored");
        hub.handle_scroll(1, 1);
        assert!(sink.take_keys().is_empty());
        assert!(sink.take_texts().is_empty());
        assert!(sink.take_scrolls().is_empty());
    }

    #[test]
    fn pen_velocity_is_smoothed_and_predicted() {
        let tracker = PenTracker::new();
        let t0 = Instant::now();
        tracker.update(
            PointerAction::Down,
            0.10,
            0.50,
            0.6,
            PointerKind::Pen,
            MouseButton::Left,
            t0,
        );
        tracker.update(
            PointerAction::Move,
            0.20,
            0.50,
            0.6,
            PointerKind::Pen,
            MouseButton::Left,
            t0 + std::time::Duration::from_millis(20),
        );
        let s = tracker.snapshot(t0 + std::time::Duration::from_millis(20));
        assert!(s.down && s.active);
        assert!(
            s.vx > 1.0,
            "vx should be positive normalized/sec, got {}",
            s.vx
        );
        assert!((s.vy).abs() < 1e-6);
        let later = tracker.snapshot(t0 + std::time::Duration::from_millis(PEN_ACTIVE_MS + 50));
        assert!(!later.active);
    }
}
