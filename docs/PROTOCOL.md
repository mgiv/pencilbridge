# PencilBridge wire protocol

This document describes the HTTP endpoints, WebSocket upgrade parameters, JSON
control messages and binary stream packets exchanged between the PC companion
and the embedded browser client. All integers are **little-endian**.

The server is the source of truth; `src/protocol.rs` contains the packet
encoders/parsers and `src/server.rs` handles upgrades, while `src/crypto.rs`
and the browser bundle built from `scripts/crypto/src.js` implement the
optional encrypted transport.

## HTTP endpoints

| Path | Content |
| --- | --- |
| `/`, `/index.html` | Embedded PWA shell (no-store). |
| `/app.js`, `/crypto.js`, `/style.css` | Embedded client script, generated pure-JS crypto bundle and styles (no-store). |
| `/manifest.webmanifest` | PWA manifest. |
| `/icon-180.png`, `/apple-touch-icon*.png`, `/icon-192.png`, `/icon-512.png`, `/icon-maskable-512.png`, `/icon-32.png`, `/favicon.ico` | Icons (cached 1 day). |
| `/health` | Unauthenticated JSON health snapshot (see below). |
| `/ca.cer`, `/ca.crt` | Built-in local CA certificate (DER/PEM) when HTTPS runs with a generated CA; 404 otherwise. Unauthenticated so an iPad can install the CA before trusting HTTPS. |
| `/ws?e=1[&v=2]` | Optional app-layer encrypted WebSocket (stream + input + control). The upgrade always succeeds; authentication and encryption happen in the JSON handshake below. |
| `/ws?k=<pairing-code>[&v=2]` | Legacy plaintext WebSocket with the pairing code. Returns HTTP 401 when the code is wrong. |
| `/ws?d=<device-token>[&v=2]` | Legacy plaintext WebSocket authenticated with a trusted-device token issued by a `trust` request. |

`/health` response fields: `ok`, `name`, `version`, `protocol`, `e2e: true`,
`e2e_protocol: 1`, `stream: { width, height }`, `live`, `sleeping`. A browser
uses `e2e` to decide whether the encrypted transport is available (an older
server omits it and gets the plaintext path).

Security note: **Encrypt stream** in the tablet's Setup sheet is on by default
for the new PWA and uses the app-layer transport over plain HTTP, without a CA
or WebCrypto. Turning it off, or using a cached older client, selects the
legacy plaintext WebSocket. HTTPS is separately optional
(`PENCILBRIDGE_HTTPS=1` or custom PEM cert/key); the same router is served on
both listeners. Pairing codes are six letters (no digits). Static assets,
`/health` and the CA download endpoints are unauthenticated. The page itself
is served over HTTP unless HTTPS is enabled, so an active attacker able to
modify the served HTML/JS can bypass or disable app-layer encryption; it
protects against passive Wi-Fi capture and active tampering of the WebSocket,
not against tampering with the unauthenticated page load. The server is
intended for a trusted LAN; do not expose its ports to the internet.

## Encrypted transport (`/ws?e=1`)

The invite URL puts its secrets in the **URL fragment**, which browsers never
send in the HTTP request:

```
http://<pc-ip>:<port>/#k=<pairing-code>&s=<64-hex-secret>
```

`s` is a fresh 256-bit random QR secret generated per live start; the tablet
saves it in `sessionStorage` and strips the fragment from the address bar.
Legacy `?k=` links are still parsed for compatibility.

### Handshake

No credentials appear in the upgrade query. After the WebSocket opens:

1. The server sends a plaintext JSON text frame:
   ```json
   { "type": "crypto_hello", "v": 1,
     "sid": "<32 hex>", "eph": "<64 hex server X25519 public key>",
     "salt": "<32 hex per-start PIN salt>",
     "kdf": { "m": 19456, "t": 2, "p": 1 } }
   ```
   `sid` is 16 random bytes; the server ephemeral X25519 key is generated per
   connection. `salt` is public and stays fixed for a run.
2. The client derives the pre-shared key (PSK) for one of three modes:
   - `pin`: `Argon2id(normalized pairing code, salt, m=19456 KiB, t=2, p=1,
     dkLen=32)`. Normalization keeps ASCII letters and uppercases them, matching
     the pairing-code input filter.
   - `qr`: the 32 bytes decoded from `s` (no slow KDF).
   - `device`: for the 64-hex trusted-device token (lowercase/trimmed),
     `H = SHA-256(token)`, `kid = SHA-256("pencilbridge-v1-device-id" || H)[0..8]`,
     `PSK = SHA-256("pencilbridge-v1-device-psk" || H)`. Only `kid` (16 hex)
     is sent; the raw token and hash never travel.
