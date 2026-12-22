//! Embedded LAN web server: static iPad client, health endpoint and the
//! authenticated WebSocket carrying stream packets and input events.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{mpsc, watch};

use crate::app::{APP_NAME, APP_VERSION, AppShared, token_matches};
use crate::crypto::{
    ARGON2_M_COST, ARGON2_P_COST, ARGON2_T_COST, AuthMode, ClientAuth, RecordCipher,
    ServerHandshake,
};
use crate::input::{KeyInput, MouseButton, PointerAction, PointerKind, TouchAction, TouchPoint};
use crate::monitors::DisplayMode;
use crate::protocol::{
    ClientMessage, crypto_error_json, crypto_hello_json, crypto_ready_json, display_state_json,
    hello_json, pong_json, trust_error_json, trusted_json, untrusted_json,
};

const INDEX_HTML: &str = include_str!("../web/index.html");
const APP_JS: &str = include_str!("../web/app.js");
const CRYPTO_JS: &str = include_str!("../web/crypto.js");
const STYLE_CSS: &str = include_str!("../web/style.css");
const MANIFEST: &str = include_str!("../web/manifest.webmanifest");
const ICON_180: &[u8] = include_bytes!("../web/icon-180.png");
const ICON_192: &[u8] = include_bytes!("../web/icon-192.png");
const ICON_512: &[u8] = include_bytes!("../web/icon-512.png");
const ICON_MASKABLE_512: &[u8] = include_bytes!("../web/icon-maskable-512.png");
const ICON_32: &[u8] = include_bytes!("../web/icon-32.png");
const FAVICON: &[u8] = include_bytes!("../web/favicon.ico");

const NO_STORE: &str = "no-store, max-age=0";

async fn index() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, NO_STORE),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        INDEX_HTML,
    )
        .into_response()
}

async fn app_js() -> Response {
    (
        [
            (
                header::CONTENT_TYPE,
                "application/javascript; charset=utf-8",
            ),
            (header::CACHE_CONTROL, NO_STORE),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        APP_JS,
    )
        .into_response()
}

async fn crypto_js() -> Response {
    (
        [
            (
                header::CONTENT_TYPE,
                "application/javascript; charset=utf-8",
            ),
            (header::CACHE_CONTROL, NO_STORE),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        CRYPTO_JS,
    )
        .into_response()
}

async fn style_css() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (header::CACHE_CONTROL, NO_STORE),
        ],
        STYLE_CSS,
    )
        .into_response()
}

async fn manifest() -> Response {
    (
        [
            (
                header::CONTENT_TYPE,
                "application/manifest+json; charset=utf-8",
            ),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        MANIFEST,
    )
        .into_response()
}

fn image_response(content_type: &'static str, bytes: &'static [u8]) -> Response {
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        bytes,
    )
        .into_response()
}

async fn icon_180() -> Response {
    image_response("image/png", ICON_180)
}

async fn icon_192() -> Response {
    image_response("image/png", ICON_192)
}

async fn icon_512() -> Response {
    image_response("image/png", ICON_512)
}

async fn icon_maskable_512() -> Response {
    image_response("image/png", ICON_MASKABLE_512)
}

async fn icon_32() -> Response {
    image_response("image/png", ICON_32)
}

async fn favicon() -> Response {
    image_response("image/x-icon", FAVICON)
}

async fn health(State(shared): State<Arc<AppShared>>) -> Json<serde_json::Value> {
    let (sw, sh) = shared.stream_dimensions();
    Json(serde_json::json!({
        "ok": true,
        "name": APP_NAME,
        "version": APP_VERSION,
        "protocol": 1,
        "e2e": true,
        "e2e_protocol": crate::crypto::PROTOCOL_VERSION,
        "stream": { "width": sw, "height": sh },
        "live": shared.live,
        "sleeping": shared.is_sleeping(),
    }))
}

async fn ca_cer(State(shared): State<Arc<AppShared>>) -> Response {
    let Some(der) = shared.ca_cert_der.get() else {
        return (
            StatusCode::NOT_FOUND,
            "Local PencilBridge CA is not enabled (start with PENCILBRIDGE_HTTPS=1).",
        )
            .into_response();
    };
    (
        [
            (header::CONTENT_TYPE, "application/x-x509-ca-cert"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"pencilbridge-ca.cer\"",
            ),
            (header::CACHE_CONTROL, NO_STORE),
        ],
        der.clone(),
    )
        .into_response()
}

async fn ca_crt(State(shared): State<Arc<AppShared>>) -> Response {
    let Some(pem) = shared.ca_cert_pem.get() else {
        return (
            StatusCode::NOT_FOUND,
            "Local PencilBridge CA is not enabled (start with PENCILBRIDGE_HTTPS=1).",
        )
            .into_response();
    };
    (
        [
            (header::CONTENT_TYPE, "application/x-x509-ca-cert"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"pencilbridge-ca.crt\"",
            ),
            (header::CACHE_CONTROL, NO_STORE),
        ],
        pem.clone().into_bytes(),
    )
        .into_response()
}

type WsSender = SplitSink<WebSocket, Message>;
type WsReceiver = SplitStream<WebSocket>;

/// How a WebSocket connection carries control messages and stream packets.
enum Transport {
    Plain,
    Encrypted {
        /// Server -> client records.
        out: RecordCipher,
        /// Client -> server records.
        inp: RecordCipher,
    },
}

impl Transport {
    fn is_encrypted(&self) -> bool {
        matches!(self, Self::Encrypted { .. })
    }
}

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);

async fn ws_handler(
    ws: WebSocketUpgrade,
    State(shared): State<Arc<AppShared>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    // The updated PWA connects with &v=2 and understands band full-frames;
    // cached older clients omit it and keep receiving single-JPEG Full frames.
    let band_ok = query
        .get("v")
        .and_then(|v| v.parse::<u32>().ok())
        .is_some_and(|v| v >= 2);
    // /ws?e=1: optional app-layer encrypted transport. No credential travels in
    // the URL; the upgrade is accepted and the handshake authenticates.
    if query.get("e").map(String::as_str) == Some("1") {
        return ws.on_upgrade(move |socket| handle_encrypted_socket(socket, shared, band_ok));
    }
    // Legacy plaintext transport: a remembered device token (?d=...) replaces
    // the pairing code. If it was revoked or invalid, fall back to ?k=.
    let trusted_id = query
        .get("d")
        .map(String::as_str)
        .and_then(|token| shared.trust.authenticate(token))
        .map(|device| device.id);
    if trusted_id.is_none() {
        let supplied = query.get("k").map(String::as_str).unwrap_or("");
        if !token_matches(&shared.token, supplied) {
            return (
                StatusCode::UNAUTHORIZED,
                "Pairing code or trusted device required",
            )
                .into_response();
        }
    }
    ws.on_upgrade(move |socket| handle_plain_socket(socket, shared, band_ok, trusted_id))
}

/// Decrements the client count and releases any mouse button this client held.
struct ClientGuard {
    shared: Arc<AppShared>,
    id: u64,
    band: bool,
    encrypted: bool,
}

impl ClientGuard {
    fn new(shared: Arc<AppShared>, id: u64, band: bool, encrypted: bool) -> Self {
        shared.client_connected();
        if band {
            shared.band_clients.fetch_add(1, Ordering::AcqRel);
        }
        if encrypted {
            shared.encrypted_clients.fetch_add(1, Ordering::AcqRel);
        }
        Self {
            shared,
            id,
            band,
            encrypted,
        }
    }
}

