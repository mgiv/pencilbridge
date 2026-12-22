//! Shared state between the Rune desktop UI, capture thread, stream encoder
//! thread and the LAN web server.

use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tokio::sync::{broadcast, watch};

use crate::capture::FrameHub;
use crate::input::{InputHub, PenSnapshot};
use crate::monitors::{DisplayLayout, DisplayMode, MonitorInfo};
use crate::stream::{EncodedPacket, MIN_PREVIEW_WIDTH, PREVIEW_WIDTH, PreviewFrame};
use crate::trust::TrustedStore;

pub const APP_NAME: &str = "PencilBridge";
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const DEFAULT_PORT: u16 = 8770;
/// Small ring: a slow client lags quickly and gets a fresh full keyframe, and
/// old packets are released instead of being retained in memory.
pub const STREAM_CHANNEL_CAPACITY: usize = 32;
/// Hard ceiling for the stream, regardless of monitor or preset.
pub const MAX_STREAM_WIDTH: u32 = 1920;
pub const MAX_STREAM_HEIGHT: u32 = 1080;
pub const DEMO_TOKEN: &str = "KPMWQX";
/// Documentation address (RFC 5737 TEST-NET-1) used by the offline preview
/// fixture so headless snapshots never embed the build machine's LAN IP.
pub const DEMO_LAN_IP: &str = "192.0.2.10";
/// No client connected for this long parks capture, encoding and preview work.
pub const IDLE_SLEEP_AFTER_MS: u64 = 10_000;
/// WebSocket heartbeat ping interval sent to connected clients.
pub const WS_PING_INTERVAL_MS: u64 = 10_000;
/// Sentinel in `zero_clients_since_ms` meaning at least one client is connected.
pub const CLIENTS_ACTIVE: u64 = u64::MAX;

/// Ask the OS to trim this process's working set. Called after idle sleep or
/// hidden-parking releases the big buffers so freed pages go back to the OS
/// immediately instead of sitting in the standby list as apparent RAM use.
/// Windows uses `EmptyWorkingSet`; other platforms rely on their normal page
/// reclaim (a no-op here).
#[cfg(target_os = "windows")]
pub fn trim_working_set() {
    use windows_sys::Win32::System::ProcessStatus::EmptyWorkingSet;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    unsafe {
        let _ = EmptyWorkingSet(GetCurrentProcess());
    }
}

#[cfg(not(target_os = "windows"))]
pub fn trim_working_set() {}

/// Stream presets. Lower-impact presets downscale more and spend fewer bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Quality {
    Saver = 0,
    Balanced = 1,
    Crisp = 2,
}

impl Quality {
    pub const ALL: [Quality; 3] = [Quality::Saver, Quality::Balanced, Quality::Crisp];

    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Saver,
            2 => Self::Crisp,
            _ => Self::Balanced,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Saver => "Saver",
            Self::Balanced => "Balanced",
            Self::Crisp => "Crisp",
        }
    }

    pub fn blurb(self) -> &'static str {
        match self {
            Self::Saver => "1024×576 · light",
            Self::Balanced => "1440×810 · sharp",
            Self::Crisp => "1080p · native",
        }
    }

    /// Preset width cap; every preset is also clamped to 1920×1080.
    pub fn max_width(self) -> u32 {
        match self {
            Self::Saver => 1024,
            Self::Balanced => 1440,
            Self::Crisp => MAX_STREAM_WIDTH,
        }
    }

    /// Preset height cap; every preset is also clamped to 1920×1080.
    pub fn max_height(self) -> u32 {
        match self {
            Self::Saver => 576,
            Self::Balanced => 810,
            Self::Crisp => MAX_STREAM_HEIGHT,
        }
    }

    pub fn full_quality(self) -> u8 {
        match self {
            Self::Saver => 82,
            Self::Balanced => 88,
            Self::Crisp => 92,
        }
    }

    pub fn near_quality(self) -> u8 {
        match self {
            Self::Saver => 92,
            Self::Balanced => 93,
            Self::Crisp => 96,
        }
    }

    pub fn far_quality(self) -> u8 {
        match self {
            Self::Saver => 84,
            Self::Balanced => 88,
            Self::Crisp => 92,
        }
    }

    /// Full frames use 4:4:4 chroma on sharp presets; Saver keeps 4:2:0.
    pub fn full_chroma(self) -> bool {
        !matches!(self, Self::Saver)
    }

    /// Cadence while the screen is changing and no pen is active (with a client).
    pub fn idle_interval_ms(self) -> u64 {
        match self {
            Self::Saver => 50,
            Self::Balanced => 33,
            Self::Crisp => 33,
        }
    }

    /// Minimum cadence while the Apple Pencil / pointer is active. Input
    /// wakes capture immediately, so this only caps how often a rapid sample
    /// burst can force an encode (~250 fps cap; a 120 Hz Pencil naturally
    /// drives ~120 captures/s). Complete frames stay capped separately by
    /// FULL_FRAME_MIN_INTERVAL_MS.
    pub fn active_interval_ms(self) -> u64 {
        4
    }

    pub fn bg_budget_per_sec(self) -> u64 {
        match self {
            Self::Saver => 2_000_000,
            Self::Balanced => 6_000_000,
            Self::Crisp => 12_000_000,
        }
    }

    pub fn full_ratio(self) -> f32 {
        match self {
            Self::Saver => 0.30,
            Self::Balanced => 0.32,
            Self::Crisp => 0.38,
        }
    }
}

/// Fit a monitor rectangle inside the quality preset box and the hard
/// 1920×1080 ceiling without upscaling, preserving aspect ratio and even sides.
pub fn fit_dimensions(width: u32, height: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let w = width.max(2) as f64;
    let h = height.max(2) as f64;
    let box_w = max_w.min(MAX_STREAM_WIDTH).max(2) as f64;
    let box_h = max_h.min(MAX_STREAM_HEIGHT).max(2) as f64;
    let scale = (box_w / w).min(box_h / h).min(1.0);
    let mut sw = ((w * scale).round() as u32).max(2);
    let mut sh = ((h * scale).round() as u32).max(2);
    sw = (sw & !1).clamp(2, box_w as u32 & !1);
    sh = (sh & !1).clamp(2, box_h as u32 & !1);
    (sw, sh)
}

/// Pick a LAN IPv4 address by asking the routing table which local address
/// would reach the default route. No packets are transmitted for UDP connect.
pub fn detect_lan_ip() -> String {
    if let Ok(extra) = std::env::var("PENCILBRIDGE_PUBLIC_HOST") {
        let extra = extra.trim().to_owned();
        if !extra.is_empty() {
            return extra;
        }
    }
    for target in ["192.0.2.1:9", "8.8.8.8:80", "10.255.255.255:9"] {
        if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
            if sock.connect(target).is_ok() {
                if let Ok(addr) = sock.local_addr() {
                    let ip = addr.ip();
                    if !ip.is_loopback() && !ip.is_unspecified() {
                        return ip.to_string();
                    }
                }
            }
        }
    }
    "127.0.0.1".to_owned()
}

pub fn normalize_token(input: &str) -> String {
    input
        .chars()
        .filter(|c| c.is_ascii_alphabetic())
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

/// Six-letter pairing code from an unambiguous alphabet (no digits).
pub fn generate_token() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ";
    let mut bytes = [0u8; 6];
    if getrandom::fill(&mut bytes).is_err() {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9_7F4A_7C15)
            ^ (std::process::id() as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        let mut x = seed;
        for b in &mut bytes {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = (x & 0xFF) as u8;
        }
    }
    bytes
        .iter()
        .map(|&b| ALPHABET[(b as usize) % ALPHABET.len()] as char)
        .collect()
}