3. The client generates an ephemeral X25519 key pair, computes
   `S = X25519(client_ephemeral_private, server_eph)`, and builds:
   ```
   transcript = "pencilbridge-e2e-v1" || sid || server_eph || client_eph
                || mode_byte            (pin=1, qr=2, device=3)
   ```
   Using HKDF-SHA256 with `salt = PSK`, `IKM = S`, `info = transcript`,
   expand 128 bytes:
   `c2s_key || s2c_key || c2s_confirm || s2c_confirm` (32 bytes each).
   `client_proof = ChaCha20-Poly1305(c2s_confirm, nonce 0, AAD transcript,
   "pencilbridge-v1-confirm-client")`.
   It sends a plaintext JSON text frame:
   ```json
   { "type": "crypto_auth", "v": 1, "mode": "pin|qr|device",
     "eph": "<64 hex>", "kid": "<16 hex, device mode only>",
     "proof": "<hex ciphertext+tag>" }
   ```
4. The server derives the candidate PSK for the claimed mode (Argon2id for its
   configured code with the same salt/parameters, its current QR secret, or
   the PSK derived from the matched trusted-device hash), performs the same
   X25519 agreement and HKDF, and opens `proof`. It registers the client and
   subscribes it to the stream only after this succeeds.
   - On failure it sends `{"type":"crypto_error","code":"...","message":"..."}`
     and closes. Codes: `bad_credential` (wrong code/QR/device),
     `rate_limited` (PIN pause active or another PIN attempt in flight),
     `bad_handshake`, `timeout`, `internal`.
   - PIN-mode attempts are serialized and throttled globally: the first three
     consecutive failures are accepted without a pause, then the pause starts
     at 2 s and doubles per further failure up to 60 s. A successful PIN
     handshake resets the counter. QR and device modes are unaffected.
5. On success the server sends:
   ```json
   { "type": "crypto_ready", "v": 1, "proof": "<hex ciphertext+tag>" }
   ```
   where `proof = ChaCha20-Poly1305(s2c_confirm, nonce 0, AAD transcript,
   "pencilbridge-v1-confirm-server")`. The client verifies it; both sides then
   stop using plaintext JSON.

The client `hello`, all JSON replies (`pong`, `trusted`, `untrusted`,
`trust_error`), binary stream packets and all client JSON messages are then
sent as encrypted binary records. Before authentication the server does not
count the connection as a client and does not wake capture/encoder.

### Encrypted records

After `crypto_ready`, every data message **in both directions** is a single
WebSocket binary frame:

```
byte 0      0xE1 (record version)
1..N        ChaCha20-Poly1305 ciphertext of the plaintext message
N+1..N+16   Poly1305 tag
```

- Plaintext is the original UTF-8 JSON text (for control messages) or the
  original Full/Tile/Band packet bytes (for the stream). There is no extra
  inner header.
- AAD is the single byte `[0xE1]` for every record.
- Nonce is 12 bytes: `0x00000000 || counter_le_u64` (so bytes 4..12 are a
  little-endian 64-bit counter starting at 0 and incrementing by one per
  record in each direction). Each direction has its own key, so counters are
  independent. Receivers advance the counter only after successful
  authentication; any tag failure, replay, wrong counter, unknown first byte
  or unexpected plaintext control frame closes the connection. Anything that
  does not start with `{` after decryption is treated as a stream packet.
- WebSocket protocol Ping/Pong/Close control frames are not encrypted records.
- The server encrypts each outgoing packet per encrypted client, so plaintext
  broadcasts remain zero-copy for legacy clients but encrypted clients add one
  ChaCha20-Poly1305 pass per packet.

### Client behavior and fallback

- The browser only uses `/ws?e=1&v=2` when **Encrypt stream** is on, `/health`
  advertises `e2e: true`, and `/crypto.js` loaded. Otherwise it uses the
  existing plaintext URL and protocol.
- `hello` still advertises `width`/`height`/`monitor` plus `mode`, `monitors`
  and `native_touch`; `display` broadcasts and `display`/`touch` requests are
  encrypted records like any other control message, and `v=2` still advertises
  band-frame support on encrypted connections.
