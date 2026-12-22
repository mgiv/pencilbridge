# Platform support and backend guide

PencilBridge is built around a shared core (capture loop, `ChangeMap`/`FrameHub`,
TurboJPEG stream encoder, PPTD scheduler, axum server, embedded PWA, Rune desktop
UI and tray) with small OS-specific backends for display enumeration, screen
capture and mouse/keyboard input.

## Support matrix

| Capability | Windows | Linux (X11 / XWayland) | Other targets (macOS, BSD, …) |
| --- | --- | --- | --- |
| Desktop app / tray / single-instance | Rune + Win32 tray | Rune + D-Bus tray (desktop portal; needs a session bus) | Rune where supported |
| Display enumeration | Win32 `EnumDisplayMonitors`, per-monitor DPI aware | RandR 1.5 monitor objects; falls back to the X screen root | Placeholder 1920×1080 monitor |
| Screen capture | Pooled top-down DIB sections: `BitBlt` + cursor composite direct into mapped pixels, no `GetDIBits` copy, two-surface pool, zero per-frame heap allocation in the native hot path | X11 `GetImage` of the root window per monitor; TrueColor 16/32 bpp conversion to BGRA (fast path for standard 32-bit BGRX). Allocates a fresh image buffer per captured frame | Placeholder returns a clear error |
| Display selection / side-by-side | Shared `DisplayLayout`: one monitor or a top-aligned composite of all displays (capture sessions per panel, composed BGRA frame) | Same shared layout and composition over RandR root rectangles | Same shared layout (placeholder monitor) |
| Pointer/wheel input injection | `SendInput` absolute pointer over the whole virtual desktop + wheel | XTest extension (`XTestFakeInput`) absolute root coordinates + buttons 4–7 | Placeholder reports "not implemented" |
| Native touch injection (Remote mode) | `InjectTouchInput`: up to 10 contacts, complete multi-contact frames, `TOUCH_FEEDBACK_NONE`, pressure + contact area + orientation | Not available (XTest has no touch injection); the PWA keeps mouse/wheel fallback gestures | Placeholder reports "not implemented" |
| Keyboard input injection | `SendInput` virtual keys/shortcuts + `KEYEVENTF_UNICODE` text | XTest key events via current keymap + spare-keycode remap for Unicode text | Placeholder reports "not implemented" |
| Cursor in stream | Composited by GDI | Not composited yet | — |
| Cursor hot-tile focus | Visible cursor from `GetCursorInfo`, read-only | Root pointer from X11 `QueryPointer`, read-only | Inactive (no cursor focus) |
| Native Wayland | — | Not yet (XWayland only: capture sees X11 clients; use an X11 session for full-desktop capture and input) | — |
| Working-set trim on idle sleep | `EmptyWorkingSet` | No-op (normal page reclaim) | No-op |
| X11 integration tests | — | Opt-in via `PENCILBRIDGE_X11_TESTS=1` on an isolated Xvfb display | — |
| CI | `windows-latest` build + tests | `ubuntu-latest` build + tests under `xvfb-run` | — |

