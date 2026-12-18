//! Headless end-to-end benchmark: starts the real LAN services on an ephemeral
//! loopback port, connects as a v2 WebSocket client, streams for a few seconds
//! and reports throughput and process memory. It never opens the Rune window and
//! never sends pointer input.
//!
//! Usage: cargo run --release --example bench_live -- [crisp|balanced|saver] [seconds]

use futures_util::StreamExt;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
#[cfg(target_os = "windows")]
fn mem_mb() -> (f64, f64) {
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    unsafe {
        let mut c: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        if GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) == 0 {
            return (0.0, 0.0);
        }
        (
            c.WorkingSetSize as f64 / 1048576.0,
            c.PagefileUsage as f64 / 1048576.0,
        )
    }
}

/// Linux: VmRSS (resident/working set) and RssAnon (private anonymous memory) from /proc/self/status.
#[cfg(target_os = "linux")]
fn mem_mb() -> (f64, f64) {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let mut rss_kb = 0.0;
    let mut anon_kb = 0.0;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            rss_kb = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<f64>().ok())
                .unwrap_or(0.0);
        } else if let Some(rest) = line.strip_prefix("RssAnon:") {
            anon_kb = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<f64>().ok())
                .unwrap_or(0.0);
        }
    }
    (rss_kb / 1024.0, anon_kb / 1024.0)
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
fn mem_mb() -> (f64, f64) {
    (0.0, 0.0)
}

fn show_mem(label: &str) {
    let (ws, priv_) = mem_mb();
    println!("  {label}: working set {ws:.1} MB, private {priv_:.1} MB");
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let mut args = std::env::args().skip(1);
    let quality = match args.next().as_deref() {
        Some("saver") | Some("Saver") => pencilbridge::app::Quality::Saver,
        Some("balanced") | Some("Balanced") => pencilbridge::app::Quality::Balanced,
        Some("crisp") | Some("Crisp") | None => pencilbridge::app::Quality::Crisp,
        other => panic!("unknown quality {other:?}"),
    };
    let seconds: f64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(3.0);
    let monitors = pencilbridge::monitors::enumerate();
    let mon = monitors.first().cloned().expect("no monitors");
    println!(
        "quality {:?}, monitor {}x{}",
        quality.label(),
        mon.width,
        mon.height
    );
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().unwrap().port();
    let shared: Arc<pencilbridge::app::AppShared> = pencilbridge::app::AppShared::new_live(
        monitors,
        "BENCH1".into(),
        port,
        "127.0.0.1".into(),
        quality,
        0,
        false,
    );
    shared.idle_sleep_after_ms.store(900, Ordering::Relaxed);
    show_mem("before services");
    shared.start_services(listener).expect("services");
    tokio::time::sleep(Duration::from_millis(400)).await;
    show_mem("services running, no client (window-visible default, no preview consumer)");

    let url = format!("ws://127.0.0.1:{port}/ws?k=BENCH1&v=2");
    let (mut ws, _resp) = tokio_tungstenite::connect_async(url)
        .await
        .expect("ws connect");
    let mut full_frames = 0usize;
    let mut band_frames = 0usize;
    let mut tiles = 0usize;
    let mut bytes = 0u64;
    let mut last_band0 = false;
    let start = Instant::now();
    let mut mem_printed = false;
    while start.elapsed().as_secs_f64() < seconds {
        if !mem_printed && start.elapsed() >= Duration::from_millis(600) {
            show_mem("streaming steady state");
            mem_printed = true;
        }
        let msg = match tokio::time::timeout(Duration::from_millis(200), ws.next()).await {
            Ok(Some(Ok(m))) => m,
            _ => continue,
        };
        if let tokio_tungstenite::tungstenite::Message::Binary(data) = msg {
            bytes += data.len() as u64;
            if let Some(view) = pencilbridge::protocol::parse_packet(&data) {
                match view {
                    pencilbridge::protocol::PacketView::Full { .. } => full_frames += 1,
                    pencilbridge::protocol::PacketView::Tile { .. } => tiles += 1,
                    pencilbridge::protocol::PacketView::Band { index, .. } => {
                        if index == 0 {
                            band_frames += 1;
                            last_band0 = true;
                        } else {
                            last_band0 = false;
                        }
                    }
                }
            }
        }
    }
    let elapsed = start.elapsed().as_secs_f64();
    let snap = shared.snapshot();
    println!(
        "  stream: {}x{}, {:.1} fps reported, {:.1} Mbps reported, encode {:.2} ms; client saw {} full + {} band-frames + {} tiles, {:.1} Mbps avg",
        snap.stream_width,
        snap.stream_height,
        snap.stream_fps,
        snap.bandwidth_mbps,
        snap.encode_ms,
        full_frames,
        band_frames,
        tiles,
        bytes as f64 * 8.0 / elapsed / 1_000_000.0
    );
    let _ = last_band0;
    show_mem("end of streaming");
    let _ = ws.close(None).await;
    drop(ws);
    tokio::time::sleep(Duration::from_millis(2600)).await;
    let snap = shared.snapshot();
    println!(
        "  after disconnect: sleeping={}, clients={}",
        snap.sleeping, snap.clients
    );
    show_mem("after idle sleep");
    shared.shutdown();
    tokio::time::sleep(Duration::from_millis(100)).await;
    show_mem("after shutdown");
}