impl Drop for ClientGuard {
    fn drop(&mut self) {
        if self.band {
            self.shared.band_clients.fetch_sub(1, Ordering::AcqRel);
        }
        if self.encrypted {
            self.shared.encrypted_clients.fetch_sub(1, Ordering::AcqRel);
        }
        self.shared.input.client_disconnected(self.id);
        self.shared.client_disconnected();
    }
}

async fn handle_plain_socket(
    socket: WebSocket,
    shared: Arc<AppShared>,
    band_ok: bool,
    trusted_id: Option<String>,
) {
    let (sender, receiver) = socket.split();
    run_connection(
        sender,
        receiver,
        shared,
        band_ok,
        trusted_id,
        Transport::Plain,
    )
    .await;
}

async fn handle_encrypted_socket(socket: WebSocket, shared: Arc<AppShared>, band_ok: bool) {
    let (mut sender, mut receiver) = socket.split();
    let mut shutdown = shared.server_shutdown.subscribe();
    match encrypted_handshake(&mut sender, &mut receiver, &shared, &mut shutdown).await {
        Ok((transport, trusted_id)) => {
            run_connection(sender, receiver, shared, band_ok, trusted_id, transport).await;
        }
        Err(reason) => {
            if reason != "closed" && reason != "shutdown" {
                let _ = sender.send(Message::Close(None)).await;
            }
        }
    }
}

async fn next_handshake_text(receiver: &mut WsReceiver) -> Result<String, ()> {
    loop {
        match receiver.next().await {
            Some(Ok(Message::Text(text))) => return Ok(text.as_str().to_owned()),
            Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_))) => continue,
            Some(Ok(_)) | Some(Err(_)) | None => return Err(()),
        }
    }
}

async fn send_crypto_error(sender: &mut WsSender, code: &str, message: &str) -> String {
    let _ = sender
        .send(Message::Text(crypto_error_json(code, message).into()))
        .await;
    code.to_owned()
}