Shared, OS-independent additions (Windows and Linux): **optional app-layer
encryption** for the WebSocket (X25519 + HKDF-SHA256 + ChaCha20-Poly1305 in
ring, Argon2id for typed pairing codes, pure-JS noble bundle in the browser so
it works over plain HTTP without WebCrypto or a CA), **optional HTTPS** via
rustls/ring + tokio-rustls (built-in rcgen local CA or custom PEM cert/key),
and **trusted devices** (256-bit tokens stored as SHA-256 hashes; encrypted
reconnects use a key id derived from the hash). Persistent files live in the
shared config dir (`%APPDATA%\PencilBridge` on Windows,
`~/.config/pencilbridge` on Linux, overridable with
`PENCILBRIDGE_CONFIG_DIR`): `trusted-devices.json` and `tls/ca.pem`,
`tls/ca-key.pem` (0600 on Unix). No OS TLS store or native crypto backend is
required; the QR pre-shared secret and PIN salt exist only in process memory.
Latency features are shared too: pointer input wakes the capture thread
immediately (4 ms minimum spacing while pen samples or cursor movement are
fresh, then backoff), the capture thread samples the real OS cursor every 8 ms
while a client is connected so mouse motion on a static screen wakes capture,
hot tiles are scored against both the pen and the real cursor (both
extrapolated 60 ms ahead), downscaled tile updates crop-resize only dirty
destination tiles, each WebSocket reader is decoupled from its stream writer,
and the TLS listener sets `TCP_NODELAY` on accepted sockets before the rustls
handshake. Remote-control `key`/`text`/`scroll` and native `touch` messages go
through the same InputHub and pause switch as pointer input. Display switching
and side-by-side composition are shared: any connected browser (top-bar screen
picker), the PC window or `PENCILBRIDGE_MONITOR` selects the monitor/mode, the
shared state broadcasts a `display` message to every client, and pointer, touch
and cursor-focus coordinates map through the active `DisplayLayout`. The PWA
keyboard accessory bar (visible draft text plus scrollable special-key strip)
and background pinch-zoom are client-side behaviour shared by both platforms.

### Linux backend details and current limits

- **Session type:** the Linux backend talks to the X server named by `DISPLAY`.
  It works on an X11 desktop session and for X11/XWayland clients, and is
  tested in WSL2 using `Xvfb`. On a pure Wayland desktop, `DISPLAY` may only be
  XWayland: root-window capture will not include native Wayland windows and
  XTest cannot inject into native Wayland clients. Add a Wayland backend
  (PipeWire/portal + libei/uinput) beside the X11 one rather than replacing it.
- **Multi-monitor:** RandR 1.5 monitor objects are used when available so the
  monitor picker matches the desktop layout. `x`/`y` are X root coordinates and
  input uses those same root coordinates. If RandR returns no monitors, the
  whole X root is a single monitor. If every monitor reports non-primary, the
  first one is promoted so "primary first" ordering remains true. Side-by-side
  mode runs one X11 `CaptureSession` per panel and composes their BGRA frames
  into the shared horizontal canvas, exactly as on Windows.
- **No native touch:** XTest can only inject pointer, button, key and wheel
  events, so the Linux sink keeps the default `supports_touch() == false` and
  `hello.native_touch` is `false`. The PWA then uses its mouse/wheel Remote
  mode gestures (tap, hold right-click, drag, two-finger wheel scroll, Scroll
  tool); inside-canvas pinch on Linux keeps the existing local zoom/pan
  behaviour, while pinching the black area always zooms the local view.
- **Pixel formats:** the root visual is inspected at session start. The common
  32-bit little-endian BGRX layout is passed through without per-pixel work;
  32-bit MSB-first, 16-bit RGB565 and other contiguous-mask layouts are
  converted with a per-pixel loop. Depth/format values other than 16 or 32 bpp
  return an explicit error.
- **Capture path:** `GetImage` reads through the X11 connection each capture
  and allocates the reply buffer in `x11rb`; there is currently no XShm/XDamage
  or PipeWire zero-copy path, so Linux CPU usage and latency are higher than
  the Windows GDI pool. The shared capture loop still only publishes changed
  frames and uses the same pacing/idle-sleep rules.
- **Cursor:** X11 root capture does not include the pointer; the tablet shows
  the pointer only when an application draws a cursor. Cursor-hot scheduling
  still works because `CaptureSession::cursor_position()` queries the root
  pointer with `QueryPointer` and maps it into the monitor rectangle. XFixes
  cursor compositing is a possible follow-up.
