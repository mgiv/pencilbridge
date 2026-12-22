//! Wire protocol shared by the PC server and the browser client.
//!
//! Server -> client stream messages are binary WebSocket frames.
//! Client -> server input and the small control replies are JSON text frames.

use serde::Deserialize;

use crate::monitors::{DisplayMode, MonitorInfo};

/// Binary packet type for a complete screen frame (JPEG).
pub const PACKET_FULL: u8 = 1;
/// Binary packet type for one dirty tile (JPEG).
pub const PACKET_TILE: u8 = 2;
/// Binary packet type for one horizontal band of a complete frame (JPEG).
/// Sent to clients that advertise band support (v=2 on /ws?k, /ws?d or /ws?e=1); four bands
/// are encoded in parallel and composited in order by the iPad client.
pub const PACKET_BAND: u8 = 3;

/// Full frame header: type(1) seq(4) width(2) height(2) tile_size(2) quality(1) jpeg_len(4).
pub const FULL_HEADER_LEN: usize = 16;
/// Tile header: type(1) seq(4) index(2) x(2) y(2) w(2) h(2) jpeg_len(4).
pub const TILE_HEADER_LEN: usize = 19;
/// Band header: type(1) frame_seq(4) band_index(2) band_count(2) width(2) height(2)
/// tile_size(2) quality(1) y(2) band_h(2) jpeg_len(4).
pub const BAND_HEADER_LEN: usize = 24;

/// Build a complete-screen packet.
///
/// Layout (little-endian):
/// [1][seq u32][width u16][height u16][tile_size u16][quality u8][jpeg_len u32][jpeg...]
pub fn encode_full_packet(
    seq: u32,
    width: u16,
    height: u16,
    tile_size: u16,
    quality: u8,
    jpeg: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(FULL_HEADER_LEN + jpeg.len());
    out.push(PACKET_FULL);
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(&width.to_le_bytes());
    out.extend_from_slice(&height.to_le_bytes());
    out.extend_from_slice(&tile_size.to_le_bytes());
    out.push(quality);
    out.extend_from_slice(&(jpeg.len() as u32).to_le_bytes());
    out.extend_from_slice(jpeg);
    out
}

/// Build a tile packet.
///
/// Layout (little-endian):
/// [2][seq u32][index u16][x u16][y u16][w u16][h u16][jpeg_len u32][jpeg...]
pub fn encode_tile_packet(
    seq: u32,
    index: u16,
    x: u16,
    y: u16,
    w: u16,
    h: u16,
    jpeg: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(TILE_HEADER_LEN + jpeg.len());
    out.push(PACKET_TILE);
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(&index.to_le_bytes());
    out.extend_from_slice(&x.to_le_bytes());
    out.extend_from_slice(&y.to_le_bytes());
    out.extend_from_slice(&w.to_le_bytes());
    out.extend_from_slice(&h.to_le_bytes());
    out.extend_from_slice(&(jpeg.len() as u32).to_le_bytes());
    out.extend_from_slice(jpeg);
    out
}

/// Build one horizontal band of a complete frame.
///
/// Layout (little-endian):
/// [3][frame_seq u32][band_index u16][band_count u16][width u16][height u16]
/// [tile_size u16][quality u8][y u16][band_h u16][jpeg_len u32][jpeg...]
#[allow(clippy::too_many_arguments)]
pub fn encode_band_packet(
    frame_seq: u32,
    band_index: u16,
    band_count: u16,
    width: u16,
    height: u16,
    tile_size: u16,
    quality: u8,
    y: u16,
    band_h: u16,
    jpeg: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(BAND_HEADER_LEN + jpeg.len());
    out.push(PACKET_BAND);
    out.extend_from_slice(&frame_seq.to_le_bytes());
    out.extend_from_slice(&band_index.to_le_bytes());
    out.extend_from_slice(&band_count.to_le_bytes());
    out.extend_from_slice(&width.to_le_bytes());
    out.extend_from_slice(&height.to_le_bytes());
    out.extend_from_slice(&tile_size.to_le_bytes());
    out.push(quality);
    out.extend_from_slice(&y.to_le_bytes());
    out.extend_from_slice(&band_h.to_le_bytes());
    out.extend_from_slice(&(jpeg.len() as u32).to_le_bytes());
    out.extend_from_slice(jpeg);
    out
}