/// Authenticate and key the encrypted WebSocket before registering the client
/// or subscribing it to the stream.
async fn encrypted_handshake(
    sender: &mut WsSender,
    receiver: &mut WsReceiver,
    shared: &Arc<AppShared>,
    shutdown: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<(Transport, Option<String>), String> {
    let handshake = match ServerHandshake::new() {
        Ok(handshake) => handshake,
        Err(e) => {
            eprintln!("pencilbridge: encrypted handshake setup failed: {e}");
            return Err(
                send_crypto_error(sender, "internal", "Encrypted transport unavailable.").await,
            );
        }
    };
    let hello = crypto_hello_json(
        &handshake.sid_hex(),
        &handshake.public_hex(),
        &hex::encode(shared.pin_salt),
        ARGON2_M_COST,
        ARGON2_T_COST,
        ARGON2_P_COST,
    );
    if sender.send(Message::Text(hello.into())).await.is_err() {
        return Err("closed".to_owned());
    }

    let auth_text = tokio::select! {
        _ = tokio::time::sleep(HANDSHAKE_TIMEOUT) => {
            return Err(send_crypto_error(sender, "timeout", "Encrypted handshake timed out.").await);
        }
        _ = shutdown.changed() => {
            return Err("shutdown".to_owned());
        }
        message = next_handshake_text(receiver) => match message {
            Ok(text) => text,
            Err(_) => return Err("closed".to_owned()),
        },
    };

    let auth: ClientAuth = match serde_json::from_str(&auth_text) {
        Ok(auth) => auth,
        Err(_) => {
            return Err(send_crypto_error(
                sender,
                "bad_handshake",
                "Malformed encrypted handshake.",
            )
            .await);
        }
    };
    if auth.kind != "crypto_auth" || auth.v != Some(crate::crypto::PROTOCOL_VERSION) {
        return Err(
            send_crypto_error(sender, "bad_handshake", "Unsupported encrypted handshake.").await,
        );
    }
    let mode = match AuthMode::parse(&auth.mode) {
        Some(mode) => mode,
        None => {
            return Err(
                send_crypto_error(sender, "bad_handshake", "Unknown authentication mode.").await,
            );
        }
    };
    let client_public = match crate::crypto::decode_hex::<32>(&auth.eph) {
        Some(key) => key,
        None => {
            return Err(
                send_crypto_error(sender, "bad_handshake", "Malformed handshake key.").await,
            );
        }
    };
    let proof = match hex::decode(&auth.proof) {
        Ok(proof) if !proof.is_empty() => proof,
        _ => {
            return Err(
                send_crypto_error(sender, "bad_handshake", "Malformed handshake proof.").await,
            );
        }
    };

    let mut pin_guard = None;
    let (psk, trusted_id) = match mode {
        AuthMode::Qr => (shared.qr_psk, None),
        AuthMode::Device => {
            let kid = match auth.kid.as_deref().and_then(crate::crypto::decode_hex::<8>) {
                Some(kid) => kid,
                None => {
                    return Err(send_crypto_error(
                        sender,
                        "bad_handshake",
                        "Malformed device handshake.",
                    )
                    .await);
                }
            };
            match shared.trust.authenticate_kid(&kid) {
                Some((device, psk)) => (psk, Some(device.id)),
                None => {
                    return Err(send_crypto_error(
                        sender,
                        "bad_credential",
                        "Trusted device not recognised.",
                    )
                    .await);
                }
            }
        }
        AuthMode::Pin => {
            let guard = match shared.begin_pin_attempt() {
                Ok(guard) => guard,
                Err(wait) => {
                    let message = format!(
                        "Too many pairing-code attempts. Try again in {} s.",
                        wait.div_ceil(1000).max(1)
                    );
                    return Err(send_crypto_error(sender, "rate_limited", &message).await);
                }
            };
            pin_guard = Some(guard);
            let shared_psk = shared.clone();
            match tokio::task::spawn_blocking(move || shared_psk.pin_psk()).await {
                Ok(Ok(psk)) => (psk, None),
                _ => {
                    return Err(send_crypto_error(
                        sender,
                        "internal",
                        "Could not prepare pairing-code verification.",
                    )
                    .await);
                }
            }
        }
    };

    let session = match handshake.finish(&client_public, mode, &psk, &proof) {
        Ok(session) => session,
        Err(_) => {
            if let Some(guard) = pin_guard.take() {
                let wait = guard.finish(false);
                if wait > 0 {
                    let message = format!(
                        "Pairing code not accepted. Wait {} s before trying again.",
                        wait.div_ceil(1000).max(1)
                    );
                    return Err(send_crypto_error(sender, "bad_credential", &message).await);
                }
            }
            let message = match mode {
                AuthMode::Pin => "Pairing code not accepted.",
                AuthMode::Qr => "This invite link has expired. Enter the pairing code instead.",
                AuthMode::Device => "Trusted device not recognised.",
            };
            return Err(send_crypto_error(sender, "bad_credential", message).await);
        }
    };
    if let Some(guard) = pin_guard.take() {
        guard.finish(true);
    }
    let ready = crypto_ready_json(&session.server_proof_hex());
    if sender.send(Message::Text(ready.into())).await.is_err() {
        return Err("closed".to_owned());
    }
    Ok((
        Transport::Encrypted {
            out: session.send,
            inp: session.recv,
        },
        trusted_id,
    ))
}

/// Outbound half of a connection: plaintext JSON/binary or encrypted records.
/// The reader half (incoming records) is independent so stream backpressure
/// can never delay pointer input processing.
enum Outbound {
    Plain,
    Encrypted(RecordCipher),
}

impl Outbound {
    async fn send_text(&mut self, sender: &mut WsSender, text: String) -> bool {
        let message = match self {
            Self::Plain => Message::Text(text.into()),
            Self::Encrypted(out) => match out.seal(text.as_bytes()) {
                Ok(record) => Message::Binary(record.into()),
                Err(_) => return false,
            },
        };
        sender.send(message).await.is_ok()
    }

    async fn send_packet(&mut self, sender: &mut WsSender, packet: &bytes::Bytes) -> bool {
        match self {
            Self::Plain => sender.send(Message::Binary(packet.clone())).await.is_ok(),
            Self::Encrypted(out) => match out.seal(packet) {
                Ok(record) => sender.send(Message::Binary(record.into())).await.is_ok(),
                Err(_) => false,
            },
        }
    }
}

/// Parse one client JSON control message. Returns an optional reply to send;
/// pointer samples are injected immediately here and wake capture so the first
/// stroke frame is produced without waiting for a polling tick.
fn handle_client_text(
    text: &str,
    shared: &Arc<AppShared>,
    client_id: u64,
    trusted_id: &mut Option<String>,
) -> Option<String> {
    match serde_json::from_str::<ClientMessage>(text) {
        Ok(ClientMessage::Ping { t }) => {
            Some(pong_json(t, shared.input.enabled(), shared.now_ms()))
        }
        Ok(ClientMessage::Trust { name }) => {
            if let Some(old_id) = trusted_id.take() {
                let _ = shared.trust.revoke_id(&old_id);
            }
            let reply = match shared.trust.issue(name.as_deref().unwrap_or("")) {
                Ok(issued) => {
                    *trusted_id = Some(issued.id.clone());
                    trusted_json(&issued.id, &issued.token, &issued.name)
                }
                Err(e) => {
                    eprintln!("pencilbridge: could not trust device: {e}");
                    trust_error_json(&e)
                }
            };
            shared.wake_ui();
            Some(reply)
        }
        Ok(ClientMessage::Untrust { token }) => {
            let token = token.filter(|t| !t.is_empty());
            let result = match token.as_deref() {
                Some(tok) => {
                    *trusted_id = None;
                    shared.trust.revoke_token(tok)
                }
                None => match trusted_id.take() {
                    Some(id) => shared.trust.revoke_id(&id),
                    None => Ok(false),
                },
            };
            let reply = match result {
                Ok(revoked) => untrusted_json(revoked),
                Err(e) => {
                    eprintln!("pencilbridge: could not forget device: {e}");
                    trust_error_json(&e)
                }
            };
            shared.wake_ui();
            Some(reply)
        }
        Ok(ClientMessage::Pointer {
            action,
            x,
            y,
            button,
            pressure,
            pointer,
            ..
        }) => {
            if let Some(parsed_action) = PointerAction::parse(&action) {
                if let Some(layout) = shared.current_layout() {
                    shared.input.handle_pointer_with_layout(
                        client_id,
                        parsed_action,
                        x,
                        y,
                        MouseButton::parse(button.as_deref()),
                        PointerKind::parse(pointer.as_deref()),
                        pressure.unwrap_or(0.0),
                        &layout,
                    );
                    // Let the capture thread react to the new pointer sample
                    // immediately instead of waiting for its next timer tick.
                    shared.wake_capture();
                }
            }
            None
        }
        Ok(ClientMessage::Touch { action, points }) => {
            if let Some(parsed_action) = TouchAction::parse(&action) {
                if !points.is_empty() || parsed_action == TouchAction::Cancel {
                    let mapped: Vec<TouchPoint> = points
                        .iter()
                        .map(|p| TouchPoint {
                            id: p.id,
                            x: p.x,
                            y: p.y,
                            pressure: p.pressure.unwrap_or(0.5),
                        })
                        .collect();
                    if let Some(layout) = shared.current_layout() {
                        shared
                            .input
                            .handle_touch(client_id, parsed_action, &mapped, &layout);
                        shared.wake_capture();
                    }
                }
            }
            None
        }
        Ok(ClientMessage::Display { mode, monitor }) => {
            let parsed_mode = match mode.as_deref() {
                Some(value) => match DisplayMode::parse(value) {
                    Some(parsed) => Some(parsed),
                    None => return None,
                },
                None => None,
            };
            shared.apply_display_selection(parsed_mode, monitor);
            None
        }
        Ok(ClientMessage::Key {
            key,
            code,
            modifiers,
        }) => {
            if let Some(input) = KeyInput::from_message(&key, code.as_deref(), &modifiers) {
                shared.input.handle_key(&input);
                // Typing/scroll can change the screen; wake capture so the
                // result is streamed without waiting for the idle poll.
                shared.wake_capture();
            }
            None
        }
        Ok(ClientMessage::Text { text }) => {
            if !text.is_empty() {
                shared.input.handle_text(&text);
                shared.wake_capture();
            }
            None
        }
        Ok(ClientMessage::Scroll { dx, dy }) => {
            let dx = dx.unwrap_or(0);
            let dy = dy.unwrap_or(0);
            if dx != 0 || dy != 0 {
                shared.input.handle_scroll(dx, dy);
                shared.wake_capture();
            }
            None
        }
        Err(_) => {
            // Ignore malformed or unknown JSON messages.
            None
        }
    }
}

/// Read side of one authenticated WebSocket. Runs independently from the
/// stream writer so a slow/congested video send can never block pointer input.
#[allow(clippy::too_many_arguments)]
async fn read_client_loop(
    mut receiver: WsReceiver,
    shared: Arc<AppShared>,
    client_id: u64,
    mut trusted_id: Option<String>,
    mut in_cipher: Option<RecordCipher>,
    ctrl_tx: mpsc::Sender<String>,
    last_seen_ms: Arc<AtomicU64>,
    mut shutdown: watch::Receiver<bool>,
    mut stop_rx: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            biased;
            res = stop_rx.changed() => {
                if res.is_err() || *stop_rx.borrow() {
                    break;
                }
            }
            res = shutdown.changed() => {
                if res.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            incoming = receiver.next() => {
                let encrypted = in_cipher.is_some();
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        if encrypted {
                            // Plaintext control messages are not accepted once
                            // the encrypted transport is established.
                            break;
                        }
                        last_seen_ms.store(shared.now_ms(), Ordering::Relaxed);
                        if let Some(reply) = handle_client_text(
                            text.as_str(),
                            &shared,
                            client_id,
                            &mut trusted_id,
                        ) {
                            if ctrl_tx.send(reply).await.is_err() {
                                break;
                            }
                        }
                    }
                    Some(Ok(Message::Binary(bytes))) => {
                        if let Some(cipher) = in_cipher.as_mut() {
                            match cipher.open(&bytes) {
                                Ok(plain) => {
                                    last_seen_ms.store(shared.now_ms(), Ordering::Relaxed);
                                    match std::str::from_utf8(&plain) {
                                        Ok(text) => {
                                            if let Some(reply) = handle_client_text(
                                                text,
                                                &shared,
                                                client_id,
                                                &mut trusted_id,
                                            ) {
                                                if ctrl_tx.send(reply).await.is_err() {
                                                    break;
                                                }
                                            }
                                        }
                                        Err(_) => break,
                                    }
                                }
                                Err(_) => break,
                            }
                        } else {
                            last_seen_ms.store(shared.now_ms(), Ordering::Relaxed);
                        }
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    Some(Ok(_)) => {
                        last_seen_ms.store(shared.now_ms(), Ordering::Relaxed);
                    }
                }
            }
        }
    }
}

