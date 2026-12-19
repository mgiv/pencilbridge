//! Embedded LAN web server: static iPad client, health endpoint and the
//! authenticated WebSocket carrying stream packets and input events.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::broadcast::error::RecvError;

use crate::app::{APP_NAME, APP_VERSION, AppShared, token_matches};
use crate::input::{MouseButton, PointerAction, PointerKind};
use crate::protocol::{
    ClientMessage, hello_json, pong_json, trust_error_json, trusted_json, untrusted_json,
};

const INDEX_HTML: &str = include_str!("../web/index.html");
const APP_JS: &str = include_str!("../web/app.js");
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

async fn ws_handler(
    ws: WebSocketUpgrade,
    State(shared): State<Arc<AppShared>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    // A remembered device token (?d=...) replaces the pairing code. If it was
    // revoked or invalid, fall back to checking ?k= when supplied.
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
    // The updated PWA connects with &v=2 and understands band full-frames;
    // cached older clients omit it and keep receiving single-JPEG Full frames.
    let band_ok = query
        .get("v")
        .and_then(|v| v.parse::<u32>().ok())
        .is_some_and(|v| v >= 2);
    ws.on_upgrade(move |socket| handle_socket(socket, shared, band_ok, trusted_id))
}

/// Decrements the client count and releases any mouse button this client held.
struct ClientGuard {
    shared: Arc<AppShared>,
    id: u64,
    band: bool,
}

impl ClientGuard {
    fn new(shared: Arc<AppShared>, id: u64, band: bool) -> Self {
        shared.client_connected();
        if band {
            shared.band_clients.fetch_add(1, Ordering::AcqRel);
        }
        Self { shared, id, band }
    }
}

impl Drop for ClientGuard {
    fn drop(&mut self) {
        if self.band {
            self.shared.band_clients.fetch_sub(1, Ordering::AcqRel);
        }
        self.shared.input.client_disconnected(self.id);
        self.shared.client_disconnected();
    }
}

async fn handle_socket(
    socket: WebSocket,
    shared: Arc<AppShared>,
    band_ok: bool,
    mut trusted_id: Option<String>,
) {
    let client_id = shared.next_client_id.fetch_add(1, Ordering::Relaxed);
    // Subscribe before registering the client so a wake-up frame produced by
    // the capture/encoder threads cannot slip past this receiver.
    let mut stream_rx = shared.stream_tx.subscribe();
    let _guard = ClientGuard::new(shared.clone(), client_id, band_ok);
    let (mut sender, mut receiver) = socket.split();
    shared.frames.request_keyframe();

    let (sw, sh) = shared.stream_dimensions();
    let hello = hello_json(APP_VERSION, sw, sh, shared.current_monitor_idx());
    if sender.send(Message::Text(hello.into())).await.is_err() {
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
    let mut heartbeat = tokio::time::interval(Duration::from_millis(ping_ms));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    heartbeat.tick().await; // the first tick is immediate; skip it
    let mut last_seen = tokio::time::Instant::now();

    // Wait for the first Full packet; tile deltas before it are meaningless.
    let mut need_full = true;
    let mut shutdown = shared.server_shutdown.subscribe();
    loop {
        tokio::select! {
            _ = heartbeat.tick() => {
                if last_seen.elapsed() > stale_after {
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
                        if sender.send(Message::Binary(packet.bytes.clone())).await.is_err() {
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
                        shared.frames.request_keyframe();
                    }
                    Err(RecvError::Closed) => break,
                }
            }
            incoming = receiver.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        last_seen = tokio::time::Instant::now();
                        match serde_json::from_str::<ClientMessage>(text.as_str()) {
                            Ok(ClientMessage::Ping { t }) => {
                                let reply = pong_json(t, shared.input.enabled(), shared.now_ms());
                                if sender.send(Message::Text(reply.into())).await.is_err() {
                                    break;
                                }
                            }
                            Ok(ClientMessage::Trust { name }) => {
                                if let Some(old_id) = trusted_id.take() {
                                    let _ = shared.trust.revoke_id(&old_id);
                                }
                                let reply = match shared
                                    .trust
                                    .issue(name.as_deref().unwrap_or(""))
                                {
                                    Ok(issued) => {
                                        trusted_id = Some(issued.id.clone());
                                        trusted_json(&issued.id, &issued.token, &issued.name)
                                    }
                                    Err(e) => {
                                        eprintln!("pencilbridge: could not trust device: {e}");
                                        trust_error_json(&e)
                                    }
                                };
                                shared.wake_ui();
                                if sender.send(Message::Text(reply.into())).await.is_err() {
                                    break;
                                }
                            }
                            Ok(ClientMessage::Untrust { token }) => {
                                let token = token.filter(|t| !t.is_empty());
                                let result = match token.as_deref() {
                                    Some(tok) => {
                                        trusted_id = None;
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
                                if sender.send(Message::Text(reply.into())).await.is_err() {
                                    break;
                                }
                            }
                            Ok(ClientMessage::Pointer {
                                action, x, y, button, pressure, pointer, ..
                            }) => {
                                if let Some(parsed_action) = PointerAction::parse(&action) {
                                    if let Some(monitor) = shared.current_monitor() {
                                        shared.input.handle_pointer(
                                            client_id,
                                            parsed_action,
                                            x,
                                            y,
                                            MouseButton::parse(button.as_deref()),
                                            PointerKind::parse(pointer.as_deref()),
                                            pressure.unwrap_or(0.0),
                                            &monitor,
                                        );
                                    }
                                }
                            }
                            Err(_) => {
                                // Ignore malformed or unknown JSON messages.
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(Message::Pong(_))) => last_seen = tokio::time::Instant::now(),
                    Some(Ok(_)) => last_seen = tokio::time::Instant::now(),
                    Some(Err(_)) => break,
                }
            }
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    let _ = sender.send(Message::Close(None)).await;
                    break;
                }
            }
        }
    }
}

pub fn router(shared: Arc<AppShared>) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/index.html", get(index))
        .route("/app.js", get(app_js))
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
}