/// Can a browser-supplied pairing code open the stream?
pub fn token_matches(expected: &str, supplied: &str) -> bool {
    let a = normalize_token(expected);
    let b = normalize_token(supplied);
    if a.is_empty() || a.len() != b.len() {
        return false;
    }
    // Constant-time comparison for equal-length codes.
    let mut diff = 0u8;
    for (x, y) in a.bytes().zip(b.bytes()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Snapshot of live metrics for the Rune UI.
#[derive(Clone, Debug, PartialEq)]
pub struct StatsSnapshot {
    pub live: bool,
    pub monitor_idx: usize,
    pub monitor_count: usize,
    /// True when all displays are streamed side by side instead of one display.
    pub side_by_side: bool,
    pub quality: Quality,
    pub stream_width: u32,
    pub stream_height: u32,
    pub capture_fps: f32,
    pub stream_fps: f32,
    pub bandwidth_mbps: f32,
    pub encode_ms: f32,
    pub last_tick_tiles: u32,
    pub last_tick_hot: u32,
    pub last_tick_full: bool,
    pub last_packet_ms: u64,
    pub clients: u32,
    /// Connected clients using the optional app-layer encrypted transport.
    pub encrypted_clients: u32,
    pub trusted_count: usize,
    pub capture_status: String,
    pub capture_error: Option<String>,
    pub stream_error: Option<String>,
    pub input_enabled: bool,
    pub pen: PenSnapshot,
    pub preview_seq: u64,
    pub now_ms: u64,
    /// True while the capture/encode/preview pipeline is parked after an idle period.
    pub sleeping: bool,
}

pub struct AppShared {
    pub live: bool,
    pub token: String,
    pub port: u16,
    pub lan_ip: String,
    pub base_url: String,
    pub invite_url: String,
    pub monitors: Vec<MonitorInfo>,
    pub started: Instant,

    pub quality: AtomicU8,
    pub monitor_idx: AtomicUsize,
    /// Stream all displays in one horizontal canvas (side-by-side mode).
    pub side_by_side: AtomicBool,
    /// Version counter bumped when the selected display mode/monitor changes;
    /// WebSocket connections forward a fresh display state to every client.
    display_epoch: watch::Sender<u64>,

    pub frames: FrameHub,
    pub stream_tx: broadcast::Sender<Arc<EncodedPacket>>,
    pub preview: Mutex<Option<Arc<PreviewFrame>>>,
    pub input: InputHub,

    pub capture_fps_x10: AtomicU32,
    pub stream_fps_x10: AtomicU32,
    pub bandwidth_kbps: AtomicU64,
    pub encode_ms_x100: AtomicU64,
    pub last_tick_tiles: AtomicU32,
    pub last_tick_hot: AtomicU32,
    pub last_tick_full: AtomicBool,
    pub last_packet_ms: AtomicU64,
    pub clients: AtomicU32,
    /// Connected clients on the app-layer encrypted transport (ws?e=1).
    pub encrypted_clients: AtomicU32,
    /// Connected WebSocket clients that advertised band-frame support (ws v=2).
    pub band_clients: AtomicU32,
    pub next_client_id: AtomicU64,
    /// Devices allowed to reconnect without the pairing code.
    pub trust: TrustedStore,
    /// Random 256-bit pre-shared secret embedded in the QR invite fragment
    /// for encrypted QR handshakes (rotated on every live start).
    pub qr_psk: [u8; 32],
    /// Per-start public salt for Argon2id derivation of manually typed codes.
    pub pin_salt: [u8; 16],
    pin_psk: OnceLock<Result<[u8; 32], String>>,
    pin_throttle: Mutex<PinThrottle>,
    /// Local CA certificate served at /ca.cer and /ca.crt when built-in HTTPS is enabled.
    pub ca_cert_der: OnceLock<Vec<u8>>,
    pub ca_cert_pem: OnceLock<String>,
    pub capture_status: Mutex<String>,
    pub capture_error: Mutex<Option<String>>,
    pub stream_error: Mutex<Option<String>>,

    /// No client connected for `idle_sleep_after_ms` parks the heavy pipeline.
    pub sleeping: AtomicBool,
    /// Elapsed-ms timestamp when the client count last reached zero; 0 means
    /// "zero since start" and `CLIENTS_ACTIVE` means a client is connected.
    pub zero_clients_since_ms: AtomicU64,
    pub idle_sleep_after_ms: AtomicU64,
    /// How often connected WebSockets receive a protocol-level heartbeat ping.
    pub ws_ping_interval_ms: AtomicU64,
    /// Optional override for how long a silent WebSocket is kept (0 = derived
    /// from the ping interval: 3 pings, at least 30 s).
    pub ws_stale_after_ms: AtomicU64,
    /// False while the desktop window is hidden, minimized or in the tray.
    /// The encoder skips mirror previews and capture slows down.
    pub ui_visible: AtomicBool,
    /// Device-pixel width the Rune window currently shows the mirror at; 0
    /// until the UI reports its presented rect. Drives preview generation so
    /// the mirror is rendered 1:1 instead of upscaled from a thumbnail.
    pub preview_target_width: AtomicU32,

    pub shutdown: AtomicBool,
    pub server_shutdown: watch::Sender<bool>,
    pub runtime: Mutex<Option<tokio::runtime::Runtime>>,
    pub threads: Mutex<Vec<JoinHandle<()>>>,

    /// Serializes client count changes, "last client left, go to sleep" and
    /// frame-buffer parking, so a connecting client can never be lost or have
    /// its first wake-up frame cleared while the pipeline parks.
    power_lock: Mutex<()>,
    power_cv: Condvar,
    /// Wakes the capture thread immediately when new pointer input arrives or
    /// a keyframe/state change makes an earlier capture due.
    capture_wake_epoch: AtomicU64,
    capture_wake_lock: Mutex<()>,
    capture_wake_cv: Condvar,
    /// Wakes the Rune event loop when the snapshot changes while sleeping.
    ui_waker: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

fn now_ms_from(started: Instant) -> u64 {
    started.elapsed().as_millis() as u64
}

const PIN_FREE_ATTEMPTS: u32 = 3;
const PIN_BASE_BLOCK_MS: u64 = 2_000;
const PIN_MAX_BLOCK_MS: u64 = 60_000;

/// Consecutive failed pairing-code handshakes trigger an escalating global
/// pause on PIN-mode attempts (QR and trusted devices are unaffected). Only
/// one PIN handshake may be proven at a time so concurrent guesses cannot
/// race past the failure counter.
#[derive(Default)]
struct PinThrottle {
    failures: u32,
    blocked_until_ms: u64,
    in_flight: bool,
}

/// Holds the single PIN-handshake slot. Dropping it without `finish` (for
/// example when the socket vanished before a verdict) releases the slot without
/// changing the failure count.
pub struct PinAttemptGuard<'a> {
    shared: &'a AppShared,
    active: bool,
}

impl PinAttemptGuard<'_> {
    /// Release the slot and record success or failure; returns the pause (ms)
    /// triggered by this failure, or 0.
    pub fn finish(mut self, success: bool) -> u64 {
        self.active = false;
        self.shared.complete_pin_attempt(success)
    }
}

impl Drop for PinAttemptGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let mut throttle = self
                .shared
                .pin_throttle
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            throttle.in_flight = false;
        }
    }
}