async fn run_connection(
    mut sender: WsSender,
    receiver: WsReceiver,
    shared: Arc<AppShared>,
    band_ok: bool,
    trusted_id: Option<String>,
    transport: Transport,
) {
    let client_id = shared.next_client_id.fetch_add(1, Ordering::Relaxed);
    // Subscribe before registering the client so a wake-up frame produced by
    // the capture/encoder threads cannot slip past this receiver.
    let mut stream_rx = shared.stream_tx.subscribe();
    let mut display_rx = shared.subscribe_display();
    let encrypted = transport.is_encrypted();
    let _guard = ClientGuard::new(shared.clone(), client_id, band_ok, encrypted);
    shared.request_keyframe();
    let (mut outbound, in_cipher) = match transport {
        Transport::Plain => (Outbound::Plain, None),
        Transport::Encrypted { out, inp } => (Outbound::Encrypted(out), Some(inp)),
    };

    let (sw, sh) = shared.stream_dimensions();
    let hello = hello_json(
        APP_VERSION,
        sw,
        sh,
        shared.current_monitor_idx(),
        shared.display_mode(),
        &shared.monitors,
        shared.input.supports_touch(),
    );
    if !outbound.send_text(&mut sender, hello).await {
        return;
    }

    // Protocol-level heartbeat ping every 10 s keeps the WebSocket alive across
    // NATs/proxies and catches dead peers; browsers answer with Pong themselves.
    // A client silent for three ping periods is treated as gone so a vanished
    // iPad cannot keep the PC's capture/encoder pipeline awake forever.
    let ping_ms = shared.ws_ping_interval_ms.load(Ordering::Relaxed).max(10);
    let stale_override = shared.ws_stale_after_ms.load(Ordering::Relaxed);
    let stale_after = if stale_override > 0 {
        Duration::from_millis(stale_override)
    } else {
        Duration::from_millis(ping_ms.saturating_mul(3)).max(Duration::from_secs(30))
    };
    let stale_ms = stale_after.as_millis().min(u64::MAX as u128) as u64;
    let mut heartbeat = tokio::time::interval(Duration::from_millis(ping_ms));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    heartbeat.tick().await; // the first tick is immediate; skip it

    let last_seen_ms = Arc::new(AtomicU64::new(shared.now_ms()));
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<String>(64);
    let (stop_tx, stop_rx) = watch::channel(false);
    let reader = tokio::spawn(read_client_loop(
        receiver,
        shared.clone(),
        client_id,
        trusted_id,
        in_cipher,
        ctrl_tx,
        last_seen_ms.clone(),
        shared.server_shutdown.subscribe(),
        stop_rx,
    ));

    // Wait for the first Full packet; tile deltas before it are meaningless.
    let mut need_full = true;
    let mut shutdown = shared.server_shutdown.subscribe();
    loop {
        tokio::select! {
            biased;
            ctrl = ctrl_rx.recv() => {
                match ctrl {
                    Some(text) => {
                        if !outbound.send_text(&mut sender, text).await {
                            break;
                        }
                    }
                    None => {
                        // The reader ended (client closed / protocol violation).
                        let _ = sender.send(Message::Close(None)).await;
                        break;
                    }
                }
            }
            res = display_rx.changed() => {
                if res.is_err() {
                    break;
                }
                let (sw, sh) = shared.stream_dimensions();
                let text = display_state_json(
                    sw,
                    sh,
                    shared.current_monitor_idx(),
                    shared.display_mode(),
                    &shared.monitors,
                );
                if !outbound.send_text(&mut sender, text).await {
                    break;
                }
            }
            res = shutdown.changed() => {
                if res.is_err() || *shutdown.borrow() {
                    let _ = sender.send(Message::Close(None)).await;
                    break;
                }
            }
            _ = heartbeat.tick() => {
                if shared.now_ms().saturating_sub(last_seen_ms.load(Ordering::Relaxed)) > stale_ms {
                    let _ = sender.send(Message::Close(None)).await;
                    break;
                }
                if sender.send(Message::Ping(Vec::new().into())).await.is_err() {
                    break;
                }
            }
            packet = stream_rx.recv() => {
                match packet {
                    Ok(packet) => {
                        if need_full {
                            // Only start forwarding at a complete-frame boundary
                            // (a Full packet or the first band of a band frame).
                            if !packet.is_frame_start {
                                continue;
                            }
                            need_full = false;
                        }
                        if !outbound.send_packet(&mut sender, &packet.bytes).await {
                            break;
                        }
                    }
                    Err(RecvError::Lagged(_)) => {
                        // This client fell behind (slow link or a tile burst).
                        // Drop the whole stale backlog instead of sending frames
                        // late, ask the encoder for a fresh full frame and ignore
                        // packets until its frame boundary arrives.
                        need_full = true;
                        while stream_rx.try_recv().is_ok() {}
                        shared.request_keyframe();
                    }
                    Err(RecvError::Closed) => break,
                }
            }
        }
    }
    let _ = stop_tx.send(true);
    let _ = reader.await;
}

pub fn router(shared: Arc<AppShared>) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/index.html", get(index))
        .route("/app.js", get(app_js))
        .route("/crypto.js", get(crypto_js))
        .route("/style.css", get(style_css))
        .route("/manifest.webmanifest", get(manifest))
        .route("/icon-180.png", get(icon_180))
        .route("/apple-touch-icon.png", get(icon_180))
        .route("/apple-touch-icon-precomposed.png", get(icon_180))
        .route("/icon-192.png", get(icon_192))
        .route("/icon-512.png", get(icon_512))
        .route("/icon-maskable-512.png", get(icon_maskable_512))
        .route("/icon-32.png", get(icon_32))
        .route("/favicon.ico", get(favicon))
        .route("/health", get(health))
        .route("/ca.cer", get(ca_cer))
        .route("/ca.crt", get(ca_crt))
        .route("/ws", get(ws_handler))
        .with_state(shared)
}

/// Run the HTTP + WebSocket server until AppShared::shutdown is requested or
/// the runtime is dropped.
pub async fn serve(listener: std::net::TcpListener, shared: Arc<AppShared>) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::from_std(listener)?;
    let mut shutdown = shared.server_shutdown.subscribe();
    let app = router(shared);
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            if *shutdown.borrow() {
                return;
            }
            while shutdown.changed().await.is_ok() {
                if *shutdown.borrow() {
                    break;
                }
            }
        })
        .await
}

