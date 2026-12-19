# PencilBridge wire protocol

This document describes the HTTP endpoints, WebSocket upgrade parameters, JSON
control messages and binary stream packets exchanged between the PC companion
and the embedded browser client. All integers are **little-endian**.

The server is the source of truth; `src/protocol.rs` contains the packet
encoders/parsers and round-trip tests, and `web/app.js` is the reference client.

## HTTP endpoints

| Path | Content |
| --- | --- |
| `/`, `/index.html` | Embedded PWA shell (no-store). |
| `/app.js`, `/style.css` | Embedded client script and styles (no-store). |
| `/manifest.webmanifest` | PWA manifest. |
| `/icon-180.png`, `/apple-touch-icon*.png`, `/icon-192.png`, `/icon-512.png`, `/icon-maskable-512.png`, `/icon-32.png`, `/favicon.ico` | Icons (cached 1 day). |
| `/health` | Unauthenticated JSON health snapshot (see below). |
| `/ca.cer`, `/ca.crt` | Built-in local CA certificate (DER/PEM) when HTTPS runs with a generated CA; 404 otherwise. Unauthenticated so an iPad can install the CA before trusting HTTPS. |
| `/ws?k=<pairing-code>[&v=2]` | WebSocket stream + input + control with the pairing code. Returns HTTP 401 when the code or trusted-device token is wrong. |
| `/ws?d=<device-token>[&v=2]` | Same WebSocket authenticated with a trusted-device token issued by a `trust` request. |

`/health` response fields: `ok`, `name`, `version`, `protocol`, `stream: { width, height }`, `live`, `sleeping`.

Security note: HTTPS is optional (`PENCILBRIDGE_HTTPS=1` or custom PEM
cert/key); the same router is served on both listeners. Pairing codes are six
letters (no digits). Static assets, `/health` and the CA download endpoints are
unauthenticated; the WebSocket requires a pairing code or trusted-device token.
The server is intended for a trusted LAN and has no rate limiting.

## WebSocket handshake and capabilities

1. The client connects to `/ws?k=<code>`, or `/ws?d=<device-token>` when
   this browser is a trusted device. The updated PWA adds `&v=2`.
2. The server subscribes the connection to the stream broadcast, registers the
   client (waking capture/encoder from idle sleep and requesting a fresh full
   frame), and sends a JSON text `hello`:
   ```json
   { "type": "hello", "version": "0.1.0", "protocol": 1,
     "width": 1920, "height": 1080, "monitor": 0 }
   ```
   `protocol` is the control-message version (currently `1`). `width`/`height`
   are the configured stream dimensions for the selected monitor and preset.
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

Each WebSocket binary message contains exactly one packet (header + one JPEG).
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
in pen-priority order (hot tiles around the Apple Pencil first, then background
tiles within the preset byte budget). A full frame must have been received
before tiles are meaningful.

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

Malformed packets (unknown type, truncated header, wrong JPEG length, `band_count == 0`,
`band_index >= band_count`) are ignored by the parser.

### Sequence numbers and lag recovery

- `seq`/`frame_seq` are 32-bit non-zero counters (wrap skips 0).
- The server broadcast ring holds a small number of recent packets. If a client
  falls behind, the server's receiver reports a lag: the connection's stale
  backlog is drained, the server requests a fresh forced keyframe from the
  encoder, ignores non-frame-boundary packets (`is_frame_start == false`), and
  resumes forwarding at the next Full packet or band 0.

## Client → server JSON text messages

Pointer input:

```json
{ "type": "pointer", "action": "down|move|up|hover|cancel",
  "x": 0.0, "y": 0.0, "button": "left|right|middle",
  "pressure": 0.0, "pointer": "pen|mouse|touch", "seq": 1 }
```

`x`/`y` are normalized (`0..1`) across the selected monitor and are clamped;
the server maps them to that monitor's pixel rectangle and to the platform's
absolute mouse coordinates. `button`, `pressure`, `pointer` and `seq` are
optional; unknown or malformed JSON is ignored. Any `down` while another button
is held releases the old button first, and disconnecting a client releases a
button it owns. `hover` never moves a pointer during an active press.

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

The browser keeps the token in `localStorage` and connects with
`/ws?d=<token>&v=2` instead of `k=`. If a connection authenticated with a
device token asks to trust again, its old record is revoked first. Trust and
untrust replies include `{"type":"trust_error","message":"…"}` on failure
(for example, if the store cannot be written).

To forget a device:

```json
{ "type": "untrust", "token": "64-hex-chars" }
```

The server removes the matching record and replies
`{"type":"untrusted","revoked":true}` (or `false` if it was already gone).
Omitting `token` revokes the device tied to the current connection, if any.
The PC UI's **Forget all** clears the store; a revoked token then gets HTTP 401
on the next WebSocket upgrade, and the client falls back to the pairing code.
Trusted devices are independent of the pairing code: `PENCILBRIDGE_TOKEN` can
change without re-trusting a device, and clearing the trusted list does not
change the pairing code.

## WebSocket keepalive

The server sends a WebSocket protocol-level **Ping** every 10 s
(`WS_PING_INTERVAL_MS`) using empty payloads. Browsers answer with Pong
automatically. Any text/binary/ping/pong/control frame counts as activity; a
connection silent for 3 ping intervals (at least 30 s) receives a Close and its
client slot and held input are released. A client that vanishes without closing
therefore cannot keep the PC's capture/encoder pipeline awake.

## Stream presets and geometry

The stream is always clamped inside **1920×1080**, never upscaled, with even
side lengths:

| Preset | Size cap | Complete-frame quality | Hot tile / background quality | Chroma |
| --- | --- | --- | --- | --- |
| Saver | 1024×576 | 82 | 92 / 84 | 4:2:0 |
| Balanced | 1440×810 | 88 | 93 / 88 | 4:4:4 |
| Crisp | 1920×1080 | 92 | 96 / 92 | 4:4:4 |

Complete frames are paced to at most ~33 fps; tile updates keep the 60 fps pen
cadence (Saver 30 fps tiles). `tile_size` is 128 px. A monitor larger than the
preset box (including 4K or 1440p displays) is downscaled to fit; a 16:10
display at 1080p height becomes 1728×1080.

## Compatibility notes

- Keep types 1 and 2 stable; add new packet types only with explicit capability
  negotiation (like `v=2` for type 3) and update this document plus
  `src/protocol.rs` tests.
- Cached PWAs from before band support omit `v` and continue to receive Full
  frames.
- `scripts/smoke.mjs` intentionally connects without `v=2` and verifies the
  legacy Full-frame path.
- Older cached PWA clients do not know `trust`/`untrust` messages; the server
  ignores unknown JSON from them, and they continue to authenticate with `k=`.
  The `trusted` reply token is only sent after an explicit `trust` request.