- **Keyboard/scroll injection:** XTest uses the current X server keymap. Browser
  `code` values resolve to keysyms (named/navigation keys, letters, digits,
  US-layout punctuation, F1–F24) and modifiers are pressed around the key via
  their keymap keycodes. Literal text uses an existing level-0/1 keymap entry
  when available; other characters temporarily remap a spare keycode,
  press/release it, and restore the mapping. Wheel notches map to X buttons
  4/5 (vertical) and 6/7 (horizontal).
- **WSL2 note:** default WSLg mounts `/tmp/.X11-unix` read-only, so a locally
  started `Xvfb` cannot create a Unix socket there. Start Xvfb with TCP and use
  `DISPLAY=127.0.0.1:99` (with `-listen tcp -ac`) for the opt-in tests, as
  described in `AGENTS.md`.
- **Build dependencies:** besides Rust 1.99.1, the build needs CMake and NASM
  for TurboJPEG's SIMD build, and the usual winit/wgpu X11/Wayland/EGL
  development packages (listed in the README and CI workflow).

### Windows backend details

- Capture uses pooled top-down 32-bit DIB sections written directly by
  `BitBlt` and `DrawIconEx` (cursor) with no intermediate copy. Two surfaces
  cover the previous published frame and the frame currently being drawn;
  when both are in flight the tick is skipped after a 12 ms wait instead of
  allocating a third surface.
- Display enumeration uses per-monitor DPI awareness v2 and sorts displays
  primary first, then left-to-right/top-to-bottom.
- Pointer input uses `SendInput` with `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`
  normalized across the virtual desktop. Event flag values in common code
  match the Windows constants so the backend passes them straight through.
  Wheel input uses `MOUSEEVENTF_WHEEL`/`MOUSEEVENTF_HWHEEL` (120 units per
  notch). Keyboard shortcuts/keys use virtual keys with modifier down/key/up
  batches (extended-key flag for navigation keys); literal text uses
  `KEYEVENTF_UNICODE` code units, with newlines/tabs mapped to Enter/Tab.
- **Native touch (Remote mode):** `SendInputSink::supports_touch()` is `true`.
  The first touch frame lazily calls `InitializeTouchInjection(10, TOUCH_FEEDBACK_NONE)`
  once (failure is cached and reported through `InputHub::last_error`). Each
  `send_touch` call builds a `POINTER_TOUCH_INFO` for every active contact — type
  `PT_TOUCH`, physical virtual-desktop pixel coordinates, contact rect ±2 px,
  `TOUCH_MASK_CONTACTAREA | TOUCH_MASK_ORIENTATION | TOUCH_MASK_PRESSURE`,
  orientation 90°, pressure scaled to 0–32000 — and submits them in a single
  `InjectTouchInput` call. Windows requires every active contact in each call:
  Down = `DOWN|INRANGE|INCONTACT`, Move = `UPDATE|INRANGE|INCONTACT`,
  Up = `UP`, Cancel = `UP|CANCELED`. InputHub owns the contact-slot bookkeeping
  (`MAX_TOUCH_CONTACTS = 10`), lifts all contacts when input is paused, the client
  disconnects or the display/mode changes, and tests validate the pure
  `POINTER_TOUCH_INFO` conversion without ever injecting real touch.
- Cursor focus calls `GetCursorInfo` in the capture session for a visible
  cursor hotspot; it is read-only and matches what GDI composites into the
  stream.
- Working set is trimmed with `EmptyWorkingSet` after idle sleep or hidden
  capture parking.

## Backend contract

Common modules dispatch through `#[cfg(target_os = ...)]` + `#[path = "..."]` to
three backend files per platform, plus `*_unsupported.rs` fallbacks so every
other target still compiles.

### `monitors_<os>.rs`

```rust
pub fn ensure_dpi_awareness();              // no-op on X11
pub fn fallback_device() -> &'static str;    // device label for the fallback monitor
pub fn enumerate() -> Vec<MonitorInfo>;      // shared code sorts, promotes a primary and assigns indices
```