/// A borrowed view of a stream packet.
#[derive(Debug, PartialEq, Eq)]
pub enum PacketView<'a> {
    Full {
        seq: u32,
        width: u16,
        height: u16,
        tile_size: u16,
        quality: u8,
        jpeg: &'a [u8],
    },
    Tile {
        seq: u32,
        index: u16,
        x: u16,
        y: u16,
        w: u16,
        h: u16,
        jpeg: &'a [u8],
    },
    Band {
        seq: u32,
        index: u16,
        count: u16,
        width: u16,
        height: u16,
        tile_size: u16,
        quality: u8,
        y: u16,
        band_h: u16,
        jpeg: &'a [u8],
    },
}

fn u32_at(buf: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(buf.get(at..at + 4)?.try_into().ok()?))
}

fn u16_at(buf: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(buf.get(at..at + 2)?.try_into().ok()?))
}

/// Parse and validate a stream packet.
pub fn parse_packet(buf: &[u8]) -> Option<PacketView<'_>> {
    match *buf.first()? {
        PACKET_FULL => {
            if buf.len() < FULL_HEADER_LEN {
                return None;
            }
            let len = u32_at(buf, 12)? as usize;
            let start = FULL_HEADER_LEN;
            let end = start.checked_add(len)?;
            if end != buf.len() {
                return None;
            }
            Some(PacketView::Full {
                seq: u32_at(buf, 1)?,
                width: u16_at(buf, 5)?,
                height: u16_at(buf, 7)?,
                tile_size: u16_at(buf, 9)?,
                quality: buf[11],
                jpeg: buf.get(start..end)?,
            })
        }
        PACKET_TILE => {
            if buf.len() < TILE_HEADER_LEN {
                return None;
            }
            let len = u32_at(buf, 15)? as usize;
            let start = TILE_HEADER_LEN;
            let end = start.checked_add(len)?;
            if end != buf.len() {
                return None;
            }
            Some(PacketView::Tile {
                seq: u32_at(buf, 1)?,
                index: u16_at(buf, 5)?,
                x: u16_at(buf, 7)?,
                y: u16_at(buf, 9)?,
                w: u16_at(buf, 11)?,
                h: u16_at(buf, 13)?,
                jpeg: buf.get(start..end)?,
            })
        }
        PACKET_BAND => {
            if buf.len() < BAND_HEADER_LEN {
                return None;
            }
            let len = u32_at(buf, 20)? as usize;
            let start = BAND_HEADER_LEN;
            let end = start.checked_add(len)?;
            if end != buf.len() {
                return None;
            }
            let index = u16_at(buf, 5)?;
            let count = u16_at(buf, 7)?;
            if count == 0 || index >= count {
                return None;
            }
            Some(PacketView::Band {
                seq: u32_at(buf, 1)?,
                index,
                count,
                width: u16_at(buf, 9)?,
                height: u16_at(buf, 11)?,
                tile_size: u16_at(buf, 13)?,
                quality: buf[15],
                y: u16_at(buf, 16)?,
                band_h: u16_at(buf, 18)?,
                jpeg: buf.get(start..end)?,
            })
        }
        _ => None,
    }
}