impl AppShared {
    fn base(
        live: bool,
        monitors: Vec<MonitorInfo>,
        token: String,
        port: u16,
        lan_ip: String,
        quality: Quality,
        monitor_idx: usize,
        input_enabled: bool,
        https: bool,
    ) -> Self {
        let (stream_tx, _) = broadcast::channel(STREAM_CHANNEL_CAPACITY);
        let (server_shutdown, _) = watch::channel(false);
        let (display_epoch, _) = watch::channel(0u64);
        let scheme = if https { "https" } else { "http" };
        let base_url = format!("{scheme}://{lan_ip}:{port}");
        // Secrets travel in the URL fragment so browsers never send them in
        // the HTTP request; live QR secrets and PIN salts rotate per start.
        let qr_psk = if live {
            crate::crypto::random_secret()
        } else {
            [0x42; 32]
        };
        let pin_salt = if live {
            crate::crypto::random_salt()
        } else {
            [0x24; 16]
        };
        let invite_url = format!("{base_url}/#k={token}&s={}", hex::encode(qr_psk));
        let monitor_idx = if monitors.is_empty() {
            0
        } else {
            monitor_idx.min(monitors.len() - 1)
        };
        Self {
            live,
            token,
            port,
            lan_ip,
            base_url,
            invite_url,
            monitors,
            started: Instant::now(),
            quality: AtomicU8::new(quality as u8),
            monitor_idx: AtomicUsize::new(monitor_idx),
            side_by_side: AtomicBool::new(false),
            display_epoch,
            frames: FrameHub::new(),
            stream_tx,
            preview: Mutex::new(None),
            input: InputHub::new(input_enabled),
            capture_fps_x10: AtomicU32::new(0),
            stream_fps_x10: AtomicU32::new(0),
            bandwidth_kbps: AtomicU64::new(0),
            encode_ms_x100: AtomicU64::new(0),
            last_tick_tiles: AtomicU32::new(0),
            last_tick_hot: AtomicU32::new(0),
            last_tick_full: AtomicBool::new(false),
            last_packet_ms: AtomicU64::new(0),
            clients: AtomicU32::new(0),
            encrypted_clients: AtomicU32::new(0),
            band_clients: AtomicU32::new(0),
            next_client_id: AtomicU64::new(1),
            capture_status: Mutex::new(if live {
                "Starting capture…".into()
            } else {
                "Preview fixture".into()
            }),
            capture_error: Mutex::new(None),
            stream_error: Mutex::new(None),
            sleeping: AtomicBool::new(false),
            zero_clients_since_ms: AtomicU64::new(0),
            idle_sleep_after_ms: AtomicU64::new(IDLE_SLEEP_AFTER_MS),
            ws_ping_interval_ms: AtomicU64::new(WS_PING_INTERVAL_MS),
            ws_stale_after_ms: AtomicU64::new(0),
            ui_visible: AtomicBool::new(true),
            preview_target_width: AtomicU32::new(0),
            shutdown: AtomicBool::new(false),
            server_shutdown,
            runtime: Mutex::new(None),
            threads: Mutex::new(Vec::new()),
            trust: TrustedStore::memory(),
            qr_psk,
            pin_salt,
            pin_psk: OnceLock::new(),
            pin_throttle: Mutex::new(PinThrottle::default()),
            ca_cert_der: OnceLock::new(),
            ca_cert_pem: OnceLock::new(),
            power_lock: Mutex::new(()),
            power_cv: Condvar::new(),
            capture_wake_epoch: AtomicU64::new(0),
            capture_wake_lock: Mutex::new(()),
            capture_wake_cv: Condvar::new(),
            ui_waker: Mutex::new(None),
        }
    }