- A stale QR secret fails with `bad_credential` and the client clears it and
  retries with the typed-code Argon2id mode. A rejected trusted-device key id
  clears the stored device token and falls back to the pairing code. Wrong PIN
  codes return to the Connect sheet. `rate_limited` retries after a short pause.
- Trust/untrust work identically inside the encrypted transport: the PC stores
  only the SHA-256 device hash, and later encrypted reconnects use `device`
  mode instead of putting `?d=<token>` in a URL.

## WebSocket handshake and capabilities (legacy plaintext)

1. The client connects to `/ws?k=<code>`, or `/ws?d=<device-token>` when
   this browser is a trusted device. The updated PWA adds `&v=2`. On the
   encrypted path the equivalent capability URL is `/ws?e=1&v=2`.
2. The server subscribes the connection to the stream broadcast, registers the
   client (waking capture/encoder from idle sleep and requesting a fresh full
   frame), and sends a JSON text `hello` (encrypted as a binary record when
   the encrypted transport is active):
   ```json
   { "type": "hello", "version": "0.1.0", "protocol": 1,
     "width": 1920, "height": 1080, "monitor": 0, "mode": "single",
     "monitors": [
       { "index": 0, "label": "Display 1", "width": 1920, "height": 1080, "primary": true }
     ],
     "native_touch": true }
   ```
   `protocol` is the control-message version (currently `1`). `width`/`height`
   are the configured stream dimensions for the active canvas and preset;
   `mode` is `single` or `side_by_side`, and `monitor` is the selected display
   index in `single` mode (the last selected monitor while side by side).
   `monitors` lists every enumerated display with its physical pixel size,
   primary flag and UI label. `native_touch` is `true` only when the PC input
   backend can inject native multi-touch contacts (Windows). Older servers omit
   the new fields; the PWA treats a missing `native_touch` as `false` and
   missing `mode`/`monitors` as a single unnamed display.
3. **Frame bands (`v=2`):** when the query parameter `v` parses to `>= 2`, the
   client advertises that it understands **Band** full frames (packet type 3).
   The server emits band frames only while **every** connected client advertised
   `v >= 2`. If any client is legacy (no `v` or `v < 2`), the server keeps
   sending single-JPEG Full frames (type 1), which both v2 and legacy clients
   understand. A v2 client must therefore keep handling types 1 and 2.
4. The first packet forwarded to a new connection is always a complete-frame
   boundary: a Full packet, or band 0 of a Band frame. Tiles are dropped until
   then.

## Server → client binary packets

Each WebSocket binary message contains exactly one packet (header + one JPEG),
or one encrypted record wrapping such a packet on `e=1` connections.
A complete frame is either one Full packet or `band_count` Band packets sharing
the same `frame_seq`, sent in ascending `band_index` order.

### Type 1 — Full frame

```
offset  size  field
0       1     type = 1
1       4     seq (u32, frame sequence)
5       2     width (u16)
7       2     height (u16)
9       2     tile_size (u16, usually 128)
11      1     quality (u8, 1..100)
12      4     jpeg_len (u32)
16      N     JPEG bytes (starts FF D8, ends FF D9)
```

Header length: **16 bytes**. The JPEG covers the whole `width × height` frame.

### Type 2 — Tile update

```
offset  size  field
0       1     type = 2
1       4     seq (u32, tile sequence)
5       2     tile_index (u16, row-major index in the stream tile grid)
7       2     x (u16)
9       2     y (u16)
11      2     w (u16)
13      2     h (u16)
15      4     jpeg_len (u32)
19      N     JPEG bytes
```

Header length: **19 bytes**. Coordinates are in stream pixels. Tiles are sent
in pointer-priority order (hot tiles around the Apple Pencil and/or the real PC
mouse cursor first, then background tiles within the preset byte budget). A
full frame must have been received before tiles are meaningful.

### Type 3 — Full-frame band (v2 clients)

```
offset  size  field
0       1     type = 3
1       4     frame_seq (u32, shared by all bands of one frame)
5       2     band_index (u16, 0..band_count-1)
7       2     band_count (u16, normally 4)
9       2     width (u16, full frame width)
11      2     height (u16, full frame height)
13      2     tile_size (u16)
15      1     quality (u8)
16      2     y (u16, top of this band in frame pixels)
18      2     band_h (u16, height of this band)
20      4     jpeg_len (u32)
24      N     JPEG bytes (width × band_h)
```

