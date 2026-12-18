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
use crate::protocol::{ClientMessage, hello_json, pong_json};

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

async fn ws_handler(
    ws: WebSocketUpgrade,
    State(shared): State<Arc<AppShared>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let supplied = query.get("k").map(String::as_str).unwrap_or("");
    if !token_matches(&shared.token, supplied) {
        return (StatusCode::UNAUTHORIZED, "Pairing code required").into_response();
    }
    // The updated PWA connects with &v=2 and understands band full-frames;
    // cached older clients omit it and keep receiving single-JPEG Full frames.
    let band_ok = query
        .get("v")
        .and_then(|v| v.parse::<u32>().ok())
        .is_some_and(|v| v >= 2);
    ws.on_upgrade(move |socket| handle_socket(socket, shared, band_ok))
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

async fn handle_socket(socket: WebSocket, shared: Arc<AppShared>, band_ok: bool) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Quality;
    use crate::monitors::MonitorInfo;
    use std::time::Instant;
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
            "TEST12".into(),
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

        let (mut ws, _resp) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws?k=TEST12"))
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
            "TEST12".into(),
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

        let (mut ws, _resp) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws?k=TEST12"))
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
            "TEST12".into(),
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
            tokio_tungstenite::connect_async(format!("ws://{addr}/ws?k=TEST12&v=2"))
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
}