    /// Offline instance used for headless Rune rendering and UI tests.
    pub fn new_demo(monitors: Vec<MonitorInfo>) -> Arc<Self> {
        let shared = Arc::new(Self::base(
            false,
            monitors,
            DEMO_TOKEN.to_owned(),
            DEFAULT_PORT,
            DEMO_LAN_IP.to_owned(),
            Quality::Balanced,
            0,
            true,
            false,
        ));
        let preview = demo_preview();
        *shared.preview.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(preview));
        shared.clients.store(1, Ordering::Relaxed);
        shared.encrypted_clients.store(1, Ordering::Relaxed);
        shared.bandwidth_kbps.store(6800, Ordering::Relaxed);
        shared.capture_fps_x10.store(285, Ordering::Relaxed);
        shared.stream_fps_x10.store(300, Ordering::Relaxed);
        shared.encode_ms_x100.store(620, Ordering::Relaxed);
        shared.last_tick_tiles.store(3, Ordering::Relaxed);
        shared.last_tick_hot.store(2, Ordering::Relaxed);
        shared.last_tick_full.store(false, Ordering::Relaxed);
        shared.last_packet_ms.store(40, Ordering::Relaxed);
        shared.input.seed_demo_pen();
        *shared
            .capture_status
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = "Display 1 · 1920×1080 · preview".into();
        shared
    }

    /// Live instance; call start_services with a bound listener.
    pub fn new_live(
        monitors: Vec<MonitorInfo>,
        token: String,
        port: u16,
        lan_ip: String,
        quality: Quality,
        monitor_idx: usize,
        input_enabled: bool,
    ) -> Arc<Self> {
        Arc::new(Self::base(
            true,
            monitors,
            token,
            port,
            lan_ip,
            quality,
            monitor_idx,
            input_enabled,
            false,
        ))
    }

    /// Live instance whose public URLs use the HTTPS listener on https_port.
    pub fn new_live_https(
        monitors: Vec<MonitorInfo>,
        token: String,
        https_port: u16,
        lan_ip: String,
        quality: Quality,
        monitor_idx: usize,
        input_enabled: bool,
    ) -> Arc<Self> {
        Arc::new(Self::base(
            true,
            monitors,
            token,
            https_port,
            lan_ip,
            quality,
            monitor_idx,
            input_enabled,
            true,
        ))
    }

    /// Cached Argon2id pre-shared key for the configured pairing code.
    pub fn pin_psk(&self) -> Result<[u8; 32], String> {
        self.pin_psk
            .get_or_init(|| crate::crypto::derive_pin_psk(&self.token, &self.pin_salt))
            .clone()
    }

    /// Reserve the single PIN-handshake slot. Returns the remaining pause in
    /// milliseconds when blocked by failures or another in-flight attempt.
    pub fn begin_pin_attempt(&self) -> Result<PinAttemptGuard<'_>, u64> {
        let now = self.now_ms();
        let mut throttle = self.pin_throttle.lock().unwrap_or_else(|e| e.into_inner());
        if now < throttle.blocked_until_ms {
            return Err(throttle.blocked_until_ms - now);
        }
        if throttle.in_flight {
            return Err(1_000);
        }
        throttle.in_flight = true;
        Ok(PinAttemptGuard {
            shared: self,
            active: true,
        })
    }

    fn complete_pin_attempt(&self, success: bool) -> u64 {
        let now = self.now_ms();
        let mut throttle = self.pin_throttle.lock().unwrap_or_else(|e| e.into_inner());
        throttle.in_flight = false;
        if success {
            throttle.failures = 0;
            throttle.blocked_until_ms = 0;
            return 0;
        }
        throttle.failures = throttle.failures.saturating_add(1);
        if throttle.failures < PIN_FREE_ATTEMPTS {
            return 0;
        }
        let exponent = (throttle.failures - PIN_FREE_ATTEMPTS).min(5);
        let wait = (PIN_BASE_BLOCK_MS << exponent).min(PIN_MAX_BLOCK_MS);
        throttle.blocked_until_ms = now.saturating_add(wait);
        wait
    }

    /// Publish the built-in local CA for the /ca.cer and /ca.crt endpoints.
    pub fn set_ca_certificate(&self, der: Vec<u8>, pem: Vec<u8>) {
        let _ = self.ca_cert_der.set(der);
        let _ = self
            .ca_cert_pem
            .set(String::from_utf8_lossy(&pem).into_owned());
    }

    pub fn now_ms(&self) -> u64 {
        now_ms_from(self.started)
    }

    pub fn current_quality(&self) -> Quality {
        Quality::from_u8(self.quality.load(Ordering::Relaxed))
    }

    pub fn current_monitor_idx(&self) -> usize {
        self.monitor_idx
            .load(Ordering::Relaxed)
            .min(self.monitors.len().saturating_sub(1))
    }

    pub fn current_monitor(&self) -> Option<MonitorInfo> {
        self.monitors.get(self.current_monitor_idx()).cloned()
    }

    pub fn display_mode(&self) -> DisplayMode {
        if self.side_by_side.load(Ordering::Relaxed) {
            DisplayMode::SideBySide
        } else {
            DisplayMode::Single
        }
    }

    pub fn is_side_by_side(&self) -> bool {
        self.side_by_side.load(Ordering::Relaxed)
    }

    /// Identity of the active capture view, used by the capture thread and
    /// encoder pipeline to notice monitor/mode switches even when two displays
    /// happen to have identical dimensions.
    pub fn display_signature(&self) -> (DisplayMode, usize) {
        (self.display_mode(), self.current_monitor_idx())
    }

    /// Geometry of the streamed canvas and its display panels for the current
    /// display mode. None when no display is available.
    pub fn current_layout(&self) -> Option<DisplayLayout> {
        if self.monitors.is_empty() {
            return None;
        }
        match self.display_mode() {
            DisplayMode::Single => self
                .monitors
                .get(self.current_monitor_idx())
                .map(DisplayLayout::single),
            DisplayMode::SideBySide => Some(DisplayLayout::side_by_side(&self.monitors)),
        }
    }

    /// Subscribe to display mode/monitor changes (version counter).
    pub fn subscribe_display(&self) -> watch::Receiver<u64> {
        self.display_epoch.subscribe()
    }

    fn after_display_change(&self, status: String) {
        self.input.release_all();
        self.input.reset_cursor();
        self.request_keyframe();
        *self
            .capture_status
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = status;
        self.display_epoch.send_modify(|v| *v = v.wrapping_add(1));
        self.wake_ui();
    }

    /// Select one display (returning from side-by-side mode if active).
    pub fn set_monitor(&self, idx: usize) {
        if idx >= self.monitors.len() {
            return;
        }
        let was_side = self.side_by_side.swap(false, Ordering::Relaxed);
        let changed = idx != self.current_monitor_idx();
        if !was_side && !changed {
            return;
        }
        self.monitor_idx.store(idx, Ordering::Relaxed);
        let label = self
            .monitors
            .get(idx)
            .map(|m| format!("Switching to Display {}…", m.index + 1))
            .unwrap_or_else(|| "Switching display…".into());
        self.after_display_change(label);
    }

    /// Toggle streaming all displays side by side. With one monitor this is
    /// equivalent to the single-display stream.
    pub fn set_side_by_side(&self, enabled: bool) {
        if self.monitors.is_empty() {
            return;
        }
        if self.side_by_side.swap(enabled, Ordering::Relaxed) == enabled {
            return;
        }
        let status = if enabled {
            format!(
                "Switching to side by side ({} displays)…",
                self.monitors.len()
            )
        } else {
            format!("Switching to Display {}…", self.current_monitor_idx() + 1)
        };
        self.after_display_change(status);
    }

    /// Apply a display selection from the browser (or tests). Invalid values
    /// are ignored rather than dropping the stream.
    pub fn apply_display_selection(&self, mode: Option<DisplayMode>, monitor: Option<usize>) {
        if let Some(idx) = monitor {
            if idx >= self.monitors.len() {
                return;
            }
            if mode == Some(DisplayMode::SideBySide) {
                self.set_side_by_side(true);
            } else {
                // A monitor selection always implies single mode and also
                // updates the remembered monitor index.
                self.set_monitor(idx);
                if mode == Some(DisplayMode::Single) {
                    let _ = self.side_by_side.swap(false, Ordering::Relaxed);
                }
            }
            return;
        }
        match mode {
            Some(DisplayMode::Single) => self.set_side_by_side(false),
            Some(DisplayMode::SideBySide) => self.set_side_by_side(true),
            None => {}
        }
    }

    pub fn set_quality(&self, quality: Quality) {
        if quality == self.current_quality() {
            return;
        }
        self.quality.store(quality as u8, Ordering::Relaxed);
        self.request_keyframe();
        self.wake_ui();
    }

    pub fn set_input_enabled(&self, enabled: bool) {
        self.input.set_enabled(enabled);
        self.wake_ui();
    }

    pub fn is_ui_visible(&self) -> bool {
        self.ui_visible.load(Ordering::Acquire)
    }

    /// Track whether the desktop window is visible so mirror previews can be
    /// skipped while hidden. Becoming visible requests a fresh capture frame so
    /// the preview catches up even when the screen is static.
    pub fn set_ui_visible(&self, visible: bool) {
        let mut became_visible = false;
        {
            let _guard = self.power_lock.lock().unwrap_or_else(|e| e.into_inner());
            let was = self.ui_visible.swap(visible, Ordering::AcqRel);
            if visible && !was {
                self.request_keyframe();
                became_visible = true;
            }
        }
        if became_visible {
            self.power_cv.notify_all();
        }
    }

    /// Device-pixel width the desktop mirror wants its preview generated at.
    pub fn preview_target_width(&self) -> u32 {
        let w = self.preview_target_width.load(Ordering::Acquire);
        if w == 0 { PREVIEW_WIDTH } else { w }
    }

    /// Report the mirror's presented physical width in pixels. Odd widths are
    /// rounded down to keep the RGBA preview dimensions even.
    pub fn set_preview_target_width(&self, width: u32) {
        if width == 0 {
            return;
        }
        let w = width.clamp(MIN_PREVIEW_WIDTH, MAX_STREAM_WIDTH) & !1;
        let prev = self.preview_target_width.swap(w, Ordering::AcqRel);
        if prev != w {
            // Force a fresh captured frame so the preview is regenerated at
            // the new size even when the screen itself is static.
            self.request_keyframe();
        }
    }

    /// True when someone needs captured frames: a connected tablet or a
    /// visible desktop window. With neither, capture releases its surfaces and
    /// parks until this becomes true (or the app shuts down).
    pub fn is_capture_demanded(&self) -> bool {
        self.clients.load(Ordering::Acquire) > 0
            || self.ui_visible.load(Ordering::Acquire)
            || self.shutdown.load(Ordering::Acquire)
    }

    /// Block the capture thread while there is no tablet and the window is
    /// hidden; woken by client_connected, set_ui_visible(true) or shutdown.
    pub fn wait_for_capture_demand(&self) {
        let mut guard = self.power_lock.lock().unwrap_or_else(|e| e.into_inner());
        while !(self.clients.load(Ordering::Acquire) > 0
            || self.ui_visible.load(Ordering::Acquire)
            || self.shutdown.load(Ordering::Acquire))
        {
            let (g, _) = self
                .power_cv
                .wait_timeout(guard, Duration::from_millis(1000))
                .unwrap_or_else(|e| e.into_inner());
            guard = g;
        }
    }

    // ---------- idle sleep / wake ----------

    /// Install the callback that wakes the desktop UI event loop (Rune's
    /// `AppHandle::wake`). Without one (tests, headless) this is a no-op.
    pub fn set_ui_waker(&self, waker: impl Fn() + Send + Sync + 'static) {
        *self.ui_waker.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(waker));
    }

    /// Ask the Rune event loop to run `poll` now rather than at its next tick.
    pub fn wake_ui(&self) {
        let waker = self
            .ui_waker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(waker) = waker {
            waker();
        }
    }

    pub fn is_sleeping(&self) -> bool {
        self.live && self.sleeping.load(Ordering::Acquire)
    }

    /// Ask the capture thread to re-evaluate its schedule immediately instead
    /// of waiting out its current sleep slice (pointer input, keyframe wake,
    /// visibility/monitor/quality change).
    pub fn wake_capture(&self) {
        let _guard = self
            .capture_wake_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.capture_wake_epoch.fetch_add(1, Ordering::Release);
        self.capture_wake_cv.notify_all();
    }

    /// Current capture-wake generation, sampled before waiting.
    pub fn capture_wake_epoch(&self) -> u64 {
        self.capture_wake_epoch.load(Ordering::Acquire)
    }

    /// Block until the capture-wake generation changes or timeout elapses.
    /// Returns the generation observed on wake (compare with the sampled one).
    pub fn wait_capture_wake(&self, seen: u64, timeout: Duration) -> u64 {
        let guard = self
            .capture_wake_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let current = self.capture_wake_epoch.load(Ordering::Acquire);
        if current != seen || timeout.is_zero() {
            return current;
        }
        let _woken = self
            .capture_wake_cv
            .wait_timeout(guard, timeout)
            .unwrap_or_else(|e| e.into_inner());
        self.capture_wake_epoch.load(Ordering::Acquire)
    }

    /// Request a fresh keyframe and wake capture so a parked/sleeping capture
    /// loop notices immediately.
    pub fn request_keyframe(&self) {
        self.frames.request_keyframe();
        self.wake_capture();
    }

    /// Record a new WebSocket client. Wakes the capture and encoder threads if
    /// they were parked, so the new client gets a fresh full frame right away.
    pub fn client_connected(&self) {
        {
            let _guard = self.power_lock.lock().unwrap_or_else(|e| e.into_inner());
            let prev = self.clients.load(Ordering::Acquire);
            self.clients
                .store(prev.saturating_add(1), Ordering::Release);
            if prev == 0 {
                self.zero_clients_since_ms
                    .store(CLIENTS_ACTIVE, Ordering::Relaxed);
            }
            self.sleeping.store(false, Ordering::Release);
        }
        // Wake both the idle-sleep waiters and a capture thread that parked
        // itself while the window was hidden with no tablet connected.
        self.power_cv.notify_all();
        self.request_keyframe();
        self.wake_ui();
    }

    /// Record a client leaving. When the last one goes, the idle countdown
    /// starts; after `idle_sleep_after_ms` the pipeline parks itself.
    pub fn client_disconnected(&self) {
        let mut last_left = false;
        {
            let _guard = self.power_lock.lock().unwrap_or_else(|e| e.into_inner());
            let prev = self.clients.load(Ordering::Acquire);
            if prev == 0 {
                return;
            }
            let now = prev - 1;
            self.clients.store(now, Ordering::Release);
            if now == 0 {
                self.zero_clients_since_ms
                    .store(self.now_ms().max(1), Ordering::Relaxed);
                last_left = true;
            }
        }
        if last_left {
            self.wake_ui();
        }
    }

    /// True once the services should be parked: live app, zero clients, no
    /// stream subscribers, and the idle timeout has elapsed. Sets `sleeping`
    /// (and zeroes the live stats) on the transition.
    pub fn maybe_enter_sleep(&self) -> bool {
        if !self.live {
            return false;
        }
        if self.sleeping.load(Ordering::Acquire) {
            return true;
        }
        let should = |this: &Self| {
            if this.clients.load(Ordering::Acquire) > 0 || this.stream_tx.receiver_count() > 0 {
                return false;
            }
            let since = this.zero_clients_since_ms.load(Ordering::Relaxed);
            if since == CLIENTS_ACTIVE {
                return false;
            }
            let timeout = this.idle_sleep_after_ms.load(Ordering::Relaxed);
            this.now_ms().saturating_sub(since) >= timeout
        };
        if !should(self) {
            return false;
        }
        let guard = self.power_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.sleeping.load(Ordering::Acquire) {
            return true;
        }
        if !should(self) {
            return false;
        }
        self.sleeping.store(true, Ordering::Release);
        self.stream_fps_x10.store(0, Ordering::Relaxed);
        self.bandwidth_kbps.store(0, Ordering::Relaxed);
        self.encode_ms_x100.store(0, Ordering::Relaxed);
        self.capture_fps_x10.store(0, Ordering::Relaxed);
        self.last_packet_ms.store(0, Ordering::Relaxed);
        self.last_tick_tiles.store(0, Ordering::Relaxed);
        self.last_tick_hot.store(0, Ordering::Relaxed);
        self.last_tick_full.store(false, Ordering::Relaxed);
        drop(guard);
        self.wake_ui();
        true
    }

    /// Drop the buffered raw frame if the pipeline is still parked. Returns
    /// true when it is still asleep (the caller should then block in
    /// wait_while_sleeping). A client that connected first flips `sleeping`
    /// under the same lock, so its fresh wake-up frame is never cleared.
    pub fn park_buffer(&self) -> bool {
        let _guard = self.power_lock.lock().unwrap_or_else(|e| e.into_inner());
        if !self.live || !self.sleeping.load(Ordering::Acquire) {
            return false;
        }
        self.frames.clear_latest();
        true
    }

    /// Block the capture/encoder threads while the pipeline is parked. Wakes
    /// when a client connects, or on shutdown. A 1 s safety timeout bounds any
    /// missed notification.
    pub fn wait_while_sleeping(&self) {
        let mut guard = self.power_lock.lock().unwrap_or_else(|e| e.into_inner());
        while self.sleeping.load(Ordering::Acquire) && !self.shutdown.load(Ordering::Acquire) {
            let (g, _) = self
                .power_cv
                .wait_timeout(guard, Duration::from_millis(1000))
                .unwrap_or_else(|e| e.into_inner());
            guard = g;
        }
    }

    pub fn stream_dimensions(&self) -> (u32, u32) {
        match self.current_layout() {
            Some(layout) => {
                let q = self.current_quality();
                fit_dimensions(layout.width, layout.height, q.max_width(), q.max_height())
            }
            None => (1280, 720),
        }
    }

    pub fn set_capture_status(&self, status: impl Into<String>) {
        *self
            .capture_status
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = status.into();
        *self.capture_error.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub fn set_capture_error(&self, error: impl Into<String>) {
        *self.capture_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(error.into());
    }

    pub fn set_stream_error(&self, error: Option<String>) {
        *self.stream_error.lock().unwrap_or_else(|e| e.into_inner()) = error;
    }

    pub fn snapshot(&self) -> StatsSnapshot {
        if !self.live && self.input.pen_snapshot().age_ms > 500 {
            // Keep the fixture's tablet status lively in the preview/demo UI.
            self.input.seed_demo_pen();
        }
        let now = self.now_ms();
        let sleeping = self.is_sleeping();
        let last_packet = if sleeping {
            0
        } else {
            self.last_packet_ms.load(Ordering::Relaxed)
        };
        let stream_recent = self.live && last_packet > 0 && now.saturating_sub(last_packet) <= 1500;
        let stream_fps = if sleeping {
            0.0
        } else if stream_recent {
            self.stream_fps_x10.load(Ordering::Relaxed) as f32 / 10.0
        } else if self.live {
            0.0
        } else {
            self.stream_fps_x10.load(Ordering::Relaxed) as f32 / 10.0
        };
        let bandwidth = if sleeping {
            0.0
        } else if stream_recent || !self.live {
            self.bandwidth_kbps.load(Ordering::Relaxed) as f32 / 1000.0
        } else {
            0.0
        };
        let capture_fps = if sleeping {
            0.0
        } else {
            self.capture_fps_x10.load(Ordering::Relaxed) as f32 / 10.0
        };
        let (sw, sh) = self.stream_dimensions();
        let preview_seq = self
            .preview
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|p| p.seq)
            .unwrap_or(0);
        StatsSnapshot {
            live: self.live,
            monitor_idx: self.current_monitor_idx(),
            monitor_count: self.monitors.len(),
            side_by_side: self.is_side_by_side(),
            quality: self.current_quality(),
            stream_width: sw,
            stream_height: sh,
            capture_fps,
            stream_fps,
            bandwidth_mbps: bandwidth,
            encode_ms: if sleeping {
                0.0
            } else {
                self.encode_ms_x100.load(Ordering::Relaxed) as f32 / 100.0
            },
            last_tick_tiles: self.last_tick_tiles.load(Ordering::Relaxed),
            last_tick_hot: self.last_tick_hot.load(Ordering::Relaxed),
            last_tick_full: self.last_tick_full.load(Ordering::Relaxed),
            last_packet_ms: last_packet,
            clients: self.clients.load(Ordering::Relaxed),
            encrypted_clients: self.encrypted_clients.load(Ordering::Relaxed),
            trusted_count: self.trust.len(),
            capture_status: self
                .capture_status
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
            capture_error: self
                .capture_error
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
            stream_error: self
                .stream_error
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
            input_enabled: self.input.enabled(),
            pen: self.input.pen_snapshot(),
            preview_seq,
            now_ms: now,
            sleeping,
        }
    }

    /// Start the web server runtime, capture thread and encoder pipeline.
    pub fn start_services(self: &Arc<Self>, listener: std::net::TcpListener) -> Result<(), String> {
        self.start_services_with_tls(listener, None)
    }

    /// Start HTTP plus an optional HTTPS listener, capture thread and encoder pipeline.
    pub fn start_services_with_tls(
        self: &Arc<Self>,
        listener: std::net::TcpListener,
        tls: Option<(std::net::TcpListener, Arc<rustls::ServerConfig>)>,
    ) -> Result<(), String> {
        if !self.live {
            return Ok(());
        }
        if let Err(e) = listener.set_nonblocking(true) {
            return Err(format!("listener nonblocking: {e}"));
        }
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("pencilbridge-net")
            .build()
            .map_err(|e| format!("tokio runtime: {e}"))?;
        let shared = self.clone();
        runtime.spawn(async move {
            match crate::server::serve(listener, shared.clone()).await {
                Ok(()) => {}
                Err(e) => {
                    shared.set_capture_error(format!("web server: {e}"));
                    eprintln!("pencilbridge: web server stopped: {e}");
                }
            }
        });
        if let Some((tls_listener, config)) = tls {
            let tls_shared = self.clone();
            runtime.spawn(async move {
                match crate::server::serve_tls(tls_listener, tls_shared.clone(), config).await {
                    Ok(()) => {}
                    Err(e) => {
                        tls_shared.set_capture_error(format!("web server (HTTPS): {e}"));
                        eprintln!("pencilbridge: HTTPS server stopped: {e}");
                    }
                }
            });
        }
        *self.runtime.lock().unwrap_or_else(|e| e.into_inner()) = Some(runtime);

        let capture_shared = self.clone();
        let capture = std::thread::Builder::new()
            .name("pb-capture".into())
            .spawn(move || crate::capture::run_capture(capture_shared))
            .map_err(|e| format!("spawn capture: {e}"))?;
        let pipeline_shared = self.clone();
        let pipeline = std::thread::Builder::new()
            .name("pb-stream".into())
            .spawn(move || crate::stream::run_pipeline(pipeline_shared))
            .map_err(|e| format!("spawn stream: {e}"))?;
        let mut threads = self.threads.lock().unwrap_or_else(|e| e.into_inner());
        threads.push(capture);
        threads.push(pipeline);
        Ok(())
    }

    /// Stop every worker, release mouse buttons and close the web server.
    pub fn shutdown(&self) {
        if self.shutdown.swap(true, Ordering::AcqRel) {
            return;
        }
        self.input.release_all();
        let _ = self.server_shutdown.send(true);
        self.frames.request_shutdown();
        self.wake_capture();
        {
            let _guard = self.power_lock.lock().unwrap_or_else(|e| e.into_inner());
            self.power_cv.notify_all();
        }
        let threads = std::mem::take(&mut *self.threads.lock().unwrap_or_else(|e| e.into_inner()));
        for handle in threads {
            let _ = handle.join();
        }
        if let Some(runtime) = self
            .runtime
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            runtime.shutdown_background();
        }
    }
}