/// JSON text messages sent by the browser client over the WebSocket.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ClientMessage {
    /// A pen, mouse or finger pointer sample. Coordinates are normalized 0..1
    /// across the target display.
    Pointer {
        /// down, move, up, hover or cancel.
        action: String,
        x: f32,
        y: f32,
        #[serde(default)]
        button: Option<String>,
        #[serde(default)]
        pressure: Option<f32>,
        #[serde(default)]
        pointer: Option<String>,
        #[serde(default)]
        seq: Option<u64>,
    },
    /// Remote-control keyboard key tap or shortcut. `key` is the logical key
    /// name (e.g. `Enter`, `ArrowLeft`, `c`), `code` the optional physical
    /// `KeyboardEvent.code` (e.g. `KeyC`), and `modifiers` a list of
    /// `ctrl`/`alt`/`shift`/`meta` flags active for this key.
    Key {
        key: String,
        #[serde(default)]
        code: Option<String>,
        #[serde(default)]
        modifiers: Vec<String>,
    },
    /// Literal Unicode text typed from the remote keyboard.
    Text { text: String },
    /// Mouse wheel scroll in whole notches: positive `dy` scrolls up, positive
    /// `dx` scrolls right. Missing axes default to zero.
    Scroll {
        #[serde(default)]
        dx: Option<i32>,
        #[serde(default)]
        dy: Option<i32>,
    },
    /// Native touch contacts from Remote mode on a touch-capable backend.
    /// `action` is down/move/up/cancel; coordinates are normalized over the
    /// stream canvas and points carry browser contact ids plus pressure.
    Touch {
        action: String,
        #[serde(default)]
        points: Vec<TouchPointMessage>,
    },
    /// Change the streamed display layout from the tablet: pick one monitor or
    /// switch to side-by-side mode. Omitted fields leave that aspect unchanged.
    Display {
        #[serde(default)]
        mode: Option<String>,
        #[serde(default)]
        monitor: Option<usize>,
    },
    /// Application-level ping; echoed back with a pong.
    Ping { t: f64 },
    /// Ask the PC to remember this browser as a trusted device. The reply is
    /// a trusted message carrying a one-time device token the browser stores.
    Trust {
        #[serde(default)]
        name: Option<String>,
    },
    /// Forget a trusted device token (sent by the tablet when disabling trust).
    Untrust {
        #[serde(default)]
        token: Option<String>,
    },
}

/// One contact in a `touch` client message.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct TouchPointMessage {
    pub id: u32,
    pub x: f32,
    pub y: f32,
    #[serde(default)]
    pub pressure: Option<f32>,
}

fn monitors_info_json(monitors: &[MonitorInfo]) -> Vec<serde_json::Value> {
    monitors
        .iter()
        .map(|m| {
            serde_json::json!({
                "index": m.index,
                "label": format!("Display {}", m.index + 1),
                "width": m.width,
                "height": m.height,
                "primary": m.primary,
            })
        })
        .collect()
}

/// Server control replies (JSON text frames).
pub fn hello_json(
    version: &str,
    width: u32,
    height: u32,
    monitor: usize,
    mode: DisplayMode,
    monitors: &[MonitorInfo],
    native_touch: bool,
) -> String {
    serde_json::json!({
        "type": "hello",
        "version": version,
        "protocol": 1,
        "width": width,
        "height": height,
        "monitor": monitor,
        "mode": mode.as_str(),
        "monitors": monitors_info_json(monitors),
        "native_touch": native_touch,
    })
    .to_string()
}

/// Broadcast the current display mode, selected monitor, stream geometry and
/// available monitors to every connected browser.
pub fn display_state_json(
    width: u32,
    height: u32,
    monitor: usize,
    mode: DisplayMode,
    monitors: &[MonitorInfo],
) -> String {
    serde_json::json!({
        "type": "display",
        "mode": mode.as_str(),
        "monitor": monitor,
        "width": width,
        "height": height,
        "monitors": monitors_info_json(monitors),
    })
    .to_string()
}

pub fn trusted_json(id: &str, token: &str, name: &str) -> String {
    serde_json::json!({
        "type": "trusted",
        "id": id,
        "token": token,
        "name": name,
    })
    .to_string()
}