Header length: **24 bytes**. The client draws each band at
`(0, y, width, band_h)`; `band_index == 0` marks a new complete frame (it sets
the canvas size, quality, sequence counters and zoom/pan reset when dimensions
change). The bands of a frame tile `[0, height)` without gaps or overlap.
The browser client parses a packet header synchronously, starts its JPEG decode
immediately, and allows up to four decodes in flight. Decoded bitmaps are
committed (and closed) strictly in packet arrival order, so bands and tiles can
decode concurrently without an older packet painting over a newer one.

Malformed packets (unknown type, truncated header, wrong JPEG length, `band_count == 0`,
`band_index >= band_count`) are ignored by the parser.

### Sequence numbers and lag recovery

- `seq`/`frame_seq` are 32-bit non-zero counters (wrap skips 0).
- The server broadcast ring holds a small number of recent packets. If a client
  falls behind, the server's receiver reports a lag: the connection's stale
  backlog is drained, the server requests a fresh forced keyframe from the
  encoder, ignores non-frame-boundary packets (`is_frame_start == false`), and
  resumes forwarding at the next Full packet or band 0.
- Every connection has an independent incoming-message reader task and outgoing
  stream writer task. A congested or slow video send can therefore only delay
  control replies queued behind it, never pointer input processing; the reader
  injects each pointer sample immediately and wakes the capture thread.

## Client → server JSON messages

On plaintext connections these are WebSocket text frames; on `e=1`
connections they are UTF-8 JSON inside binary record plaintexts.

Pointer input:

```json
{ "type": "pointer", "action": "down|move|up|hover|cancel",
  "x": 0.0, "y": 0.0, "button": "left|right|middle",
  "pressure": 0.0, "pointer": "pen|mouse|touch", "seq": 1 }
```