`MonitorInfo { index, device, x, y, width, height, primary }` is in virtual-screen
coordinates (negative origins allowed, e.g. a monitor left of the primary).

### `capture_<os>.rs`

```rust
pub struct CapturedBuffer { /* pixel storage */ }
impl CapturedBuffer { pub fn bytes(&self) -> &[u8]; } // BGRA/BGRX, whole monitor, top-down
pub struct CaptureSession { /* connection/DC + pool */ }
impl CaptureSession {
    pub fn new(monitor: &MonitorInfo) -> Result<Self, String>;
    /// Capture one frame. Ok(None) means "busy, skip this tick" (optional backpressure).
    pub fn capture(&self) -> Result<Option<Arc<CapturedBuffer>>, String>;
    /// Current visible OS cursor position in virtual-screen pixels, read-only
    /// (None when hidden/unavailable). Used for cursor-hot scheduling.
    pub fn cursor_position(&self) -> Option<(i32, i32)>;
}
```

The fourth byte of each pixel is ignored by the BGRX TurboJPEG encoder (alpha
is not needed), so a native 32-bit BGRX/XRGB buffer can be returned without
rewriting pixels when its channel order matches. Do not expose raw OS handles
outside the backend file; shared code only sees `bytes()` behind an `Arc`.

### `input_<os>.rs`

```rust
pub fn default_sink() -> Arc<dyn MouseSink>;
```

`MouseSink` (the platform input backend trait) requires
`send(&self, events: &[MouseEvent]) -> Result<(), String>` and
`virtual_screen(&self) -> (i32, i32, i32, i32)` (left, top, width, height). It
also has optional `send_key(&KeyInput)`, `send_text(&str)` and
`send_scroll(dx, dy)` methods; their defaults return a clear error for
backends without keyboard/wheel support. For native touch it has
`supports_touch() -> bool` (default `false`, advertised to browsers as
`hello.native_touch`) and `send_touch(&[TouchContact])` (default error).
`TouchContact` carries a backend slot `id` (0..MAX_TOUCH_CONTACTS), physical
pixel `x`/`y`, `pressure` (0..1) and a `TouchPhase` of `Down`/`Move`/`Up`/`Cancel`;
each call receives the complete frame of active contacts. `KeyInput` carries
the browser `key`, optional physical `code`, and ctrl/alt/shift/meta booleans. A
`MouseEvent` carries `flags: u32`, `dx: i32`, `dy: i32`. Flags are portable
constants in `src/input.rs`:

- `FLAG_MOVE` (0x0001), `FLAG_ABSOLUTE` (0x8000), `FLAG_VIRTUALDESK` (0x4000)
- `FLAG_LEFTDOWN` (0x0002), `FLAG_LEFTUP` (0x0004)
- `FLAG_RIGHTDOWN` (0x0008), `FLAG_RIGHTUP` (0x0010)
- `FLAG_MIDDLEDOWN` (0x0020), `FLAG_MIDDLEUP` (0x0040)

Their numeric values equal the Win32 `MOUSEEVENTF_*` constants. With
`FLAG_MOVE | FLAG_ABSOLUTE | FLAG_VIRTUALDESK`, `dx`/`dy` are 0..65535 across
the virtual screen rectangle. A button flag may be combined with the move flags
in one event (press/release at that position); backends must move first, then
press/release. A backend that cannot inject input should return a descriptive
`Err(String)` rather than panicking; the hub records the last error.

## Testing a new or existing backend

- Unit tests for pixel conversion and coordinate mapping should run everywhere.
- Tests that touch a real display server must be opt-in (`PENCILBRIDGE_X11_TESTS=1`
  on Linux) and documented to run only against an isolated virtual display
  (Xvfb). Never move the pointer in default test runs.
- Add the OS to the CI matrix (`.github/workflows/ci.yml`) with the needed build
  packages and display server setup.
- Update the README support matrix and this document.
