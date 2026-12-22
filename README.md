# PencilBridge

Use an iPad + Apple Pencil (or any browser pointer) as a wireless drawing tablet for a **Windows or Linux** PC over your local network, or switch the same web interface to **Remote** mode to control the PC from a phone with fingers and the on-screen keyboard.

The PC companion is a native Rust desktop app built with [Rune](https://github.com/anomalyco/rune). It serves a small PWA to the tablet/phone, streams the selected display over WebSocket and turns touch, Apple Pencil and mouse/keyboard input into real input on the PC. PencilBridge is open source under the [MIT license](LICENSE).

![PencilBridge desktop app](docs/preview.png)

## Platform support

| | Windows 10/11 | Linux (X11 / XWayland) |
| --- | --- | --- |
| Screen capture | Pooled GDI DIB `BitBlt` + cursor composite | X11 `GetImage` root capture (BGRA conversion) |
| Input injection | `SendInput`: absolute pointer, wheel, keys/shortcuts, Unicode text; **native touch** via `InjectTouchInput` | XTest: pointer, wheel buttons, keys/shortcuts, Unicode text via keycode remap |
| Displays | Win32 per-monitor DPI aware; single display or side-by-side composite | RandR 1.5 monitor objects / X root fallback; single display or side-by-side composite |
| Cursor in stream | Yes | Not yet |
| Cursor hot-tile focus | Yes (`GetCursorInfo`) | Yes (X11 `QueryPointer`) |
| Desktop app | Rune + system tray + Start Menu script | Rune + D-Bus tray + `scripts/install-linux-desktop.sh` |
| Tested in CI | Windows runner | Ubuntu runner under `xvfb-run` |

**Linux notes:** the backend supports X11 sessions and XWayland; a pure Wayland session (no X server for the desktop) is **not supported yet** — log in with an X11 session for now. Native Wayland capture/input would need a separate PipeWire/portal + libei backend, see [docs/PLATFORMS.md](docs/PLATFORMS.md). **macOS is not supported yet**; other targets compile with placeholder backends but cannot capture or inject input. Building and testing the Linux backend from Windows via WSL2 is supported (see [Development and verification](#development-and-verification)).

## Quick start

### Windows

Requirements: Windows 10/11, Rust 1.99.1 (pinned by `rust-toolchain.toml`), the Visual Studio C++ build tools, CMake and **NASM** on `PATH` (the TurboJPEG SIMD build needs it, e.g. `winget install NASM.NASM` or `choco install nasm`), and an iPad on the same Wi-Fi.

```powershell
cd pencilbridge
cargo build --release --locked
.\target\release\pencilbridge.exe
```

1. Allow PencilBridge through Windows Firewall for **Private** networks when prompted. If you dismissed that prompt earlier, run `gsudo powershell -NoProfile -ExecutionPolicy Bypass -File scripts\allow-firewall.ps1` once: Windows remembers a dismissed prompt as a **Block** rule, and block rules override allow rules. The script removes those block rules and adds inbound TCP 8770 (HTTP) and 8771 (optional HTTPS) allow rules on Private networks for the release exe.
2. Add PencilBridge to the Start Menu (current user) once: `powershell -NoProfile -ExecutionPolicy Bypass -File scripts\install-start-menu.ps1`. It creates **PencilBridge** in Start → All apps with the app icon and points at the release exe.
3. The Rune window shows a QR code, the address `http://<pc-ip>:8770` and a six-letter pairing code.
4. On the iPad, scan the QR code with Camera (it opens the invite link), or open the address in Safari and type the pairing code.
5. For a full-screen tablet, use **Share → Add to Home Screen** and launch PencilBridge from the Home Screen icon. The Home Screen, Safari tab and web app manifest use the same PencilBridge icon as the Windows app.

### Linux (X11 / XWayland)

Requirements: a Linux desktop running an **X11 session** (or XWayland), Rust 1.99.1, CMake, NASM and the X11/Wayland/EGL development packages. On Debian/Ubuntu:

```bash
sudo apt-get install -y build-essential cmake nasm pkg-config \
  libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libx11-dev libxcb1-dev \
  libxcursor-dev libxi-dev libxrandr-dev libxinerama-dev libgl1-mesa-dev libegl1-mesa-dev
cargo build --release --locked
./target/release/pencilbridge
```

Optional: add an application-menu entry with `bash scripts/install-linux-desktop.sh` (after building). If a firewall is enabled, allow TCP 8770 (and 8771 if using HTTPS) on trusted LAN interfaces only (for example `sudo ufw allow from <your-lan-subnet> to any port 8770 proto tcp` and `sudo ufw allow from <your-lan-subnet> to any port 8771 proto tcp`). Then open the QR link or `http://<pc-ip>:8770` on the iPad/browser. The release binary prints the invite URL and pairing code when started from a terminal.

Linux limitations at this stage: X11/XWayland only (native Wayland is not supported), the captured image does not composite the cursor yet, and capture allocates a fresh image per frame (higher CPU/memory than the Windows GDI pool). See [docs/PLATFORMS.md](docs/PLATFORMS.md) for backend details and what is needed to add a Wayland backend.

### System tray and Start Menu

- Release builds on Windows are a windowed app (no console window). Closing the window with **X** hides it to the system tray; the LAN server, capture pipeline and tablet stream keep running in the background. The in-app tip strip and the tray tooltip point this out. On Linux the tray uses the desktop's D-Bus status-notifier support; if no tray is available, closing the window quits normally.
- The tray icon uses the PencilBridge artwork and offers **Open PencilBridge**, **Copy invite link**, **Mouse input** (checkable; stays in sync with the in-window switch) and **Quit PencilBridge**. Left-clicking the icon reopens and focuses the window. Windows 11 may put new tray icons under the hidden-icons chevron first; drag the icon onto the taskbar to keep it visible.
- Launching PencilBridge again while it is in the tray (Start Menu, pinned shortcut, desktop entry or `pencilbridge`) signals the running instance through Rune's single-instance channel; its window comes back and the second process exits immediately.
- **Quit PencilBridge** in the tray menu shuts the server down and releases any held mouse buttons. If the tray cannot be created, closing the window quits the app normally instead.
- Icons are generated from `assets/icon-source.png` by `python scripts/make-icons.py` (Pillow + numpy): a multi-size `assets/icon.ico` (16–256 px) embedded in the Windows exe by `build.rs` / `pencilbridge.rc`, a 32 px tray icon, the web/PWA icons in `web/` (opaque 180 px apple-touch-icon, 192/512 rounded tiles, 512 maskable, favicon) and the 96 px desktop-UI logo.

Tap the display name in the top bar (for example **Display 1**) to change which PC monitor is streamed, or choose **Side by side** to show all displays together in one canvas (left-to-right in physical desktop order; the combined stream still fits the preset and 1920×1080 cap). Selecting a single display returns to that monitor. Input on every side-by-side panel is mapped back to that panel's physical monitor.

Put the Apple Pencil on the mirrored screen to draw. The right-hand toolbar switches the mouse button (Draw = left, Right, Middle), zooms/pans, fits the screen and opens settings. Two fingers pinch to zoom and pan while zoomed; when **Finger drawing** is off (default), fingers and palms never draw.

Tap **Remote** at the top of the toolbar (same interface) for finger remote control — useful on a phone:

- **Windows native touch:** inside the screen panel, touches are injected as real multi-touch contacts through `InjectTouchInput`, so the PC's own touch handling applies: **tap** clicks, **press and hold** right-clicks, **drag/swipe** scrolls or moves content in touch-capable apps, and **pinch/two-finger gestures inside the panel** go to the PC. There is no separate Scroll tool on Windows.
- **Pinch the black area outside the panel** to zoom the panel view itself (and use **Out**/**In**/**Fit** to adjust it). Touch inside the panel always goes to the PC.
- **Linux fallback (XTest has no touch injection):** Remote mode uses mouse/wheel compatibility — tap sends left click, tap-and-hold (~450 ms) sends right click, drag sends left press/moves/release, two-finger drag at 100% sends wheel scrolling, and **Scroll** in the toolbar switches one-finger drags to wheel scroll.
- **Keys** opens a compact accessory bar right above the phone keyboard: its text field keeps the text you type visible (while sending it to the PC), and the scrollable strip holds sticky **Ctrl/Alt/Shift** plus Esc/Tab/arrows/Del/Enter/Backspace for shortcuts. Phone soft keyboards/IME and hardware keyboards both work; modifiers clear after the next key.

The **Mouse input** switch in the PC app arms or pauses input injection for pointer, touch, wheel, keyboard and text messages alike. Turning it off, disconnecting the tablet or closing the app releases any held mouse button or touch contact.

### Encrypted stream (default)

The tablet encrypts its WebSocket with an app-layer protocol, so video, pointer input and control messages stay unreadable on the Wi-Fi without installing a CA certificate or owning a domain. **Encrypt stream** is on by default in **Setup** on the tablet; it works over plain HTTP because the bundled crypto library (`web/crypto.js`) is pure JavaScript and does not need WebCrypto/`crypto.subtle`. The PC still accepts plaintext connections for older cached PWAs, other scripts, or when the switch is turned off.

- **Handshake:** ephemeral X25519 key agreement, HKDF-SHA256 and ChaCha20-Poly1305; both sides confirm their keys before any stream data flows. After the handshake every WebSocket data frame is an encrypted binary record with a per-direction counter; tampering, replay or plaintext injection closes the connection.
- **QR link:** the QR code carries a random 256-bit secret in the URL fragment (`#k=<code>&s=<64 hex>`), which browsers never send in the HTTP request. Scanning the QR authenticates with that secret directly, without the slow KDF. The secret rotates every time the PC app starts.
- **Typed code:** manually entering the 6-letter code derives a key with Argon2id (19 MiB, t=2) once per attempt. The PC allows one PIN handshake at a time and pauses PIN attempts after repeated failures (2 s, doubling to 60 s); QR and trusted-device reconnects are unaffected.
- **Trusted device:** encrypted reconnects derive a non-reversible key id and key from the stored device-token hash, so the raw token is never put in a URL.
- **Limits:** the HTML/JS/CSS assets and `/health` are still served over plain HTTP unless HTTPS is enabled, so an active attacker who can modify the page itself can strip or disable encryption. The 6-letter code is low-entropy by design: keep the PC on a trusted LAN, and treat `trusted-devices.json` as a private credential file because its hashes are used to derive device handshake keys.

### Trusted devices

After connecting, open **Setup** on the tablet and turn on **Trusted device**. The browser stores a random 256-bit device token in `localStorage`; the PC stores only its SHA-256 hash in `trusted-devices.json` under the platform config directory. On the next visit the tablet authenticates with a key derived from that token (or sends the token on legacy plaintext connections) instead of the pairing code, so it reconnects without the PIN even after the PC restarts. Turn the switch off on the tablet to revoke its token, or use **Forget all** next to **Trusted devices** in the PC's Connect card to revoke every device (the card shows the current count).

### HTTPS (optional)

HTTPS is separate from the default app-layer encryption and is only needed when you want browser-level TLS (for example to get a secure origin). A managed iPad that cannot install a CA profile can still use **Encrypt stream** over plain HTTP. To enable HTTPS, start PencilBridge with `PENCILBRIDGE_HTTPS=1` (HTTPS listens on 8771 by default; change it with `PENCILBRIDGE_HTTPS_PORT`). On first start PencilBridge creates a local CA in `<config-dir>/tls/` and serves its certificate over HTTP:

1. With the iPad on the same Wi-Fi, open `http://<pc-ip>:8770/ca.cer` in Safari, allow the download, then install the profile in **Settings → Profile Downloaded**.
2. Enable full trust in **Settings → General → About → Certificate Trust Settings** for **PencilBridge Local CA**.
3. Make sure TCP 8771 (HTTPS) is allowed through the PC firewall, then scan the new QR code or open the printed invite URL: it now uses `https://<pc-ip>:8771/#k=<code>&s=<hex>`, the tablet connects over `wss://` (with the app-layer encryption on top), and the PC card shows **HTTPS** instead of **Encrypted**/**LAN only**.

The local CA (`ca.pem`, `ca-key.pem`) persists in the config directory while a fresh one-year leaf certificate is generated on each start for the current LAN IP and hostname, so changing networks does not require reinstalling the CA (restart after the PC's IP changes). To use a certificate you already manage (mkcert, Tailscale, a public CA with DNS-01, etc.), set `PENCILBRIDGE_TLS_CERT` and `PENCILBRIDGE_TLS_KEY` to PEM files; that also enables HTTPS automatically. Public ACME/Let's Encrypt cannot issue a certificate for a bare LAN IP, which is why the built-in option uses a local CA.

## How it works

```
 iPad Safari / browser PWA              Windows or Linux PC (Rune app + background services)
┌───────────────────────┐   HTTP + WS    ┌──────────────────────────────────────────────────────┐
│ canvas band/tile/full │◀──────────────│ axum web server (embedded HTML/JS/CSS, :8770)         │
│ compositor (JPEG)     │  binary stream │          ▲ broadcast ring (Bytes, zero-copy)          │
│ pointer + remote input│───────────────▶│ encoder: capture → PPTD tiles → parallel TurboJPEG     │
│ pinch / pan / ring    │  JSON input    │          ▲ only changed frames                       │
└───────────────────────┘                │ capture: GDI DIB pool (Win) / X11 GetImage (Linux)    │
                                         │          │                                            │
                                         │          ▼ SendInput/InjectTouchInput (Win), XTest     │
                                         │ InputHub ← pointer/touch/key/text/scroll/display       │
                                         └──────────────────────────────────────────────────────┘
```

- **Displays and capture** — the tablet, the PC window or `PENCILBRIDGE_MONITOR` can pick one display, or side-by-side mode composites every display into one top-aligned horizontal canvas (left-to-right in physical desktop order; shorter displays leave opaque black below). The capture thread keeps a platform session per panel and composes them before diffing; switching display or mode releases held input, requests a fresh keyframe and broadcasts the new state to every connected tablet. In single mode on Windows it draws straight into pooled top-down 32-bit DIB sections with GDI (`BitBlt` + cursor composite, no `GetDIBits` copy); on Linux it reads each monitor rectangle from the X11 root window with `GetImage` and converts the server's TrueColor pixels to BGRA. Each frame is compared tile-by-tile against the previous frame and only changed frames are published. Pacing is adaptive and input-woken: pen/touch samples wake the capture thread immediately, and while samples are fresh (pen sample ≤24 ms old or real cursor movement ≤32 ms old) captures run at a 4 ms minimum spacing (~250 fps cap; a 120 Hz Pencil naturally drives ~120 captures/s). While a client is connected the capture thread also samples the real OS cursor every 8 ms (read-only, no injection) so mouse movement on a static screen triggers an immediate capture instead of waiting for the relaxed idle poll. Once input pauses it backs off to 33 ms (50 ms on Saver) while the connected screen is changing, a relaxed 100 ms poll for a static screen with a client, and 120 ms for a visible desktop mirror with no tablet.
- **Stream encoder** — dirty tiles come from the capture thread's fixed-size `ChangeMap` (no second full-frame diff for native streams). TurboJPEG (libjpeg-turbo SIMD) encodes 4:4:4 JPEGs for the sharp presets and 4:2:0 for Saver; native-resolution streams encode directly from the captured surface with zero resize and zero frame copy, while downscaled presets keep two reusable Lanczos3 buffers. During tile updates, downscaled presets resize only the dirty destination tiles from cropped Lanczos3 source regions (pixel-identical to a full-frame resize) and keep the two reusable baseline buffers; a single dirty tile is encoded inline without waking the pool. Tiles and four horizontal complete-frame bands are encoded in parallel on a small Rayon pool; packets are `bytes::Bytes` broadcast zero-copy to every WebSocket. The desktop mirror preview runs on its own worker thread at most 5 Hz, only after the frame's stream packets have been queued, so a sharp preview never blocks capture encoding or adds pen-stream latency.
- **Rune desktop app** — shows the live mirror, pairing QR/code, copy-invite button, stream quality (Saver 1024×576 / Balanced 1440×810 / Crisp 1080p native), monitor picker, encoder stats, tablet input status and the mouse-input arm switch, with the app icon in the title bar/taskbar (and tray). The mirror preview is rendered at the mirror element's actual device-pixel width (reported by its layout handler, so it displays 1:1 instead of upscaling a thumbnail) with a Lanczos3 convolution downscale, at most 5 Hz and only while the window is visible, on a dedicated preview worker thread; a hidden window does no preview work and idle sleep releases the worker's resizer and buffer. The app polls shared state at 8 Hz (also while hidden) and only rebuilds the view when drawn values change; once idle sleep starts, that poll slows to once every 10 s. With `keep_running` plus Rune's `Tray`, closing the window parks the app in the notification area, and `single_instance` brings the hidden window back on relaunch.

### 1080p ceiling, memory and speed

- **Hard 1080p cap** — every preset and display aspect is fitted inside 1920×1080, never upscaled and always even-sided: Saver 1024×576, Balanced 1440×810, Crisp native up to 1920×1080. A 4K or 1440p display streams at 1080p, and a 16:10 display at 1080p height becomes 1728×1080. Preset names (Saver / Balanced / Crisp) and `PENCILBRIDGE_QUALITY` values are unchanged.
- **Bounded memory, no per-frame heap churn (Windows)** — capture uses a two-surface DIB pool (BitBlt output is read/encoded in place; surfaces return to the pool when the encoder drops the frame). Downscaled presets reuse two resized buffers, JPEG workers keep thread-local TurboJPEG compressors and output buffers, and the broadcast ring is small (32 packets) so stale packets are freed promptly. In the headless live benchmark on Windows with the window visible, a 1080p Crisp stream stayed around 23 MB private / 42 MB working set, Balanced around 38 MB / 56–63 MB and Saver around 31–33 MB / 50–51 MB; after a disconnect and idle sleep the process dropped to about 0.6 MB working set (~4–5 MB private). A hidden window with no tablet parks capture immediately and drops its surfaces and buffered frame. The Linux X11 backend shares the reusable encoder buffers but allocates a fresh `GetImage` reply per captured frame.
- **Faster, sharper encoding** — on the Windows test PC (Ryzen 5 5600) the old pure-Rust encoder at 1440×810 q60 4:2:0 took ~9.7 ms and reached 34.7 dB PSNR; TurboJPEG at q88 4:4:4 takes ~3.8 ms with 41.6 dB PSNR. At 1080p, q92 4:4:4 encodes in ~6.7 ms single-threaded (vs ~17.5 ms at old q60 4:2:0) with 43.0 dB vs 34.7 dB PSNR (~7× lower MSE), and splitting complete frames into four parallel bands cuts full-frame pipeline latency on the synthetic benchmark from ~9.5 ms to ~3.6 ms. Complete frames are capped at 30 fps while tile updates run on the fast pointer cadence (input-woken, 4 ms minimum spacing), so 1080p motion stays within Wi-Fi bandwidth. In the synthetic end-to-end benchmark (`bench_latency`, Windows/Ryzen 5 5600, loopback v2 WebSocket), dirty-tile encode-to-client p50 dropped from 4.6 ms to 2.4 ms on Balanced and from 4.1 ms to 1.5 ms on Saver; Crisp single-tile p50 is ~1.5 ms and complete band frames are ~3.6 ms. Run the benchmarks below to reproduce.

### Idle sleep and heartbeat

When no client has been connected for **10 seconds** (also counted from app launch), PencilBridge parks everything expensive and idles until a client returns:

- The capture thread drops its screen DC/DIB pool (Windows) or X11 capture session (Linux) and buffered frame and blocks; the encoder thread frees the raw-frame reference, reusable resize/JPEG buffers, streaming resizer, Rayon tile pool, tile grid, scheduler, preview buffer and resizer scratch, zeroes the throughput counters and blocks. On Windows both then ask Windows to trim the process working set so freed pages leave the working set immediately. No screen captures, resizes, JPEG encodes or preview renders happen while parked.
- Separately from the 10 s sleep timer, hiding the window (tray/minimize) with no tablet connected parks capture right away and releases its surfaces, and the desktop mirror preview is skipped while hidden. While a tablet stays connected, showing the window again requests a fresh captured frame so the preview resumes immediately.
- The desktop app switches its status and mirror header to **Sleeping** (`"sleeping":true` in `/health`) and only wakes its Rune event loop once every 10 s as a cheap state check instead of 8 times per second. Tray/menu actions and controls still work normally.
- The HTTP/WebSocket listener stays up so the tablet can reconnect; that listener is the wake trigger. Opening or reconnecting the PWA registers the client, wakes both threads immediately, recreates the capture surface and sends a fresh full frame. Connected WebSockets receive a protocol-level **Ping every 10 s**; a client that stays silent for three ping periods (at least 30 s) is closed and its client slot released, so a vanished tablet cannot keep the PC awake forever.
- The previous mirror preview image and the tray/window shell remain in memory (~1 MB plus the UI); everything heavier is released. A brief connection resets the 10 s countdown.

### Pointer-prioritised tile streaming (PPTD)

Complete frames are capped at 30 fps; tile updates follow the pointer cadence. When the network cannot keep up (slow Wi-Fi, large screen, heavy motion, or an encoder under load), PencilBridge falls back to a **foveated tile scheduler** so the pixels under and ahead of the Apple Pencil **and** the real PC mouse cursor are always the freshest:

1. Frames are split into 128 px tiles. A tile is dirty only if its pixels differ from what was last sent to clients.
2. Both the tablet pointer's position/velocity and the real OS cursor's position/smoothed velocity (read-only from `GetCursorInfo` on Windows or X11 `QueryPointer` on Linux, mapped into the active stream canvas, including side-by-side panels) are extrapolated 60 ms ahead. Dirty tiles whose centre lies within 1.6 tile widths of **either** active position→prediction segment are **hot**: they are encoded first, with higher JPEG quality (92–96 on Balanced/Crisp, 88–92 on Saver) and 4:4:4 chroma so ink, cursor movement and text stay crisp. This applies simultaneously to pen and mouse, so using the PC mouse while watching the tablet feels as responsive as drawing.
3. Remaining dirty tiles are sent in order of distance to the nearest active focus minus an **age bonus** (`160 px/tick`), while a per-preset byte budget lasts. Ageing guarantees far tiles eventually arrive. Background tiles use quality 84–92 (4:4:4 on Balanced/Crisp, 4:2:0 on Saver).
4. If too much of the screen is dirty at once (video, scrolling), the encoder collapses the update into one complete frame — a single TurboJPEG image or, for band-capable clients, four horizontal JPEG bands encoded in parallel — and paces complete frames to 30 fps. The next tick still prioritises fresh pointer/cursor-local tiles over whatever changed elsewhere.
5. The tablet client also draws a zero-latency local ring at the true Pencil tip, independent of the stream (the ring style is updated before coalesced samples are sent). Incoming JPEGs are decoded concurrently (up to 4 in flight) and their bitmaps are committed strictly in arrival order, so four-band complete frames and tile bursts decode in parallel without drawing stale packets over newer ones. In a headless Chrome check on this PC, 4-band complete-frame receive-to-all-drawn p50 dropped from 20.4 ms to about 10 ms (single-JPEG full frame ~11 ms); this is a desktop Chrome measurement, not an iPad/Safari benchmark. If a client falls behind the broadcast channel, the server drains its stale backlog, waits for the next complete-frame boundary and sends a fresh forced keyframe; if its WebSocket send queue backs up, redundant hover/move samples are dropped by the client while down/up events always go through. On the PC each WebSocket runs its incoming-message reader independently from the stream writer, so slow video sends cannot delay pointer input handling; pointer messages inject immediately and wake capture.

Presets: Saver (1024×576, 4:2:0 complete frames, ~2 MB/s background budget), Balanced (1440×810, 4:4:4, ~6 MB/s) and Crisp (native up to 1920×1080, 4:4:4, ~12 MB/s). All presets cap complete frames at 30 fps and update dirty tiles on the input-woken fast cadence (4 ms minimum spacing) while background bytes stay within the per-preset budget. Complete-frame quality is 82 / 88 / 92. The PC app's **Live mirror** reports encoder fps, bandwidth, encode time, last tick (tiles/hot count or full frame) and tablet input.

### Wire format

- Server → client WebSocket binary packets: **Full** (type 1, 16-byte header), **Tile** (type 2, 19-byte header) and **Band** (type 3, 24-byte header, four horizontal JPEG bands sharing a frame sequence). All integers are little-endian.
- Authentication, encryption and capability negotiation: with **Encrypt stream** on (default), the updated PWA connects to `/ws?e=1&v=2` with no credentials in the URL, runs the X25519/HKDF/ChaCha20-Poly1305 JSON handshake (QR-fragment secret, Argon2id typed code or trusted-device key id) and then wraps every JSON control message and binary stream packet in an encrypted record. With the switch off or on an older server it falls back to `/ws?k=<code>&v=2` for the pairing code or `/ws?d=<device-token>&v=2` for a trusted device. Every v2 connection advertises band support; the server only emits band frames while every connected client advertised `v>=2`; otherwise (cached older PWA, or a script omitting `v`) it falls back to single-JPEG Full frames, which the v2 client also understands. A client that lags the broadcast ring is drained and resumed at the next complete-frame boundary. Each connection reads incoming input on its own task, independent of outgoing stream backpressure; HTTPS connections set TCP_NODELAY.
- JSON messages: pointer messages (`down`/`move`/`up`/`hover`/`cancel`, normalized `x`/`y`, optional button/pressure/pointer/seq), native touch `{"type":"touch","action":"down|move|up|cancel","points":[{"id":1,"x":0.5,"y":0.5,"pressure":0.5}]}`, remote keyboard `{"type":"key","key":"Enter","code":"Enter","modifiers":["ctrl"]}` and `{"type":"text","text":"…"}`, wheel `{"type":"scroll","dx":0,"dy":-1}`, screen switching `{"type":"display","mode":"single","monitor":1}` or `{"type":"display","mode":"side_by_side"}`, `{"type":"ping","t":…}` every 2 s, and trusted-device control `{"type":"trust","name":"…"}` / `{"type":"untrust","token":"…"}`. Server JSON: `hello` (protocol/version/geometry, current `mode`/`monitor`, `monitors` list and `native_touch` capability), `display` (broadcast after any screen/mode change), `pong` (echoed `t`, input-armed state, server clock), and `trusted` (id/token/name) / `untrusted` (revoked) / `trust_error` (message). These are text frames on legacy connections and UTF-8 payloads inside encrypted binary records on `/ws?e=1`. The server also sends a WebSocket protocol Ping every 10 s and closes connections silent for three intervals (at least 30 s).

The complete byte layouts, message fields, band compositing rules, lag recovery and keepalive behavior are documented in **[docs/PROTOCOL.md](docs/PROTOCOL.md)**.

### Security and limits

- Pairing code: six letters from an unambiguous alphabet (no digits). Legacy plaintext WebSockets require it in the upgrade query (or a trusted-device token); `/ws?e=1` carries no credentials in the URL and authenticates inside the encrypted handshake with the typed code, the QR-fragment secret or a derived trusted-device key. Static files, `/health`, `/ca.cer` and `/ca.crt` are unauthenticated. The code is stored in the tablet browser's `localStorage`; scanning the QR link saves it (with the QR secret kept in `sessionStorage`) automatically. Trusted-device tokens are 256-bit random values; the PC stores only SHA-256 hashes, but those hashes are used to derive encrypted-handshake keys, so keep `trusted-devices.json` private. The PC serializes PIN handshakes and throttles repeated failures (3 free, then 2 s doubling to 60 s); there is no other rate limiting. **LAN only:** keep the ports off the internet. With **Encrypt stream** on, the WebSocket is encrypted over HTTP, but the page assets and `/health` remain plain HTTP unless HTTPS is enabled, and an active attacker who can modify the page can disable encryption.
- Input is real PC input: mouse buttons and absolute pointer movement (Apple Pencil tip = left click by default, stylus eraser button = right click), wheel notches, key taps/shortcuts, Unicode text and, on Windows Remote mode, native multi-touch contacts (tap, press-and-hold, drag and multi-finger gestures via `InjectTouchInput`). Linux Remote mode falls back to mouse/wheel gestures because XTest has no touch injection. Touch/pointer pressure and pointer type are sent and shown in the UI, but the mouse, keyboard and Windows touch injection paths do not expose a stylus pressure channel, so pressure-sensitive brushes see mouse input. Pressure/tilt via platform pen APIs is not implemented yet.
- Hover cursor requires an Apple Pencil hover-capable iPad (M2/M4 iPad Pro or newer); it can be turned off in Setup. On other tablets/iPads the pointer moves on touch/drag.
- Apple Pencil single-tap interaction works like a click. Drawing apps that capture the pointer receive drags/curves; the browser client sends coalesced pointer samples when Safari provides them.
- Closing the desktop window hides it to the tray; use **Quit PencilBridge** in the tray menu to stop the server and exit. Crashing/killing the tablet client, pausing **Mouse input**, or quitting releases held buttons on disconnect.

## Configuration

Optional environment variables (same on Windows and Linux):

| Variable | Default | Purpose |
| --- | --- | --- |
| `PENCILBRIDGE_PORT` | `8770` | LAN listen port. `0` binds an ephemeral port (prints the actual URL). |
| `PENCILBRIDGE_TOKEN` | random 6 letters | Fixed pairing code (letters only, uppercased, max 12 characters; digits are stripped). |
| `PENCILBRIDGE_QUALITY` | `balanced` | `saver`, `balanced` or `crisp`. |
| `PENCILBRIDGE_MONITOR` | `0` | Zero-based display index (primary is 0). |
| `PENCILBRIDGE_INPUT` | `1` | Set `0` to start with mouse injection paused. |
| `PENCILBRIDGE_PUBLIC_HOST` | detected LAN IP | Host shown in the pairing URL/QR. |
| `PENCILBRIDGE_HTTPS` | off | Set `1` to serve HTTPS alongside HTTP using the built-in local CA. |
| `PENCILBRIDGE_HTTPS_PORT` | `8771` | HTTPS listen port (`0` binds an ephemeral port). |
| `PENCILBRIDGE_TLS_CERT` / `PENCILBRIDGE_TLS_KEY` | unset | Paths to PEM certificate (chain) and private key; set both to use a custom certificate and enable HTTPS. |
| `PENCILBRIDGE_CONFIG_DIR` | `%APPDATA%\PencilBridge` (Windows) / `~/.config/pencilbridge` (Linux) | Persistent trusted-device store and local TLS CA. Treat this directory as private (the trusted-device hashes also derive encrypted-handshake keys). |

## Development and verification

```bash
cargo test --locked             # protocol, scheduler, input state machine, capture hub, pipeline, server, headless Rune UI
cargo run                       # debug window; headless flags below render PNGs/trees
cargo run -- --snap target/ui.png --tree target/ui-tree.json
cargo run -- --snap target/ui-crisp.png --scene crisp
cargo run -- --snap target/ui-paused.png --scene paused
cargo run -- --snap target/ui-monitor2.png --scene monitor2
node --check web/app.js
node --check web/crypto.js
node --check scripts/smoke.mjs
node --check scripts/crypto/e2e.mjs
```

Headless Rune runs use an offline fixture and do not open the network server or capture the screen. `cargo test --locked` also runs the encrypted-transport tests and, when Node is installed, checks the committed `web/crypto.js` bundle against an in-process server. After editing `scripts/crypto/src.js` or its pinned noble dependencies, rebuild and test the bundle:

```bash
cd scripts/crypto
npm ci
npm test          # vectors + simulated handshake/records
npm run build     # regenerates web/crypto.js
```

Linux X11 integration tests (capture and XTest input) are opt-in so they never touch a real desktop pointer:

```bash
# Standard Linux desktop: isolated virtual X server
xvfb-run -a env PENCILBRIDGE_X11_TESTS=1 cargo test --locked

# WSL2/WSLg: /tmp/.X11-unix is read-only, so run Xvfb over loopback TCP
Xvfb :99 -screen 0 1280x720x24 -listen tcp -ac &
DISPLAY=127.0.0.1:99 PENCILBRIDGE_X11_TESTS=1 cargo test --locked
```

Headless benchmarks (no Rune window, no pointer input, no cursor movement):

```bash
cargo run --release --example bench_pipeline        # synthetic full-frame band vs single JPEG + tile latency
cargo run --release --example bench_latency -- all 120 # synthetic publish -> real v2 WebSocket client latency (tile/burst/band/preview)
cargo run --release --example bench_live -- crisp 3 # real capture + WebSocket on an ephemeral port (also balanced / saver)
```

Live smoke test (server must be running; read-only, sends no pointer input; checks the plaintext legacy path and, when advertised, an encrypted PIN handshake with ping/pong). Release builds are windowed apps, so start them with `Start-Process` (or from the Start Menu) on Windows and quit from the tray menu afterwards; on Linux start `./target/release/pencilbridge &` and quit from the tray or terminate the process:

```powershell
$env:PENCILBRIDGE_TOKEN = 'TESTAB'
Start-Process .\target\release\pencilbridge.exe
node scripts\smoke.mjs http://127.0.0.1:8770 TESTAB
```

### Layout

```
src/main.rs        Rune desktop app: view, polling, QR, tray, single-instance, startup
src/app.rs         shared atomics/hubs, presets, QR demo fixture, lifecycle, working-set trim
src/capture.rs     capture thread, ChangeMap diff, FrameHub, backend dispatch
src/capture_windows.rs   pooled GDI DIB capture (BitBlt + cursor)
src/capture_linux.rs     X11 GetImage capture + BGRA conversion
src/capture_unsupported.rs  placeholder for other targets
src/monitors.rs    MonitorInfo, DisplayLayout (single/side-by-side panels) + coordinate mapping
src/monitors_{windows,linux,unsupported}.rs  Win32 / RandR 1.5 enumeration
src/input.rs       portable flags/keys/touch, InputHub state machine, PenTracker, CursorTracker
src/input_{windows,linux,unsupported}.rs  SendInput+InjectTouchInput / XTest pointer+wheel+keyboard / placeholder
src/scheduler.rs   pen+cursor predicted foveated tile scheduler (PPTD) + tests
src/stream.rs      TurboJPEG scratch/pool, parallel tile & band encoding, resize, preview, pipeline
src/server.rs      axum HTTP + WebSocket server, embedded client assets, band capability, encrypted transport
src/protocol.rs    binary Full/Tile/Band packets + JSON message + encrypted-handshake formats
src/crypto.rs      X25519 + HKDF + ChaCha20-Poly1305 records, Argon2id PIN key, device key derivation
src/trust.rs       trusted-device token hashes + persistent store + encrypted key-id lookup
src/tls.rs         optional HTTPS listener, local CA/leaf generation, custom PEM loading
src/dialog.rs      native startup-error message box (Windows)
examples/bench_pipeline.rs  headless synthetic complete-frame/tile benchmark
examples/bench_latency.rs   headless publish -> real WebSocket client p50/p95 latency benchmark
examples/bench_live.rs      headless real-capture WebSocket throughput/memory benchmark
build.rs           Windows icon/version resource embedding (no-op on other targets)
pencilbridge.rc    Windows exe icon resource (id 1) + version info
assets/            icon-source.png (1024 px artwork), icon.ico, icon-256.png, tray-32.rgba
web/               iPad/browser client: index.html, app.js, crypto.js (generated), style.css, manifest, icons, favicon
docs/              preview.png, icon.png, PROTOCOL.md, PLATFORMS.md
scripts/crypto/    pinned noble deps, src.js, build.mjs -> web/crypto.js, test.mjs, e2e.mjs, THIRD_PARTY_LICENSES.txt
scripts/make-icons.py         regenerates every icon from assets/icon-source.png
scripts/install-start-menu.ps1  Windows Start Menu shortcut
scripts/allow-firewall.ps1    Windows firewall repair (removes stale Block rules, adds TCP 8770 allow)
scripts/install-linux-desktop.sh  Linux .desktop entry + icon installer
scripts/smoke.mjs  live HTTP/WS smoke test
.github/           CI workflow (Windows + Linux/Xvfb)
```

Rune is pre-release and pinned to `c92399f51528be7fd49a7d9937865f9037f44337` with the patch block from its README. Run the desktop app from a **release** build for smooth streaming; debug builds are only intended for tests/headless snapshots. (Generic resize/JPEG paths are monomorphized into the app crate, so an unoptimized dev build is much slower at full-resolution resizing.) See [AGENTS.md](AGENTS.md) and [docs/PLATFORMS.md](docs/PLATFORMS.md) for architecture, invariants and backend details.

## Troubleshooting

- **Tablet cannot open the page (Windows)** — allow `pencilbridge.exe` through Windows Defender Firewall on Private networks, confirm both devices are on the same subnet and that the Wi-Fi access point does not isolate clients. `http://127.0.0.1:8770/health` works only from the PC itself.
- **Tablet cannot open the page (Linux)** — check the distribution firewall (for example `sudo ufw status`) and allow TCP 8770 (plus 8771 for HTTPS) from your LAN only; confirm both devices are on the same subnet and that the access point does not isolate clients.
- **Linux capture error / cannot connect to X11 display** — the Linux backend needs an X11 session or XWayland with `DISPLAY` set. A Wayland-only session is not supported yet; choose an “X11 session” at the login screen or use XWayland. In WSL2, ensure the test uses an X server over TCP as shown above.
- **“That code was not accepted”** — codes are letters only and the PC restarted with a new random code; enter the code shown in the app (or set `PENCILBRIDGE_TOKEN`). After several wrong PIN attempts the PC pauses PIN handshakes for a few seconds (the message says how long); QR scans and trusted devices are not paused. If a trusted device was forgotten on the PC, reconnect with the pairing code to trust it again.
- **Encrypted stream issues** — **Setup → Encrypt stream** is on by default and needs the current PC build (the tablet falls back to plaintext automatically against an older server). If an encrypted connection cannot be established, update the PC or turn **Encrypt stream** off to use the legacy plaintext transport; the PC's Connect card shows **Encrypted** when a client is using it.
- **HTTPS certificate warning on iPad** — install and fully trust the local CA from `http://<pc-ip>:8770/ca.cer` as described under HTTPS, or set `PENCILBRIDGE_TLS_CERT`/`PENCILBRIDGE_TLS_KEY` to a certificate the iPad already trusts.
- **Laggy stream** — choose Balanced or Saver, lower tablet zoom to Fit, or improve Wi-Fi signal; the title bar shows live bandwidth. Crisp complete frames are 1080p 4:4:4 JPEGs; Balanced uses less bandwidth and Saver is lightest. With the PC wired to the router and tablet on 5 GHz, static desktop updates are usually one or two tiles (a few KB each).
- **Capture error (Windows)** — protected DRM surfaces cannot be captured by GDI; choose another display or close the protected window.
- **Port already in use** — set `PENCILBRIDGE_PORT` to a free port. Fatal startup errors in the Windows release build also show a native message box; on Linux they are printed to stderr.
- **Closed the window but the server is still up** — that is the tray mode: click the PencilBridge tray icon (under the hidden-icons chevron on Windows 11 if not promoted) to reopen, or choose **Quit PencilBridge** from its menu to stop.
- **The app says “Sleeping”** — normal after 10 s with no tablet connected: capture, encoding and preview work are paused to save CPU, GPU and memory. Open PencilBridge on the tablet (or reconnect it) and the stream wakes automatically with a fresh full frame; no need to restart the PC app.

## License

[MIT](LICENSE) © PencilBridge contributors. Third-party dependencies and bundled assets retain their own licenses.