/// Run the HTTPS server (same router) until AppShared::shutdown is requested.
pub async fn serve_tls(
    listener: std::net::TcpListener,
    shared: Arc<AppShared>,
    config: Arc<rustls::ServerConfig>,
) -> std::io::Result<()> {
    let listener = crate::tls::TlsListener::new(listener, config)?;
    let mut shutdown = shared.server_shutdown.subscribe();
    let app = router(shared);
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            if *shutdown.borrow() {
                return;
            }
            while shutdown.changed().await.is_ok() {
                if *shutdown.borrow() {
                    break;
                }
            }
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Quality;
    use crate::monitors::MonitorInfo;
    use sha2::Digest;
    use std::time::Instant;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_tungstenite::tungstenite::Message as WsMessage;

    #[tokio::test]
    async fn websocket_registers_the_client_and_sends_heartbeat_pings() {
        let shared = AppShared::new_live(
            vec![MonitorInfo {
                index: 0,
                device: "TEST".into(),
                x: 0,
                y: 0,
                width: 320,
                height: 180,
                primary: true,
            }],
            "TESTAB".into(),
            0,
            "127.0.0.1".into(),
            Quality::Balanced,
            0,
            false,
        );
        shared.ws_ping_interval_ms.store(50, Ordering::Relaxed);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let serve_shared = shared.clone();
        let server = tokio::spawn(async move {
            axum::serve(listener, router(serve_shared)).await.unwrap();
        });

        // A wrong pairing code is refused before any client is registered.
        assert!(
            tokio_tungstenite::connect_async(format!("ws://{addr}/ws?k=WRONG1"))
                .await
                .is_err()
        );
        assert_eq!(shared.clients.load(Ordering::Acquire), 0);

        let (mut ws, _resp) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws?k=TESTAB"))
            .await
            .unwrap();
        // Registration happens in the upgraded connection task; wait for it.
        let start = Instant::now();
        while shared.clients.load(Ordering::Acquire) == 0
            && start.elapsed() < Duration::from_secs(2)
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(shared.clients.load(Ordering::Acquire), 1);
        assert_eq!(
            shared.zero_clients_since_ms.load(Ordering::Relaxed),
            crate::app::CLIENTS_ACTIVE
        );

        let hello = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        match hello {
            WsMessage::Text(text) => assert!(text.to_string().contains("\"type\":\"hello\"")),
            other => panic!("expected hello text, got {other:?}"),
        }
        let mut saw_ping = false;
        for _ in 0..8 {
            let msg = tokio::time::timeout(Duration::from_secs(2), ws.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            if matches!(msg, WsMessage::Ping(_)) {
                saw_ping = true;
                break;
            }
        }
        assert!(saw_ping, "server should send WebSocket heartbeat pings");
        ws.close(None).await.unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(Ok(_)) = ws.next().await {}
        })
        .await;
        let start = Instant::now();
        while shared.clients.load(Ordering::Acquire) != 0
            && start.elapsed() < Duration::from_secs(2)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(shared.clients.load(Ordering::Acquire), 0);
        server.abort();
        shared.shutdown();
    }

    #[tokio::test]
    async fn websocket_drops_silent_clients_so_the_pipeline_can_sleep() {
        let shared = AppShared::new_live(
            vec![MonitorInfo {
                index: 0,
                device: "TEST".into(),
                x: 0,
                y: 0,
                width: 320,
                height: 180,
                primary: true,
            }],
            "TESTAB".into(),
            0,
            "127.0.0.1".into(),
            Quality::Balanced,
            0,
            false,
        );
        shared.ws_ping_interval_ms.store(25, Ordering::Relaxed);
        shared.ws_stale_after_ms.store(150, Ordering::Relaxed);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let serve_shared = shared.clone();
        let server = tokio::spawn(async move {
            axum::serve(listener, router(serve_shared)).await.unwrap();
        });

        let (mut ws, _resp) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws?k=TESTAB"))
            .await
            .unwrap();
        let hello = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            matches!(hello, WsMessage::Text(_)),
            "expected hello before the socket goes silent"
        );
        // Stop reading here, so the client never sends a Pong. The server's
        // stale timeout must close the connection and release the client slot.
        let start = Instant::now();
        while shared.clients.load(Ordering::Acquire) != 0
            && start.elapsed() < Duration::from_secs(3)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            shared.clients.load(Ordering::Acquire),
            0,
            "a silent websocket must be dropped so the pipeline can park"
        );
        drop(ws);
        server.abort();
        shared.shutdown();
    }

    #[tokio::test]
    async fn websocket_v2_clients_register_and_release_band_support() {
        let shared = AppShared::new_live(
            vec![MonitorInfo {
                index: 0,
                device: "TEST".into(),
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                primary: true,
            }],
            "TESTAB".into(),
            0,
            "127.0.0.1".into(),
            Quality::Balanced,
            0,
            false,
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let serve_shared = shared.clone();
        let server = tokio::spawn(async move {
            axum::serve(listener, router(serve_shared)).await.unwrap();
        });

        let (mut ws, _resp) =
            tokio_tungstenite::connect_async(format!("ws://{addr}/ws?k=TESTAB&v=2"))
                .await
                .unwrap();
        let start = Instant::now();
        while (shared.clients.load(Ordering::Acquire) != 1
            || shared.band_clients.load(Ordering::Acquire) != 1)
            && start.elapsed() < Duration::from_secs(2)
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(shared.clients.load(Ordering::Acquire), 1);
        assert_eq!(
            shared.band_clients.load(Ordering::Acquire),
            1,
            "v=2 client advertises band support"
        );
        let hello = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(hello, WsMessage::Text(_)));
        ws.close(None).await.unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(Ok(_)) = ws.next().await {}
        })
        .await;
        let start = Instant::now();
        while (shared.clients.load(Ordering::Acquire) != 0
            || shared.band_clients.load(Ordering::Acquire) != 0)
            && start.elapsed() < Duration::from_secs(2)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(shared.clients.load(Ordering::Acquire), 0);
        assert_eq!(
            shared.band_clients.load(Ordering::Acquire),
            0,
            "disconnect must release band support"
        );
        server.abort();
        shared.shutdown();
    }

    #[tokio::test]
    async fn trusted_device_reconnects_without_pairing_code_and_can_be_forgotten() {
        let shared = AppShared::new_live(
            vec![MonitorInfo {
                index: 0,
                device: "TEST".into(),
                x: 0,
                y: 0,
                width: 320,
                height: 180,
                primary: true,
            }],
            "TESTAB".into(),
            0,
            "127.0.0.1".into(),
            Quality::Balanced,
            0,
            false,
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let serve_shared = shared.clone();
        let server = tokio::spawn(async move {
            axum::serve(listener, router(serve_shared)).await.unwrap();
        });

        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws?k=TESTAB"))
            .await
            .unwrap();
        let hello = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(hello, WsMessage::Text(_)));
        ws.send(WsMessage::Text(
            r#"{"type":"trust","name":"Test iPad"}"#.into(),
        ))
        .await
        .unwrap();
        let mut token = String::new();
        for _ in 0..4 {
            let msg = tokio::time::timeout(Duration::from_secs(2), ws.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            if let WsMessage::Text(text) = msg {
                let value: serde_json::Value = serde_json::from_str(text.as_str()).unwrap();
                if value["type"] == "trusted" {
                    assert_eq!(value["name"], "Test iPad");
                    token = value["token"].as_str().unwrap().to_owned();
                    break;
                }
            }
        }
        assert_eq!(token.len(), 64, "trust reply must carry a 64-hex token");
        assert!(token.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(shared.trust.len(), 1);
        ws.close(None).await.unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(Ok(_)) = ws.next().await {}
        })
        .await;

        // Invalid device tokens and pairing codes are rejected.
        assert!(
            tokio_tungstenite::connect_async(format!("ws://{addr}/ws?d=deadbeef"))
                .await
                .is_err()
        );
        // A valid trusted device token opens the stream without ?k=.
        let (mut ws2, _) =
            tokio_tungstenite::connect_async(format!("ws://{addr}/ws?d={token}&v=2"))
                .await
                .unwrap();
        let hello2 = tokio::time::timeout(Duration::from_secs(2), ws2.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(hello2, WsMessage::Text(_)));

        // The tablet can forget its own token; the PC drops the record.
        ws2.send(WsMessage::Text(
            serde_json::json!({"type": "untrust", "token": token})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(2), ws2.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        match reply {
            WsMessage::Text(text) => {
                let value: serde_json::Value = serde_json::from_str(text.as_str()).unwrap();
                assert_eq!(value["type"], "untrusted");
                assert_eq!(value["revoked"], true);
            }
            other => panic!("expected untrusted text reply, got {other:?}"),
        }
        assert!(shared.trust.is_empty());
        ws2.close(None).await.unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(Ok(_)) = ws2.next().await {}
        })
        .await;

        assert!(
            tokio_tungstenite::connect_async(format!("ws://{addr}/ws?d={token}"))
                .await
                .is_err()
        );
        // The pairing code still works after forgetting the trusted device.
        let (mut ws3, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws?k=TESTAB"))
            .await
            .unwrap();
        let hello3 = tokio::time::timeout(Duration::from_secs(2), ws3.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(hello3, WsMessage::Text(_)));
        ws3.close(None).await.unwrap();
        server.abort();
        shared.shutdown();
    }

    async fn https_get(
        connector: &tokio_rustls::TlsConnector,
        addr: std::net::SocketAddr,
        path: &str,
    ) -> String {
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let name = rustls::pki_types::ServerName::try_from("localhost".to_owned()).unwrap();
        let mut tls = connector.connect(name, tcp).await.unwrap();
        let req = format!(
            "GET {path} HTTP/1.1
Host: localhost
Connection: close

"
        );
        tls.write_all(req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        tls.read_to_end(&mut buf).await.unwrap();
        String::from_utf8_lossy(&buf).into_owned()
    }

    #[tokio::test]
    async fn https_listener_serves_health_and_local_ca() {
        let shared = AppShared::new_live_https(
            vec![MonitorInfo {
                index: 0,
                device: "TEST".into(),
                x: 0,
                y: 0,
                width: 320,
                height: 180,
                primary: true,
            }],
            "TESTAB".into(),
            0,
            "127.0.0.1".into(),
            Quality::Balanced,
            0,
            false,
        );
        let dir = std::env::temp_dir().join(format!(
            "pencilbridge-tls-server-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let local =
            crate::tls::local_certificate(&dir, &["127.0.0.1".to_owned(), "localhost".to_owned()])
                .unwrap();
        let ca_der = local.ca_der.clone();
        shared.set_ca_certificate(local.ca_der.clone(), local.ca_pem.clone());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let serve_shared = shared.clone();
        let server = tokio::spawn(async move {
            serve_tls(listener, serve_shared, local.config)
                .await
                .unwrap();
        });

        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(rustls::pki_types::CertificateDer::from(ca_der))
            .unwrap();
        let client_config =
            rustls::ClientConfig::builder_with_provider(crate::tls::crypto_provider())
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(client_config));

        let health = https_get(&connector, addr, "/health").await;
        assert!(health.starts_with("HTTP/1.1 200"), "{health}");
        assert!(health.contains("\"ok\":true"), "{health}");
        let ca = https_get(&connector, addr, "/ca.cer").await;
        assert!(ca.starts_with("HTTP/1.1 200"), "{ca}");
        assert!(ca.contains("application/x-x509-ca-cert"), "{ca}");
        let pem = https_get(&connector, addr, "/ca.crt").await;
        assert!(pem.starts_with("HTTP/1.1 200"), "{pem}");
        assert!(pem.contains("BEGIN CERTIFICATE"), "{pem}");

        server.abort();
        shared.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    type ClientWs = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    fn test_monitors() -> Vec<MonitorInfo> {
        vec![MonitorInfo {
            index: 0,
            device: "TEST".into(),
            x: 0,
            y: 0,
            width: 320,
            height: 180,
            primary: true,
        }]
    }

    #[test]
    fn client_pointer_message_updates_pen_and_wakes_capture() {
        // input_enabled=false keeps the real OS mouse sink untouched while the
        // pen tracker and capture wake still process the pointer message.
        let shared = encrypted_shared();
        let before = shared.capture_wake_epoch();
        let mut trusted_id = None;
        let reply = handle_client_text(
            r#"{"type":"pointer","action":"down","x":0.25,"y":0.75,"button":"left","pressure":0.6,"pointer":"pen","seq":1}"#,
            &shared,
            7,
            &mut trusted_id,
        );
        assert!(reply.is_none(), "pointer messages have no control reply");
        assert_eq!(shared.capture_wake_epoch(), before + 1);
        let pen = shared.input.pen_snapshot();
        assert!(pen.active, "pen must be marked active immediately");
        assert!((pen.x - 0.25).abs() < 1e-4 && (pen.y - 0.75).abs() < 1e-4);
    }

    #[test]
    fn remote_key_text_and_scroll_messages_wake_capture_and_ignore_junk() {
        // input_enabled=false keeps the real OS sink untouched; message
        // parsing/dispatch still runs and valid control input wakes capture.
        let shared = encrypted_shared();
        let mut trusted_id = None;
        let mut epoch = shared.capture_wake_epoch();

        let reply = handle_client_text(
            r#"{"type":"key","key":"c","code":"KeyC","modifiers":["ctrl"]}"#,
            &shared,
            7,
            &mut trusted_id,
        );
        assert!(reply.is_none());
        epoch += 1;
        assert_eq!(shared.capture_wake_epoch(), epoch);

        let reply = handle_client_text(
            r#"{"type":"text","text":"hello"}"#,
            &shared,
            7,
            &mut trusted_id,
        );
        assert!(reply.is_none());
        epoch += 1;
        assert_eq!(shared.capture_wake_epoch(), epoch);

        let reply = handle_client_text(r#"{"type":"scroll","dy":-2}"#, &shared, 7, &mut trusted_id);
        assert!(reply.is_none());
        epoch += 1;
        assert_eq!(shared.capture_wake_epoch(), epoch);

        // Invalid/empty remote messages and unknown types are ignored.
        for junk in [
            r#"{"type":"key","key":""}"#,
            r#"{"type":"text","text":""}"#,
            r#"{"type":"scroll","dx":0,"dy":0}"#,
            r#"{"type":"scroll"}"#,
            r#"{"type":"unknown","x":1}"#,
            r#"not json"#,
        ] {
            let reply = handle_client_text(junk, &shared, 7, &mut trusted_id);
            assert!(reply.is_none(), "no control reply for {junk}");
        }
        assert_eq!(
            shared.capture_wake_epoch(),
            epoch,
            "junk/empty messages must not wake capture"
        );
    }

    #[test]
    fn display_and_touch_messages_switch_layout_and_update_pointer_focus() {
        let shared = AppShared::new_live(
            vec![
                MonitorInfo {
                    index: 0,
                    device: "LEFT".into(),
                    x: 0,
                    y: 0,
                    width: 320,
                    height: 180,
                    primary: true,
                },
                MonitorInfo {
                    index: 1,
                    device: "RIGHT".into(),
                    x: 320,
                    y: 0,
                    width: 640,
                    height: 360,
                    primary: false,
                },
            ],
            "TESTAB".into(),
            0,
            "127.0.0.1".into(),
            Quality::Balanced,
            0,
            false,
        );
        let mut trusted_id = None;
        let reply = handle_client_text(
            r#"{"type":"display","mode":"side_by_side"}"#,
            &shared,
            3,
            &mut trusted_id,
        );
        assert!(reply.is_none());
        assert!(shared.is_side_by_side());
        assert_eq!(shared.stream_dimensions(), (960, 360));
        assert_eq!(
            shared.capture_status.lock().unwrap().as_str(),
            "Switching to side by side (2 displays)…"
        );

        handle_client_text(
            r#"{"type":"display","mode":"single","monitor":1}"#,
            &shared,
            3,
            &mut trusted_id,
        );
        assert!(!shared.is_side_by_side());
        assert_eq!(shared.current_monitor_idx(), 1);
        assert_eq!(shared.stream_dimensions(), (640, 360));
        handle_client_text(
            r#"{"type":"display","mode":"nonsense","monitor":0}"#,
            &shared,
            3,
            &mut trusted_id,
        );
        assert_eq!(shared.current_monitor_idx(), 1);

        // Touch messages update the pen focus/wake capture even while input is
        // paused; no OS touch is injected because input_enabled is false.
        let epoch = shared.capture_wake_epoch();
        let reply = handle_client_text(
            r#"{"type":"touch","action":"down","points":[{"id":4,"x":0.25,"y":0.75,"pressure":0.6}]}"#,
            &shared,
            3,
            &mut trusted_id,
        );
        assert!(reply.is_none());
        assert_eq!(shared.capture_wake_epoch(), epoch + 1);
        let pen = shared.input.pen_snapshot();
        assert!(pen.active && pen.pointer == PointerKind::Touch);
        assert!((pen.x - 0.25).abs() < 1e-4 && (pen.y - 0.75).abs() < 1e-4);

        let epoch = shared.capture_wake_epoch();
        for junk in [
            r#"{"type":"touch","action":"down","points":[]}"#,
            r#"{"type":"touch","action":"bogus","points":[{"id":1,"x":0.5,"y":0.5}]}"#,
            r#"{"type":"display","mode":"nonsense"}"#,
        ] {
            let reply = handle_client_text(junk, &shared, 3, &mut trusted_id);
            assert!(reply.is_none());
        }
        assert_eq!(
            shared.capture_wake_epoch(),
            epoch,
            "malformed display/touch messages must not wake capture"
        );
    }

    fn encrypted_shared() -> Arc<AppShared> {
        AppShared::new_live(
            test_monitors(),
            "TESTAB".into(),
            0,
            "127.0.0.1".into(),
            Quality::Balanced,
            0,
            false,
        )
    }

    async fn spawn_test_server(
        shared: Arc<AppShared>,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let serve_shared = shared.clone();
        let server = tokio::spawn(async move {
            axum::serve(listener, router(serve_shared)).await.unwrap();
        });
        (addr, server)
    }

    async fn wait_until(mut cond: impl FnMut() -> bool) {
        let start = Instant::now();
        while !cond() && start.elapsed() < Duration::from_secs(3) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(cond(), "condition did not become true in time");
    }

    async fn next_ws(ws: &mut ClientWs) -> WsMessage {
        tokio::time::timeout(Duration::from_secs(3), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
    }

    async fn next_text(ws: &mut ClientWs) -> String {
        match next_ws(ws).await {
            WsMessage::Text(text) => text.to_string(),
            other => panic!("expected text frame, got {other:?}"),
        }
    }

    async fn open_crypto(addr: std::net::SocketAddr, query: &str) -> (ClientWs, String) {
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws?e=1{query}"))
            .await
            .unwrap();
        let hello = next_text(&mut ws).await;
        let value: serde_json::Value = serde_json::from_str(&hello).unwrap();
        assert_eq!(value["type"], "crypto_hello");
        assert_eq!(value["v"], 1);
        assert_eq!(value["kdf"]["m"], 19456);
        assert_eq!(value["kdf"]["t"], 2);
        assert_eq!(value["kdf"]["p"], 1);
        (ws, hello)
    }

    async fn recv_decrypted(
        ws: &mut ClientWs,
        session: &mut crate::crypto::TestClientSession,
    ) -> serde_json::Value {
        loop {
            match next_ws(ws).await {
                WsMessage::Binary(bytes) => {
                    let plain = session.recv.open(&bytes).unwrap();
                    return serde_json::from_slice(&plain).unwrap();
                }
                WsMessage::Ping(_) | WsMessage::Pong(_) => continue,
                other => panic!("unexpected frame while waiting for record: {other:?}"),
            }
        }
    }

    async fn send_encrypted(
        ws: &mut ClientWs,
        session: &mut crate::crypto::TestClientSession,
        value: serde_json::Value,
    ) {
        let record = session.send.seal(value.to_string().as_bytes()).unwrap();
        ws.send(WsMessage::Binary(record.into())).await.unwrap();
    }

    async fn connect_qr(
        addr: std::net::SocketAddr,
        shared: &Arc<AppShared>,
    ) -> (ClientWs, crate::crypto::TestClientSession) {
        let (mut ws, hello) = open_crypto(addr, "&v=2").await;
        let (auth, pending) =
            crate::crypto::test_client_auth(&hello, &shared.qr_psk, AuthMode::Qr, None).unwrap();
        ws.send(WsMessage::Text(auth.into())).await.unwrap();
        let ready = next_text(&mut ws).await;
        let session = pending.finish(&ready).unwrap();
        wait_until(|| shared.clients.load(Ordering::Acquire) == 1).await;
        (ws, session)
    }

    async fn bad_pin_attempt(addr: std::net::SocketAddr) -> String {
        let (mut ws, hello) = open_crypto(addr, "").await;
        let (auth, _pending) =
            crate::crypto::test_client_auth(&hello, &[0u8; 32], AuthMode::Pin, None).unwrap();
        ws.send(WsMessage::Text(auth.into())).await.unwrap();
        let reply: serde_json::Value = serde_json::from_str(&next_text(&mut ws).await).unwrap();
        assert_eq!(reply["type"], "crypto_error");
        reply["code"].as_str().unwrap_or("").to_owned()
    }

    #[tokio::test]
    async fn encrypted_pin_transport_encrypts_hello_control_and_trust() {
        let shared = encrypted_shared();
        let (addr, server) = spawn_test_server(shared.clone()).await;
        let (mut ws, hello) = open_crypto(addr, "&v=2").await;
        // The upgrade alone must not register a client or wake the pipeline.
        assert_eq!(shared.clients.load(Ordering::Acquire), 0);
        let psk = shared.pin_psk().unwrap();
        let (auth, pending) =
            crate::crypto::test_client_auth(&hello, &psk, AuthMode::Pin, None).unwrap();
        ws.send(WsMessage::Text(auth.into())).await.unwrap();
        let ready = next_text(&mut ws).await;
        let mut session = pending.finish(&ready).unwrap();
        wait_until(|| {
            shared.clients.load(Ordering::Acquire) == 1
                && shared.band_clients.load(Ordering::Acquire) == 1
                && shared.encrypted_clients.load(Ordering::Acquire) == 1
        })
        .await;

        // Server hello arrives as an encrypted binary record.
        let hello_msg = recv_decrypted(&mut ws, &mut session).await;
        assert_eq!(hello_msg["type"], "hello");
        assert_eq!(hello_msg["protocol"], 1);
        assert_eq!(hello_msg["mode"], "single");
        assert_eq!(hello_msg["monitors"].as_array().unwrap().len(), 1);
        assert!(hello_msg["native_touch"].is_boolean());

        // Display selection is broadcast inside the encrypted transport and
        // updates every client's geometry state.
        send_encrypted(
            &mut ws,
            &mut session,
            serde_json::json!({"type": "display", "mode": "side_by_side"}),
        )
        .await;
        let display = recv_decrypted(&mut ws, &mut session).await;
        assert_eq!(display["type"], "display");
        assert_eq!(display["mode"], "side_by_side");
        send_encrypted(
            &mut ws,
            &mut session,
            serde_json::json!({"type": "display", "mode": "single", "monitor": 0}),
        )
        .await;
        let display = recv_decrypted(&mut ws, &mut session).await;
        assert_eq!(display["type"], "display");
        assert_eq!(display["mode"], "single");

        // Encrypted JSON ping/pong.
        send_encrypted(
            &mut ws,
            &mut session,
            serde_json::json!({"type": "ping", "t": 1.5}),
        )
        .await;
        let pong = recv_decrypted(&mut ws, &mut session).await;
        assert_eq!(pong["type"], "pong");
        assert_eq!(pong["t"], 1.5);

        // Remote-control key/text/scroll messages are accepted inside the
        // encrypted transport (input paused here so nothing is injected).
        let wake_before = shared.capture_wake_epoch();
        for msg in [
            serde_json::json!({"type": "key", "key": "c", "code": "KeyC", "modifiers": ["ctrl"]}),
            serde_json::json!({"type": "text", "text": "hello"}),
            serde_json::json!({"type": "scroll", "dx": 0, "dy": -1}),
        ] {
            send_encrypted(&mut ws, &mut session, msg).await;
        }
        wait_until(|| shared.capture_wake_epoch() >= wake_before + 3).await;
        send_encrypted(
            &mut ws,
            &mut session,
            serde_json::json!({"type": "ping", "t": 2.5}),
        )
        .await;
        let pong2 = recv_decrypted(&mut ws, &mut session).await;
        assert_eq!(pong2["type"], "pong");
        assert_eq!(pong2["t"], 2.5);

        // Trusted-device issue and revoke over the encrypted transport.
        send_encrypted(
            &mut ws,
            &mut session,
            serde_json::json!({"type": "trust", "name": "Test iPad"}),
        )
        .await;
        let trusted = recv_decrypted(&mut ws, &mut session).await;
        assert_eq!(trusted["type"], "trusted");
        assert_eq!(trusted["name"], "Test iPad");
        let token = trusted["token"].as_str().unwrap().to_owned();
        assert_eq!(token.len(), 64);
        assert_eq!(shared.trust.len(), 1);

        send_encrypted(
            &mut ws,
            &mut session,
            serde_json::json!({"type": "untrust"}),
        )
        .await;
        let untrusted = recv_decrypted(&mut ws, &mut session).await;
        assert_eq!(untrusted["type"], "untrusted");
        assert_eq!(untrusted["revoked"], true);
        assert!(shared.trust.is_empty());

        ws.close(None).await.unwrap();
        wait_until(|| {
            shared.clients.load(Ordering::Acquire) == 0
                && shared.band_clients.load(Ordering::Acquire) == 0
                && shared.encrypted_clients.load(Ordering::Acquire) == 0
        })
        .await;
        server.abort();
        shared.shutdown();
    }

    #[tokio::test]
    async fn encrypted_qr_and_trusted_device_modes_authenticate() {
        let shared = encrypted_shared();
        let (addr, server) = spawn_test_server(shared.clone()).await;

        // A wrong QR key is rejected before registration.
        let (mut ws, hello) = open_crypto(addr, "").await;
        let (auth, _pending) =
            crate::crypto::test_client_auth(&hello, &[0u8; 32], AuthMode::Qr, None).unwrap();
        ws.send(WsMessage::Text(auth.into())).await.unwrap();
        let rejected: serde_json::Value = serde_json::from_str(&next_text(&mut ws).await).unwrap();
        assert_eq!(rejected["type"], "crypto_error");
        assert_eq!(rejected["code"], "bad_credential");
        assert_eq!(shared.clients.load(Ordering::Acquire), 0);
        drop(ws);

        // Correct QR secret opens the encrypted stream with band support.
        let (mut ws, mut session) = connect_qr(addr, &shared).await;
        let hello_msg = recv_decrypted(&mut ws, &mut session).await;
        assert_eq!(hello_msg["type"], "hello");
        assert_eq!(shared.band_clients.load(Ordering::Acquire), 1);
        ws.close(None).await.unwrap();
        wait_until(|| shared.clients.load(Ordering::Acquire) == 0).await;

        // Trusted device reconnects by derived key id, without its raw token in the URL.
        let issued = shared.trust.issue("Test iPad").unwrap();
        let hash: [u8; 32] = sha2::Sha256::digest(issued.token.as_bytes()).into();
        let psk = crate::crypto::device_psk(&hash);
        let kid = hex::encode(crate::crypto::device_kid(&hash));
        let (mut ws, hello) = open_crypto(addr, "").await;
        let (auth, pending) =
            crate::crypto::test_client_auth(&hello, &psk, AuthMode::Device, Some(&kid)).unwrap();
        ws.send(WsMessage::Text(auth.into())).await.unwrap();
        let ready = next_text(&mut ws).await;
        let mut session = pending.finish(&ready).unwrap();
        let hello_msg = recv_decrypted(&mut ws, &mut session).await;
        assert_eq!(hello_msg["type"], "hello");

        // Omitting the token revokes the trusted device bound to this connection.
        send_encrypted(
            &mut ws,
            &mut session,
            serde_json::json!({"type": "untrust"}),
        )
        .await;
        let untrusted = recv_decrypted(&mut ws, &mut session).await;
        assert_eq!(untrusted["type"], "untrusted");
        assert_eq!(untrusted["revoked"], true);
        assert!(shared.trust.is_empty());
        ws.close(None).await.unwrap();
        wait_until(|| shared.clients.load(Ordering::Acquire) == 0).await;

        server.abort();
        shared.shutdown();
    }

    #[tokio::test]
    async fn encrypted_pin_attempts_are_rate_limited() {
        let shared = encrypted_shared();
        let (addr, server) = spawn_test_server(shared.clone()).await;
        for _ in 0..3 {
            assert_eq!(bad_pin_attempt(addr).await, "bad_credential");
        }
        assert_eq!(bad_pin_attempt(addr).await, "rate_limited");
        assert_eq!(shared.clients.load(Ordering::Acquire), 0);

        // The global PIN pause does not affect QR or trusted-device handshakes.
        let (mut ws, mut session) = connect_qr(addr, &shared).await;
        let hello_msg = recv_decrypted(&mut ws, &mut session).await;
        assert_eq!(hello_msg["type"], "hello");
        ws.close(None).await.unwrap();
        wait_until(|| shared.clients.load(Ordering::Acquire) == 0).await;

        server.abort();
        shared.shutdown();
    }

    #[tokio::test]
    async fn encrypted_transport_rejects_plaintext_and_tampered_records() {
        let shared = encrypted_shared();
        let (addr, server) = spawn_test_server(shared.clone()).await;

        // Plaintext input is not accepted after the encrypted handshake.
        let (mut ws, mut _session) = connect_qr(addr, &shared).await;
        ws.send(WsMessage::Text(r#"{"type":"ping","t":1.5}"#.into()))
            .await
            .unwrap();
        wait_until(|| shared.clients.load(Ordering::Acquire) == 0).await;
        drop(ws);

        // A modified ciphertext tag closes the connection.
        let (mut ws, mut session) = connect_qr(addr, &shared).await;
        let mut record = session.send.seal(br#"{"type":"ping","t":1.5}"#).unwrap();
        let last = record.len() - 1;
        record[last] ^= 0x01;
        ws.send(WsMessage::Binary(record.into())).await.unwrap();
        wait_until(|| shared.clients.load(Ordering::Acquire) == 0).await;
        drop(ws);

        server.abort();
        shared.shutdown();
    }

    #[tokio::test]
    async fn encrypted_transport_interoperates_with_browser_crypto_bundle() {
        let shared = encrypted_shared();
        let (addr, server) = spawn_test_server(shared.clone()).await;
        let ws_base = format!("ws://{addr}");
        let qr = hex::encode(shared.qr_psk);
        let manifest = env!("CARGO_MANIFEST_DIR");
        let output = tokio::task::spawn_blocking(move || {
            std::process::Command::new("node")
                .arg("scripts/crypto/e2e.mjs")
                .arg(&ws_base)
                .arg("TESTAB")
                .arg(&qr)
                .current_dir(manifest)
                .output()
        })
        .await
        .unwrap();
        match output {
            Ok(out) => {
                let stdout = String::from_utf8_lossy(&out.stdout);
                let stderr = String::from_utf8_lossy(&out.stderr);
                if !out.status.success() {
                    panic!("node crypto e2e failed:\n{stdout}\n{stderr}");
                }
                assert!(
                    stdout.contains("\"PASS\"") || stdout.contains("\"SKIPPED\""),
                    "unexpected node crypto e2e output: {stdout}\n{stderr}"
                );
                eprintln!("node crypto e2e: {}", stdout.trim());
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                eprintln!("skipping node crypto e2e: node not found");
            }
            Err(e) => panic!("could not run node crypto e2e: {e}"),
        }
        server.abort();
        shared.shutdown();
    }
}