impl Drop for AppShared {
    fn drop(&mut self) {
        if !self.shutdown.swap(true, Ordering::AcqRel) {
            self.input.release_all();
            let _ = self.server_shutdown.send(true);
            self.frames.request_shutdown();
            self.wake_capture();
            self.power_cv.notify_all();
        }
    }
}

/// A small synthetic desktop used for headless Rune snapshots and tests.
pub fn demo_preview() -> PreviewFrame {
    const W: u32 = 640;
    const H: u32 = 360;
    let mut rgba = vec![0u8; (W * H * 4) as usize];
    let put = |buf: &mut Vec<u8>, x: i32, y: i32, c: [u8; 3]| {
        if x < 0 || y < 0 || x >= W as i32 || y >= H as i32 {
            return;
        }
        let i = ((y as u32 * W + x as u32) * 4) as usize;
        buf[i] = c[0];
        buf[i + 1] = c[1];
        buf[i + 2] = c[2];
        buf[i + 3] = 255;
    };
    // Desktop backdrop gradient.
    for y in 0..H {
        for x in 0..W {
            let t = y as f32 / H as f32;
            let s = x as f32 / W as f32;
            let c = [
                (18.0 + 16.0 * s + 6.0 * t) as u8,
                (22.0 + 20.0 * s + 8.0 * t) as u8,
                (34.0 + 28.0 * (1.0 - s) + 12.0 * t) as u8,
            ];
            put(&mut rgba, x as i32, y as i32, c);
        }
    }
    let rect = |buf: &mut Vec<u8>, x0: i32, y0: i32, x1: i32, y1: i32, c: [u8; 3]| {
        for y in y0.max(0)..y1.min(H as i32) {
            for x in x0.max(0)..x1.min(W as i32) {
                put(buf, x, y, c);
            }
        }
    };
    let disc = |buf: &mut Vec<u8>, cx: f32, cy: f32, r: f32, c: [u8; 3]| {
        let x0 = (cx - r).floor() as i32;
        let x1 = (cx + r).ceil() as i32;
        let y0 = (cy - r).floor() as i32;
        let y1 = (cy + r).ceil() as i32;
        for y in y0..=y1 {
            for x in x0..=x1 {
                let dx = x as f32 - cx;
                let dy = y as f32 - cy;
                if dx * dx + dy * dy <= r * r {
                    put(buf, x, y, c);
                }
            }
        }
    };
    // Fake app window: dark editor with a toolbar and a white canvas.
    rect(&mut rgba, 40, 30, 600, 330, [24, 28, 38]);
    rect(&mut rgba, 40, 30, 600, 58, [35, 41, 55]);
    rect(&mut rgba, 52, 39, 92, 49, [92, 112, 140]);
    rect(&mut rgba, 100, 39, 124, 49, [65, 80, 102]);
    rect(&mut rgba, 132, 39, 172, 49, [65, 80, 102]);
    rect(&mut rgba, 52, 70, 588, 318, [246, 244, 238]);
    rect(&mut rgba, 72, 88, 202, 100, [42, 48, 62]);
    rect(&mut rgba, 72, 108, 164, 116, [140, 148, 162]);
    // Brush strokes on the canvas.
    let accent = [86, 132, 255];
    let coral = [255, 122, 89];
    let gold = [244, 190, 78];
    for step in 0..=240 {
        let t = step as f32 / 240.0;
        let x = 126.0 + t * 330.0;
        let y = 224.0 - (t * std::f32::consts::TAU * 1.1).sin() * 50.0 - t * 28.0;
        let r = 7.0 - t * 2.0;
        for yy in (y - r - 2.0) as i32..=(y + r + 2.0) as i32 {
            for xx in (x - r - 2.0) as i32..=(x + r + 2.0) as i32 {
                let d = ((xx as f32 - x).powi(2) + (yy as f32 - y).powi(2)).sqrt();
                if d <= r + 1.5 {
                    let alpha = ((r + 1.5 - d) / 1.5).clamp(0.0, 1.0) * 0.95;
                    let i = ((yy as u32 * W + xx as u32) * 4) as usize;
                    if i + 3 < rgba.len() {
                        rgba[i] = (rgba[i] as f32 * (1.0 - alpha) + accent[0] as f32 * alpha) as u8;
                        rgba[i + 1] =
                            (rgba[i + 1] as f32 * (1.0 - alpha) + accent[1] as f32 * alpha) as u8;
                        rgba[i + 2] =
                            (rgba[i + 2] as f32 * (1.0 - alpha) + accent[2] as f32 * alpha) as u8;
                    }
                }
            }
        }
    }
    for step in 0..=110 {
        let t = step as f32 / 110.0;
        let x = 180.0 + t * 260.0;
        let y = 150.0 + (t * std::f32::consts::PI).sin() * 58.0 + t * 42.0;
        disc(&mut rgba, x, y, 5.0 - t * 1.5, coral);
    }
    for step in 0..=70 {
        let t = step as f32 / 70.0;
        let x = 420.0 + t * 96.0;
        let y = 112.0 + t * 34.0 + (t * 9.0).sin() * 12.0;
        disc(&mut rgba, x, y, 3.4, gold);
    }
    // Tiny pen ring suggesting the live hotspot.
    for a in 0..360 {
        let ang = (a as f32).to_radians();
        let x = 298.0 + ang.cos() * 17.0;
        let y = 172.0 + ang.sin() * 17.0;
        disc(&mut rgba, x, y, 2.0, [22, 28, 42]);
    }
    disc(&mut rgba, 298.0, 172.0, 3.2, [22, 28, 42]);
    PreviewFrame {
        seq: 1,
        width: W,
        height: H,
        rgba,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dimension_fit_caps_at_1080p_preserves_aspect_and_even_sides() {
        assert_eq!(fit_dimensions(1920, 1080, 1440, 810), (1440, 810));
        assert_eq!(fit_dimensions(1920, 1080, 1024, 576), (1024, 576));
        assert_eq!(fit_dimensions(1920, 1080, 1920, 1080), (1920, 1080));
        assert_eq!(fit_dimensions(1440, 900, 1440, 810), (1296, 810));
        assert_eq!(fit_dimensions(1366, 768, 1440, 810), (1366, 768));
        assert_eq!(fit_dimensions(1440, 900, 1920, 1080), (1440, 900));
        assert_eq!(fit_dimensions(1919, 1079, 1920, 1080), (1918, 1078));
        // Never upscales, never exceeds 1080p, even with a larger box or monitor.
        assert_eq!(fit_dimensions(1024, 600, 1920, 1080), (1024, 600));
        assert_eq!(fit_dimensions(1920, 1200, 1920, 1080), (1728, 1080));
        assert_eq!(fit_dimensions(2560, 1440, 3840, 2160), (1920, 1080));
        assert_eq!(fit_dimensions(3840, 2160, 9999, 9999), (1920, 1080));
        assert_eq!(fit_dimensions(3440, 1440, 9999, 9999), (1920, 804));
        for (w, h) in [(1024, 576), (1440, 810), (1920, 1080)] {
            let (sw, sh) = fit_dimensions(1920, 1080, w, h);
            assert_eq!((sw, sh), (w, h));
            assert!(sw <= MAX_STREAM_WIDTH && sh <= MAX_STREAM_HEIGHT);
            assert_eq!(sw % 2, 0);
            assert_eq!(sh % 2, 0);
        }
    }

    #[test]
    fn token_normalisation_and_comparison() {
        assert_eq!(normalize_token(" k7m-2qx "), "KMQX");
        assert_eq!(normalize_token(" kpm-wqx "), "KPMWQX");
        assert!(token_matches("KPMWQX", "kpm wqx"));
        assert!(!token_matches("KPMWQX", "KPMWQY"));
        assert!(!token_matches("KPMWQX", "KPMWQ"));
        assert_eq!(normalize_token("KPMWQX2"), "KPMWQX");
        assert!(!token_matches("KPMWQX", "KPMWQY"));
        let t = generate_token();
        assert_eq!(t.len(), 6);
        assert!(t.chars().all(|c| c.is_ascii_uppercase()));
        assert!(t.chars().all(|c| c.is_ascii_alphabetic()));
        assert!(t.chars().all(|c| !"ILO".contains(c)));
    }

    #[test]
    fn demo_preview_has_expected_size_and_is_nontrivial() {
        let p = demo_preview();
        assert_eq!(p.rgba.len(), (p.width * p.height * 4) as usize);
        assert!(p.rgba.chunks_exact(4).all(|px| px[3] == 255));
        // Not a flat image.
        let first = &p.rgba[0..4];
        assert!(p.rgba.chunks_exact(4).any(|px| px != first));
    }

    #[test]
    fn wake_capture_wakes_a_waiting_thread_and_advances_the_epoch() {
        let shared = AppShared::new_demo(vec![MonitorInfo {
            index: 0,
            device: "TEST".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            primary: true,
        }]);
        let seen = shared.capture_wake_epoch();
        let waiter_shared = shared.clone();
        let waiter = std::thread::spawn(move || {
            let start = std::time::Instant::now();
            let next = waiter_shared.wait_capture_wake(seen, Duration::from_secs(2));
            (next != seen, start.elapsed())
        });
        std::thread::sleep(Duration::from_millis(30));
        shared.wake_capture();
        let (changed, elapsed) = waiter.join().unwrap();
        assert!(changed, "wake generation must advance");
        assert!(
            elapsed < Duration::from_millis(250),
            "waiter woke late: {elapsed:?}"
        );
        assert_ne!(shared.capture_wake_epoch(), seen);
    }

    #[test]
    fn idle_clients_put_services_to_sleep_and_a_client_wakes_them() {
        let shared = AppShared::new_live(
            vec![MonitorInfo {
                index: 0,
                device: "TEST".into(),
                x: 0,
                y: 0,
                width: 640,
                height: 360,
                primary: true,
            }],
            "TESTAB".into(),
            0,
            "127.0.0.1".into(),
            Quality::Balanced,
            0,
            true,
        );
        assert!(!shared.snapshot().sleeping);
        assert!(
            !shared.maybe_enter_sleep(),
            "still inside the 10 s-style grace window"
        );
        // Shorten the countdown only after checking the default grace window,
        // so a busy CI thread cannot trip the assertion by being descheduled.
        shared.idle_sleep_after_ms.store(40, Ordering::Relaxed);

        shared.client_connected();
        assert_eq!(shared.clients.load(Ordering::Acquire), 1);
        assert_eq!(
            shared.zero_clients_since_ms.load(Ordering::Relaxed),
            CLIENTS_ACTIVE
        );
        std::thread::sleep(Duration::from_millis(70));
        assert!(
            !shared.maybe_enter_sleep(),
            "a connected client keeps the pipeline awake"
        );
        assert!(!shared.snapshot().sleeping);

        // Last client leaves: countdown starts, then the pipeline parks.
        shared.client_disconnected();
        assert_eq!(shared.clients.load(Ordering::Acquire), 0);
        assert_ne!(
            shared.zero_clients_since_ms.load(Ordering::Relaxed),
            CLIENTS_ACTIVE
        );
        assert!(
            !shared.maybe_enter_sleep(),
            "just disconnected, still in the grace window"
        );
        std::thread::sleep(Duration::from_millis(70));
        assert!(shared.maybe_enter_sleep());
        let snap = shared.snapshot();
        assert!(snap.sleeping);
        assert_eq!(snap.clients, 0);
        assert_eq!(snap.stream_fps, 0.0);
        assert_eq!(snap.capture_fps, 0.0);

        // A new client wakes the parked services immediately.
        shared.client_connected();
        assert!(!shared.is_sleeping());
        assert!(!shared.snapshot().sleeping);
        assert!(!shared.maybe_enter_sleep());
        shared.client_disconnected();
        shared.shutdown();
    }

    #[test]
    fn clients_sleep_together_and_parking_never_clears_a_wake_frame() {
        let shared = AppShared::new_live(
            vec![MonitorInfo {
                index: 0,
                device: "TEST".into(),
                x: 0,
                y: 0,
                width: 640,
                height: 360,
                primary: true,
            }],
            "TESTAB".into(),
            0,
            "127.0.0.1".into(),
            Quality::Balanced,
            0,
            true,
        );
        shared.idle_sleep_after_ms.store(0, Ordering::Relaxed);
        shared.client_connected();
        shared.client_connected();
        assert_eq!(shared.clients.load(Ordering::Acquire), 2);
        std::thread::sleep(Duration::from_millis(5));
        assert!(!shared.maybe_enter_sleep());
        // One of two clients leaves: still connected, countdown must not start.
        shared.client_disconnected();
        assert_eq!(shared.clients.load(Ordering::Acquire), 1);
        assert_eq!(
            shared.zero_clients_since_ms.load(Ordering::Relaxed),
            CLIENTS_ACTIVE
        );
        assert!(!shared.maybe_enter_sleep());
        // Last client leaves: countdown starts, and with a 0 ms grace it parks now.
        shared.client_disconnected();
        assert_eq!(shared.clients.load(Ordering::Acquire), 0);
        assert_ne!(
            shared.zero_clients_since_ms.load(Ordering::Relaxed),
            CLIENTS_ACTIVE
        );
        assert!(shared.maybe_enter_sleep());
        assert!(shared.is_sleeping());

        // While parked, parking drops the buffered raw frame.
        shared.frames.publish(2, 1, vec![1; 8]);
        assert!(shared.park_buffer());
        assert!(shared.frames.latest().is_none());

        // A client connects: a fresh frame published before the encoder gets to
        // its parking step must survive, and park_buffer must report "awake".
        shared.client_connected();
        assert!(!shared.is_sleeping());
        shared.frames.publish(2, 1, vec![2; 8]);
        assert!(!shared.park_buffer());
        assert!(shared.frames.latest().is_some());
        shared.client_disconnected();
        shared.shutdown();
    }

    #[test]
    fn demo_shared_snapshot_is_ready_without_services() {
        let shared = AppShared::new_demo(vec![]);
        let snap = shared.snapshot();
        assert!(!snap.live);
        assert_eq!(snap.preview_seq, 1);
        assert_eq!(snap.stream_width, 1280);
        assert_eq!(shared.lan_ip, DEMO_LAN_IP);
        assert!(shared.invite_url.contains(DEMO_TOKEN));
        assert!(
            shared
                .invite_url
                .starts_with("http://192.0.2.10:8770/#k=KPMWQX&s=")
        );
        assert_eq!(shared.invite_url.rsplit("&s=").next().unwrap().len(), 64);
        assert!(!shared.invite_url.contains("?k="));
        shared.shutdown();
    }

    #[test]
    fn live_invite_uses_fragment_and_pin_attempts_are_serialized_and_throttled() {
        let shared = AppShared::new_live(
            vec![MonitorInfo {
                index: 0,
                device: "TEST".into(),
                x: 0,
                y: 0,
                width: 640,
                height: 360,
                primary: true,
            }],
            "TESTAB".into(),
            8770,
            "127.0.0.1".into(),
            Quality::Balanced,
            0,
            true,
        );
        assert!(
            shared
                .invite_url
                .starts_with("http://127.0.0.1:8770/#k=TESTAB&s=")
        );
        assert_eq!(
            shared.invite_url.rsplit("&s=").next().unwrap(),
            hex::encode(shared.qr_psk)
        );
        let first = shared.begin_pin_attempt().unwrap();
        let busy = match shared.begin_pin_attempt() {
            Ok(_) => panic!("a second concurrent PIN attempt must wait"),
            Err(ms) => ms,
        };
        assert_eq!(busy, 1_000);
        assert_eq!(first.finish(false), 0);
        assert_eq!(shared.begin_pin_attempt().unwrap().finish(false), 0);
        assert_eq!(shared.begin_pin_attempt().unwrap().finish(false), 2_000);
        let blocked = match shared.begin_pin_attempt() {
            Ok(_) => panic!("failed PIN attempts should trigger a pause"),
            Err(ms) => ms,
        };
        assert!(blocked > 0 && blocked <= 2_000);
        shared.shutdown();
    }

    #[test]
    fn display_selection_switches_mode_monitor_and_stream_geometry() {
        let monitors = vec![
            MonitorInfo {
                index: 0,
                device: "LEFT".into(),
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                primary: true,
            },
            MonitorInfo {
                index: 1,
                device: "RIGHT".into(),
                x: 1920,
                y: 176,
                width: 1440,
                height: 900,
                primary: false,
            },
        ];
        let shared = AppShared::new_demo(monitors);
        let mut display_rx = shared.subscribe_display();
        assert!(!display_rx.has_changed().unwrap());
        assert_eq!(shared.stream_dimensions(), (1440, 810));
        assert!(!shared.is_side_by_side());

        shared.set_monitor(1);
        assert_eq!(shared.current_monitor_idx(), 1);
        assert_eq!(shared.stream_dimensions(), (1296, 810));
        assert!(display_rx.has_changed().unwrap());
        display_rx.borrow_and_update();

        shared.set_side_by_side(true);
        assert!(shared.is_side_by_side());
        let layout = shared.current_layout().unwrap();
        assert_eq!((layout.width, layout.height), (3360, 1080));
        assert_eq!(shared.stream_dimensions(), (1440, 462));
        assert!(shared.snapshot().side_by_side);
        assert!(display_rx.has_changed().unwrap());
        display_rx.borrow_and_update();

        // Selecting a monitor from side-by-side returns to single mode.
        shared.set_monitor(0);
        assert_eq!(shared.display_mode(), DisplayMode::Single);
        assert_eq!(shared.current_monitor_idx(), 0);
        assert_eq!(shared.display_signature(), (DisplayMode::Single, 0));
        assert_eq!(shared.stream_dimensions(), (1440, 810));

        // Browser-driven selection paths.
        shared.apply_display_selection(Some(DisplayMode::SideBySide), None);
        assert!(shared.is_side_by_side());
        shared.apply_display_selection(Some(DisplayMode::Single), Some(1));
        assert!(!shared.is_side_by_side());
        assert_eq!(shared.current_monitor_idx(), 1);
        let seen = *display_rx.borrow();
        shared.apply_display_selection(Some(DisplayMode::Single), Some(99));
        assert_eq!(shared.current_monitor_idx(), 1);
        assert_eq!(*display_rx.borrow(), seen);
    }

    #[test]
    fn preview_target_width_defaults_and_snaps_to_even_bounds() {
        let shared = AppShared::new_demo(vec![]);
        assert_eq!(shared.preview_target_width(), PREVIEW_WIDTH);
        shared.set_preview_target_width(1153);
        assert_eq!(shared.preview_target_width(), 1152);
        shared.set_preview_target_width(50);
        assert_eq!(shared.preview_target_width(), MIN_PREVIEW_WIDTH);
        shared.set_preview_target_width(99999);
        assert_eq!(shared.preview_target_width(), MAX_STREAM_WIDTH);
        shared.set_preview_target_width(0);
        assert_eq!(shared.preview_target_width(), MAX_STREAM_WIDTH);
    }
}