pub fn untrusted_json(revoked: bool) -> String {
    serde_json::json!({
        "type": "untrusted",
        "revoked": revoked,
    })
    .to_string()
}

pub fn trust_error_json(message: &str) -> String {
    serde_json::json!({
        "type": "trust_error",
        "message": message,
    })
    .to_string()
}

pub fn pong_json(t: f64, input_enabled: bool, server_ms: u64) -> String {
    serde_json::json!({
        "type": "pong",
        "t": t,
        "input": input_enabled,
        "server_ms": server_ms,
    })
    .to_string()
}

/// Encrypted-transport handshake offer (plaintext text frame).
pub fn crypto_hello_json(
    sid: &str,
    eph: &str,
    salt: &str,
    argon2_m: u32,
    argon2_t: u32,
    argon2_p: u32,
) -> String {
    serde_json::json!({
        "type": "crypto_hello",
        "v": 1,
        "sid": sid,
        "eph": eph,
        "salt": salt,
        "kdf": { "m": argon2_m, "t": argon2_t, "p": argon2_p },
    })
    .to_string()
}

/// Server key-confirmation reply (plaintext text frame, sent before switching
/// to encrypted binary records).
pub fn crypto_ready_json(proof: &str) -> String {
    serde_json::json!({
        "type": "crypto_ready",
        "v": 1,
        "proof": proof,
    })
    .to_string()
}