`x`/`y` are normalized (`0..1`) across the active stream canvas and are
clamped. In `single` mode the whole stream maps to the selected monitor; in
`side_by_side` mode the server maps the point through the panel whose stream
rectangle contains it (points on the black padding below a shorter display clamp
into that display's physical bounds) and then to the platform's absolute mouse
coordinates. Pen and cursor focus tracking stays normalized over the composite
canvas. `button`, `pressure`, `pointer` and `seq` are optional; unknown or
malformed JSON is ignored. Any `down` while another button is held releases the
old button first, and disconnecting a client releases a button it owns. `hover`
never moves a pointer during an active press. After handling a pointer message
the server immediately wakes the capture thread; while pointer samples are fresh
(pen sample ≤24 ms old, or real OS cursor movement ≤32 ms old) capture uses a
4 ms minimum spacing, then backs off to the preset cadence. While a client is
connected the capture thread also polls the real OS cursor every 8 ms so mouse
motion on a static screen wakes capture immediately.

Native touch (Windows; clients only when `hello.native_touch` is `true`):

```json
{ "type": "touch", "action": "down|move|up|cancel",
  "points": [ { "id": 1, "x": 0.25, "y": 0.75, "pressure": 0.6 } ] }
```

Used by Remote mode when the PC advertises native touch. `points` is the full
snapshot of contacts involved in that action: `down` carries the newly added
contact(s) (plus any continuing ones), `move` carries every active contact,
and `up`/`cancel` carry the ending and any remaining contacts. An empty
`points` array is accepted only for `cancel`, which lifts all contacts owned by
the client. `id` is a client-chosen contact id (`u32`); `x`/`y` are normalized
over the stream canvas and map through the side-by-side panel geometry to
physical desktop pixels; `pressure` (optional, default `0.5`) is clamped to
`0..1`. At most 10 contacts are tracked; extra points are ignored. The server
allocates backend contact slots (0..9), sends one complete
`MouseSink::send_touch` frame per message (every active contact present, ending
contacts marked `Up`/`Cancel`), and uses the first point to update the pen
focus and wake capture. While input is paused, on client disconnect and on a
display/mode change the server lifts all active contacts with a synthetic
up/cancel frame. Touch honours the same pause switch as other input and never
injects mouse or wheel events. Backends without native touch
(`native_touch: false`, e.g. Linux XTest) are not sent `touch` messages by the
PWA, which keeps mouse/wheel fallback gestures instead.

Display selection:

```json
{ "type": "display", "mode": "single", "monitor": 1 }
{ "type": "display", "mode": "side_by_side" }
```

`display` is accepted from any authenticated connection and changes the
server-global display selection shared by all clients. `mode` is optional and
accepts `single` or `side_by_side`; `monitor` is a zero-based display index
(ignored in `side_by_side`, and selecting a valid monitor together with
`single` or no mode leaves side-by-side mode). Unknown mode strings or
out-of-range monitor indices are ignored without changing state or waking
capture. A real change releases held mouse buttons and touch contacts, resets
cursor-focus history, requests a fresh full frame, and broadcasts the new state
to every client (including the sender):

```json
{ "type": "display", "mode": "side_by_side", "monitor": 0,
  "width": 1920, "height": 720,
  "monitors": [ { "index": 0, "label": "Display 1", "width": 1920, "height": 1080, "primary": true },
                { "index": 1, "label": "Display 2", "width": 1280, "height": 720, "primary": false } ] }
```

`width`/`height` are the new stream dimensions (the composite fits the same
preset/1080p box as a single monitor; the example is 1920×1080 + 1280×720 at
the Balanced preset). Side-by-side layout sorts displays by physical desktop
`(x, y, index)` left to right, top-aligns them, uses width = sum of panel
widths and height = max panel height, and fills the area below shorter displays
with opaque black. The next complete frame carries the new canvas dimensions;
the browser resets zoom/pan when dimensions change.

Remote-control keyboard (used by Remote mode; works over plaintext and `e=1`):

```json
{ "type": "key", "key": "Enter", "code": "Enter", "modifiers": ["ctrl"] }
{ "type": "key", "key": "c", "code": "KeyC", "modifiers": ["ctrl", "shift"] }
{ "type": "text", "text": "hello" }
```

- `key` is required (max 32 bytes): a logical key name such as `Enter`,
  `Backspace`, `Tab`, `Escape`, `Delete`, `ArrowLeft`/`ArrowUp`/`ArrowRight`/`ArrowDown`,
  `Home`, `End`, `PageUp`, `PageDown`, `F1`–`F24`, or a single character.
  `code` is an optional physical `KeyboardEvent.code` (for example `KeyC` or
  `Digit1`); when present it is preferred so shortcuts follow the physical key
  and applied modifiers. `modifiers` is an optional array of `ctrl`, `alt`,
  `shift`, `meta` (unknown entries ignored). Each message is one tap/shortcut:
  modifiers are pressed around the key and released, never left held. Empty or
  oversized fields are ignored. At most 1024 characters of one `text` message are
  injected; `\n`/`\r` become Enter and `\t` becomes Tab.
- Keyboard, text and scroll messages are accepted on authenticated connections
  and ignored while input is paused on the PC. They wake capture after handling.

Mouse wheel scroll (whole notches; positive `dy` scrolls up, positive `dx`
scrolls right; omitted axes default to zero):

```json
{ "type": "scroll", "dx": 0, "dy": -1 }
```

The server clamps each axis to ±20 notches per message. Windows injects
`MOUSEEVENTF_WHEEL`/`MOUSEEVENTF_HWHEEL` (120 units per notch); Linux XTest
clicks buttons 4/5 (up/down) and 6/7 (left/right). The PWA uses this message for
the fallback Scroll tool and two-finger scroll when `native_touch` is `false`.


Application ping:

```json
{ "type": "ping", "t": 1.5 }
```

The client sends this roughly every 2 s. The server replies:

```json
{ "type": "pong", "t": 1.5, "input": true, "server_ms": 123456 }
```

`t` is echoed for RTT measurement; `input` reports whether mouse injection is
armed; `server_ms` is the server's monotonic millisecond clock.

## Trusted devices

A browser can ask the PC to remember it so future connections skip the pairing
code. Requests are accepted on any authenticated WebSocket connection:

```json
{ "type": "trust", "name": "iPad Safari" }
```

The server generates a 256-bit random device token, stores only its SHA-256
hash (with the sanitized name, id and timestamps) in
`<config-dir>/trusted-devices.json`, and replies once with the plaintext token:

```json
{ "type": "trusted", "id": "…", "token": "64-hex-chars", "name": "iPad Safari" }
```

The browser keeps the token in `localStorage`. On the plaintext transport it
connects with `/ws?d=<token>&v=2` instead of `k=`; on the encrypted transport
it derives `kid`/`PSK` from the token as described above and never places the
token in a URL. If a connection authenticated with a device token asks to trust
again, its old record is revoked first. Trust and untrust replies include
`{"type":"trust_error","message":"…"}` on failure (for example, if the store
cannot be written).

To forget a device:

```json
{ "type": "untrust", "token": "64-hex-chars" }
```

The server removes the matching record and replies
`{"type":"untrusted","revoked":true}` (or `false` if it was already gone).
Omitting `token` revokes the device tied to the current connection, if any
(including an encrypted `device`-mode connection).
The PC UI's **Forget all** clears the store; a revoked token then gets HTTP 401
on the next plaintext upgrade or `bad_credential` on the encrypted transport,
and the client falls back to the pairing code.
Trusted devices are independent of the pairing code: `PENCILBRIDGE_TOKEN` can
change without re-trusting a device, and clearing the trusted list does not
change the pairing code. Because encrypted device mode derives its PSK from
the stored hash, keep `<config-dir>/trusted-devices.json` private; treat it as
a verifier file.

## WebSocket keepalive

The server sends a WebSocket protocol-level **Ping** every 10 s
(`WS_PING_INTERVAL_MS`) using empty payloads. Browsers answer with Pong
automatically. Any text/binary/ping/pong/control frame counts as activity; a
connection silent for 3 ping intervals (at least 30 s) receives a Close and its
client slot and held input are released. Liveness timestamps are updated by the
reader task; the writer checks the age on each heartbeat tick. On encrypted connections, control
frames are not encrypted records, but valid decrypted messages refresh the same
activity timer. A client that vanishes without closing therefore cannot keep the
PC's capture/encoder pipeline awake.

## Stream presets and geometry

The stream is always clamped inside **1920×1080**, never upscaled, with even
side lengths:

| Preset | Size cap | Complete-frame quality | Hot tile / background quality | Chroma |
| --- | --- | --- | --- | --- |
| Saver | 1024×576 | 82 | 92 / 84 | 4:2:0 |
| Balanced | 1440×810 | 88 | 93 / 88 | 4:4:4 |
| Crisp | 1920×1080 | 92 | 96 / 92 | 4:4:4 |

Complete frames are paced to at most ~33 fps (30 ms minimum interval). Tile
updates are input-woken: fresh pointer samples (pen ≤24 ms old or real cursor
motion ≤32 ms old) use a 4 ms minimum capture spacing (~250 fps cap; a 120 Hz
Pencil naturally drives ~120 captures/s), then capture backs off to the preset
idle cadence while background bytes stay within the per-preset budget. With a
client connected the capture thread polls the real OS cursor every 8 ms (read
only) so mouse movement on a static screen triggers an immediate capture. Hot
tiles are scored against the pen segment and the cursor segment (both
extrapolated 60 ms ahead) simultaneously; background ordering uses the nearest
active focus.

`tile_size` is 128 px. A monitor larger than the
preset box (including 4K or 1440p displays) is downscaled to fit with Lanczos3;
tile updates on downscaled streams resize only the dirty destination tiles from
source crops, which produces the same pixels as a full-frame resize (covered by
a unit test). A 16:10 display at 1080p height becomes 1728×1080. In side-by-side
mode the top-aligned composite (sum of display widths × max display height) is
the source canvas and is fitted by the same rules, so e.g. two 1920×1080
displays in the 1440×810 Balanced preset stream as 1440×405.

## Compatibility notes

- Keep types 1 and 2 stable; add new packet types only with explicit capability
  negotiation (like `v=2` for type 3) and update this document plus
  `src/protocol.rs` tests.
- Keep `/ws?k=` and `/ws?d=` plaintext behavior and packet types 1/2 for
  cached or toggled-off clients. The encrypted transport is additive under
  `e=1`; older servers omit `e2e` from `/health`, so the new PWA silently
  uses the plaintext path instead of attempting encryption.
- The browser crypto bundle (`web/crypto.js`) is pure JS and must keep working
  without `crypto.subtle`; plain-HTTP pages are not a secure context on iPad.
- Cached PWAs from before band support omit `v` and continue to receive Full
  frames.
- `scripts/smoke.mjs` exercises the legacy Full-frame path and, when
  `/health` advertises `e2e`, an encrypted PIN handshake with ping/pong.
- Older cached PWA clients do not know `trust`/`untrust` messages; the server
  ignores unknown JSON from them, and they continue to authenticate with `k=`.
  The `trusted` reply token is only sent after an explicit `trust` request.
- Keep KDF parameters, labels, transcript construction, record framing and
  nonce counters in sync between `src/crypto.rs` and
  `scripts/crypto/src.js`; `scripts/crypto/e2e.mjs` and the Rust interop test
  catch drift.