pub fn crypto_error_json(code: &str, message: &str) -> String {
    serde_json::json!({
        "type": "crypto_error",
        "code": code,
        "message": message,
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_packet_roundtrips() {
        let jpeg = [0xFF, 0xD8, 1, 2, 3, 0xFF, 0xD9];
        let bytes = encode_full_packet(0x0102_0304, 1440, 810, 128, 61, &jpeg);
        assert_eq!(bytes.len(), FULL_HEADER_LEN + jpeg.len());
        assert_eq!(
            parse_packet(&bytes),
            Some(PacketView::Full {
                seq: 0x0102_0304,
                width: 1440,
                height: 810,
                tile_size: 128,
                quality: 61,
                jpeg: &jpeg,
            })
        );
    }

    #[test]
    fn tile_packet_roundtrips() {
        let jpeg = [1, 2, 3, 4];
        let bytes = encode_tile_packet(9, 42, 128, 256, 120, 96, &jpeg);
        assert_eq!(bytes.len(), TILE_HEADER_LEN + jpeg.len());
        assert_eq!(
            parse_packet(&bytes),
            Some(PacketView::Tile {
                seq: 9,
                index: 42,
                x: 128,
                y: 256,
                w: 120,
                h: 96,
                jpeg: &jpeg
            })
        );
    }

    #[test]
    fn band_packet_roundtrips() {
        let jpeg = [0xFF, 0xD8, 9, 8, 7, 0xFF, 0xD9];
        let bytes = encode_band_packet(77, 1, 4, 1920, 1080, 128, 92, 270, 270, &jpeg);
        assert_eq!(bytes.len(), BAND_HEADER_LEN + jpeg.len());
        assert_eq!(
            parse_packet(&bytes),
            Some(PacketView::Band {
                seq: 77,
                index: 1,
                count: 4,
                width: 1920,
                height: 1080,
                tile_size: 128,
                quality: 92,
                y: 270,
                band_h: 270,
                jpeg: &jpeg,
            })
        );
        let mut bad = encode_band_packet(1, 4, 4, 1920, 1080, 128, 92, 0, 270, &jpeg);
        assert_eq!(parse_packet(&bad), None);
        bad = encode_band_packet(1, 0, 4, 1920, 1080, 128, 92, 0, 270, &jpeg);
        bad.push(0);
        assert_eq!(parse_packet(&bad), None);
    }

    #[test]
    fn malformed_packets_are_rejected() {
        assert_eq!(parse_packet(&[]), None);
        assert_eq!(parse_packet(&[PACKET_FULL]), None);
        assert_eq!(parse_packet(&[9, 0, 0, 0]), None);
        let mut bytes = encode_tile_packet(1, 0, 0, 0, 16, 16, &[7; 10]);
        bytes.push(0);
        assert_eq!(parse_packet(&bytes), None);
        let mut bytes = encode_full_packet(1, 640, 480, 128, 60, &[7; 10]);
        bytes[12] = 0xFF;
        bytes[13] = 0xFF;
        assert_eq!(parse_packet(&bytes), None);
    }

    #[test]
    fn client_messages_parse() {
        let m: ClientMessage = serde_json::from_str(
            r#"{"type":"pointer","action":"down","x":0.5,"y":0.25,"button":"right","pressure":0.8,"pointer":"pen","seq":12}"#,
        )
        .unwrap();
        assert_eq!(
            m,
            ClientMessage::Pointer {
                action: "down".into(),
                x: 0.5,
                y: 0.25,
                button: Some("right".into()),
                pressure: Some(0.8),
                pointer: Some("pen".into()),
                seq: Some(12),
            }
        );
        let key: ClientMessage = serde_json::from_str(
            r#"{"type":"key","key":"c","code":"KeyC","modifiers":["ctrl","shift"]}"#,
        )
        .unwrap();
        assert_eq!(
            key,
            ClientMessage::Key {
                key: "c".into(),
                code: Some("KeyC".into()),
                modifiers: vec!["ctrl".into(), "shift".into()],
            }
        );
        let key_defaults: ClientMessage =
            serde_json::from_str(r#"{"type":"key","key":"Enter"}"#).unwrap();
        assert_eq!(
            key_defaults,
            ClientMessage::Key {
                key: "Enter".into(),
                code: None,
                modifiers: Vec::new(),
            }
        );
        let text: ClientMessage =
            serde_json::from_str(r#"{"type":"text","text":"hello"}"#).unwrap();
        assert_eq!(
            text,
            ClientMessage::Text {
                text: "hello".into()
            }
        );
        let scroll: ClientMessage = serde_json::from_str(r#"{"type":"scroll","dy":-2}"#).unwrap();
        assert_eq!(
            scroll,
            ClientMessage::Scroll {
                dx: None,
                dy: Some(-2)
            }
        );
        let touch: ClientMessage = serde_json::from_str(
            r#"{"type":"touch","action":"down","points":[{"id":3,"x":0.25,"y":0.75,"pressure":0.5}]}"#,
        )
        .unwrap();
        assert_eq!(
            touch,
            ClientMessage::Touch {
                action: "down".into(),
                points: vec![TouchPointMessage {
                    id: 3,
                    x: 0.25,
                    y: 0.75,
                    pressure: Some(0.5),
                }],
            }
        );
        let display: ClientMessage =
            serde_json::from_str(r#"{"type":"display","mode":"side_by_side"}"#).unwrap();
        assert_eq!(
            display,
            ClientMessage::Display {
                mode: Some("side_by_side".into()),
                monitor: None,
            }
        );
        let pick: ClientMessage =
            serde_json::from_str(r#"{"type":"display","monitor":1}"#).unwrap();
        assert_eq!(
            pick,
            ClientMessage::Display {
                mode: None,
                monitor: Some(1),
            }
        );
        let p: ClientMessage = serde_json::from_str(r#"{"type":"ping","t":1.5}"#).unwrap();
        assert_eq!(p, ClientMessage::Ping { t: 1.5 });
        let trust: ClientMessage =
            serde_json::from_str(r#"{"type":"trust","name":"iPad Safari"}"#).unwrap();
        assert_eq!(
            trust,
            ClientMessage::Trust {
                name: Some("iPad Safari".into())
            }
        );
        let untrust: ClientMessage =
            serde_json::from_str(r#"{"type":"untrust","token":"abcd"}"#).unwrap();
        assert_eq!(
            untrust,
            ClientMessage::Untrust {
                token: Some("abcd".into())
            }
        );
    }
}
