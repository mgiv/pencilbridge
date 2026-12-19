//! Headless synthetic end-to-end latency benchmark: measures the time from
//! publishing a captured desktop frame to a real v2 WebSocket client receiving
//! the encoded packets, including change detection, scheduling, JPEG encoding
//! and the axum WebSocket path. No window, capture, pointer movement or input
//! injection is involved.
//!
//! Usage: cargo run --release --example bench_latency -- [all|crisp|balanced|saver] [rounds]

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use pencilbridge::app::{AppShared, Quality, fit_dimensions};
use pencilbridge::monitors::MonitorInfo;
use pencilbridge::protocol::{PacketView, parse_packet};
use pencilbridge::scheduler::TILE_SIZE;
use pencilbridge::stream::run_pipeline;
use tokio_tungstenite::tungstenite::Message;

const W: u32 = 1920;
const H: u32 = 1080;

fn make_desktop() -> Vec<u8> {
    let (w, h) = (W as usize, H as usize);
    let mut v = vec![0u8; w * h * 4];
    let mut seed: u32 = 0x1234_5678;
    let mut rnd = || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed
    };
    for y in 0..h {
        for x in 0..w {
            let i = (y * w + x) * 4;
            let n = (rnd() & 7) as u8;
            v[i] = (58 + ((x + y) * 30 / (w + h)) as u8).saturating_add(n);
            v[i + 1] = (36 + (y * 34 / h) as u8).saturating_add(n);
            v[i + 2] = (30 + (x * 40 / w) as u8).saturating_add(n);
            v[i + 3] = 255;
        }
    }
    for y in 80..h - 60 {
        for x in 100..w - 120 {
            let i = (y * w + x) * 4;
            v[i] = 238;
            v[i + 1] = 240;
            v[i + 2] = 246;
        }
    }
    for line in 0..40usize {
        let ly = 140 + line * 20;
        if ly + 12 >= h {
            break;
        }
        for x in (130..w - 180).step_by(9) {
            let i = (ly * w + x) * 4;
            let c = match (x / 9 + line) % 5 {
                0 => [40, 40, 210, 255],
                1 => [180, 60, 40, 255],
                2 => [40, 150, 80, 255],
                3 => [160, 90, 200, 255],
                _ => [30, 30, 40, 255],
            };
            for k in 0..6 {
                let j = i + k * 4;
                if j + 4 <= v.len() {
                    v[j] = c[0];
                    v[j + 1] = c[1];
                    v[j + 2] = c[2];
                    v[j + 3] = 255;
                }
            }
        }
    }
    v
}

fn fill_block(buf: &mut [u8], x: usize, y: usize, w: usize, h: usize, shade: u8) {
    for yy in y..y + h {
        for xx in x..x + w {
            let off = (yy * W as usize + xx) * 4;
            buf[off] = shade;
            buf[off + 1] = 255u8.wrapping_sub(shade);
            buf[off + 2] = 128;
            buf[off + 3] = 255;
        }
    }
}

fn shifted_frame(base: &[u8], shift: usize) -> Vec<u8> {
    let w = W as usize;
    let row_bytes = w * 4;
    let s = (shift % w) * 4;
    let mut out = vec![0u8; base.len()];
    for y in 0..H as usize {
        let src = &base[y * row_bytes..(y + 1) * row_bytes];
        let dst = &mut out[y * row_bytes..(y + 1) * row_bytes];
        dst[..row_bytes - s].copy_from_slice(&src[s..]);
        dst[row_bytes - s..].copy_from_slice(&src[..s]);
    }
    out
}

type BenchWs =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

struct Client {
    ws: BenchWs,
}

impl Client {
    async fn next_binary(&mut self) -> Vec<u8> {
        loop {
            let msg = tokio::time::timeout(Duration::from_secs(5), self.ws.next())
                .await
                .expect("timed out waiting for stream packet")
                .expect("websocket ended")
                .expect("websocket error");
            match msg {
                Message::Binary(data) => return data.to_vec(),
                Message::Text(_) | Message::Ping(_) | Message::Pong(_) => continue,
                other => panic!("unexpected websocket message: {other:?}"),
            }
        }
    }

    async fn next_text(&mut self) -> String {
        loop {
            let msg = tokio::time::timeout(Duration::from_secs(5), self.ws.next())
                .await
                .expect("timed out waiting for hello")
                .expect("websocket ended")
                .expect("websocket error");
            match msg {
                Message::Text(text) => return text.to_string(),
                Message::Binary(_) | Message::Ping(_) | Message::Pong(_) => continue,
                other => panic!("unexpected websocket message: {other:?}"),
            }
        }
    }

    async fn drain_complete_frame(&mut self) -> (usize, usize, usize) {
        let mut packets = 0usize;
        let mut tile_packets = 0usize;
        let mut bytes = 0usize;
        loop {
            let data = self.next_binary().await;
            bytes += data.len();
            packets += 1;
            match parse_packet(&data).expect("valid packet") {
                PacketView::Full { .. } => break,
                PacketView::Band { index, count, .. } => {
                    if index + 1 == count {
                        break;
                    }
                }
                PacketView::Tile { .. } => tile_packets += 1,
            }
        }
        (packets, tile_packets, bytes)
    }
}

fn pct(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn summarize(label: &str, mut samples: Vec<f64>, note: &str) {
    samples.sort_by(|a, b| a.total_cmp(b));
    let mean = samples.iter().sum::<f64>() / samples.len().max(1) as f64;
    println!(
        "  {label:<24} p50 {:6.2} ms | p95 {:6.2} ms | p99 {:6.2} ms | max {:6.2} ms | mean {:6.2} ms  {note}",
        pct(&samples, 0.50),
        pct(&samples, 0.95),
        pct(&samples, 0.99),
        samples.last().copied().unwrap_or(0.0),
        mean,
    );
}

async fn run(quality: Quality, rounds: usize) {
    let (sw, sh) = fit_dimensions(W, H, quality.max_width(), quality.max_height());
    let sx = W as f64 / sw as f64;
    let sy = H as f64 / sh as f64;
    let cols = sw.div_ceil(TILE_SIZE);
    let rows = sh.div_ceil(TILE_SIZE);

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).expect("nonblocking");
    let shared: Arc<AppShared> = AppShared::new_live(
        vec![MonitorInfo {
            index: 0,
            device: "BENCH".into(),
            x: 0,
            y: 0,
            width: W,
            height: H,
            primary: true,
        }],
        "TESTAB".into(),
        port,
        "127.0.0.1".into(),
        quality,
        0,
        false,
    );
    shared.set_ui_visible(false);
    shared
        .idle_sleep_after_ms
        .store(u64::MAX / 4, Ordering::Relaxed);
    let server_shared = shared.clone();
    let server_task = tokio::spawn(async move {
        let _ = pencilbridge::server::serve(listener, server_shared).await;
    });
    let pipeline_shared = shared.clone();
    let pipeline = std::thread::Builder::new()
        .name("pb-stream".into())
        .spawn(move || run_pipeline(pipeline_shared))
        .expect("spawn pipeline");

    let url = format!("ws://127.0.0.1:{port}/ws?k=TESTAB&v=2");
    let (ws, _) = tokio_tungstenite::connect_async(url)
        .await
        .expect("ws connect");
    let mut client = Client { ws };
    let hello = client.next_text().await;
    assert!(hello.contains("hello"), "unexpected hello: {hello}");

    println!(
        "quality {}: stream {}x{}, tile {} px, {} rounds",
        quality.label(),
        sw,
        sh,
        TILE_SIZE,
        rounds
    );

    let base = make_desktop();
    let mut current = base.clone();
    let _ = shared.frames.publish(W, H, current.clone());
    let _ = client.drain_complete_frame().await;

    // Source coordinate for the centre of destination tile (col,row).
    let tile_src_center = |col: usize, row: usize| -> (usize, usize) {
        assert!(
            col < cols as usize && row < rows as usize,
            "tile out of range"
        );
        let tx = col as u32 * TILE_SIZE;
        let ty = row as u32 * TILE_SIZE;
        let tw = (sw - tx).min(TILE_SIZE);
        let th = (sh - ty).min(TILE_SIZE);
        let cx = ((tx as f64 + tw as f64 / 2.0) * sx).round() as usize;
        let cy = ((ty as f64 + th as f64 / 2.0) * sy).round() as usize;
        (cx, cy)
    };
    let single_col = 4usize.min(cols as usize - 1);
    let single_row = 4usize.min(rows as usize - 1);
    let burst_row = 3usize.min(rows as usize - 1);
    let burst_cols: Vec<usize> = (3..7).filter(|&c| c < cols as usize).collect();

    // Warm up encoder threads and the client path.
    for i in 0..8usize {
        let (cx, cy) = tile_src_center(single_col, single_row);
        let mut next = current.clone();
        let shade = (40 + i * 17) as u8;
        fill_block(&mut next, cx - 4, cy - 4, 8, 8, shade);
        fill_block(&mut current, cx - 4, cy - 4, 8, 8, shade);
        let _ = shared.frames.publish(W, H, next);
        let data = client.next_binary().await;
        assert!(matches!(parse_packet(&data), Some(PacketView::Tile { .. })));
    }

    // 1. Single dirty tile (typical pen stroke sample).
    let mut single = Vec::with_capacity(rounds);
    for i in 0..rounds {
        let (cx, cy) = tile_src_center(single_col, single_row);
        let mut next = current.clone();
        let shade = (30 + (i * 29) % 210) as u8;
        fill_block(&mut next, cx - 4, cy - 4, 8, 8, shade);
        fill_block(&mut current, cx - 4, cy - 4, 8, 8, shade);
        let t0 = Instant::now();
        let published = shared.frames.publish(W, H, next);
        let data = client.next_binary().await;
        single.push(t0.elapsed().as_secs_f64() * 1000.0);
        match parse_packet(&data) {
            Some(PacketView::Tile { index, .. }) => {
                assert_eq!(
                    index as usize,
                    single_row * cols as usize + single_col,
                    "unexpected tile index"
                );
            }
            other => panic!(
                "expected tile packet, got {:?} (frame {})",
                other, published.seq
            ),
        }
    }
    summarize("single tile", single, "publish -> client");

    // 2. Adjacent dirty tiles (pen move spanning tile edges).
    let burst_rounds = (rounds / 2).max(20);
    let mut burst_first = Vec::with_capacity(burst_rounds);
    let mut burst_last = Vec::with_capacity(burst_rounds);
    for i in 0..burst_rounds {
        let mut next = current.clone();
        let shade = (30 + (i * 41 + 11) % 210) as u8;
        let mut expected = Vec::new();
        for &col in &burst_cols {
            let (cx, cy) = tile_src_center(col, burst_row);
            fill_block(&mut next, cx - 4, cy - 4, 8, 8, shade);
            fill_block(&mut current, cx - 4, cy - 4, 8, 8, shade);
            expected.push(burst_row * cols as usize + col);
        }
        let t0 = Instant::now();
        let _ = shared.frames.publish(W, H, next);
        let mut seen = Vec::new();
        while seen.len() < expected.len() {
            let data = client.next_binary().await;
            let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
            if seen.is_empty() {
                burst_first.push(elapsed);
            }
            match parse_packet(&data) {
                Some(PacketView::Tile { index, .. }) => seen.push(index as usize),
                other => panic!("expected tile packets, got {:?}", other),
            }
        }
        burst_last.push(t0.elapsed().as_secs_f64() * 1000.0);
        expected.sort();
        seen.sort();
        assert_eq!(seen, expected, "unexpected dirty tile set");
    }
    summarize("burst: first packet", burst_first, "publish -> first tile");
    summarize("burst: complete", burst_last, "publish -> all tiles");

    // 3. Complete-frame bands (keyframe / rapid screen change).
    let full_rounds = (rounds / 3).max(15);
    let mut band_first = Vec::with_capacity(full_rounds);
    let mut band_last = Vec::with_capacity(full_rounds);
    let mut band_packets = 0usize;
    let mut band_bytes = 0usize;
    for i in 0..full_rounds {
        let shifted = shifted_frame(&base, i * 3 + 1);
        shared.frames.request_keyframe();
        let t0 = Instant::now();
        let _ = shared.frames.publish(W, H, shifted);
        let mut seen = 0usize;
        let mut count = 0usize;
        loop {
            let data = client.next_binary().await;
            let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
            band_bytes += data.len();
            band_packets += 1;
            match parse_packet(&data) {
                Some(PacketView::Full { .. }) => {
                    if seen == 0 {
                        band_first.push(elapsed);
                    }
                    seen += 1;
                    break;
                }
                Some(PacketView::Band {
                    index, count: c, ..
                }) => {
                    if seen == 0 {
                        band_first.push(elapsed);
                    }
                    count = c as usize;
                    seen += 1;
                    if index as usize + 1 == c as usize {
                        break;
                    }
                }
                other => panic!("expected full/band packets, got {:?}", other),
            }
        }
        band_last.push(t0.elapsed().as_secs_f64() * 1000.0);
        assert!(count == 0 || seen == count, "incomplete band frame");
    }
    summarize(
        "full frame: first",
        band_first,
        "publish -> first band/JPEG",
    );
    summarize(
        "full frame: complete",
        band_last,
        "publish -> last band/JPEG",
    );
    println!(
        "  full-frame packets avg {:.1}, avg size {:.0} KB",
        band_packets as f64 / full_rounds as f64,
        band_bytes as f64 / full_rounds as f64 / 1024.0
    );

    // 4. Complete frames while the desktop mirror preview is visible. The
    // preview is throttled to 5 Hz and built off the stream hot path.
    shared.set_ui_visible(true);
    shared.frames.request_keyframe();
    let _ = shared.frames.publish(W, H, base.clone());
    let _ = client.drain_complete_frame().await;
    tokio::time::sleep(Duration::from_millis(40)).await;

    let mut preview_skipped = Vec::new();
    for i in 0..6usize {
        let shifted = shifted_frame(&base, i * 5 + 2);
        shared.frames.request_keyframe();
        let t0 = Instant::now();
        let _ = shared.frames.publish(W, H, shifted);
        loop {
            let data = client.next_binary().await;
            match parse_packet(&data) {
                Some(PacketView::Full { .. }) => break,
                Some(PacketView::Band { index, count, .. }) => {
                    if index + 1 == count {
                        break;
                    }
                }
                other => panic!("expected full/band packets, got {:?}", other),
            }
        }
        preview_skipped.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    summarize(
        "visible preview: skipped",
        preview_skipped,
        "5 Hz throttle, no preview work",
    );

    let mut preview_due = Vec::new();
    for i in 0..4usize {
        tokio::time::sleep(Duration::from_millis(210)).await;
        let shifted = shifted_frame(&base, i * 7 + 3);
        shared.frames.request_keyframe();
        let t0 = Instant::now();
        let _ = shared.frames.publish(W, H, shifted);
        loop {
            let data = client.next_binary().await;
            match parse_packet(&data) {
                Some(PacketView::Full { .. }) => break,
                Some(PacketView::Band { index, count, .. }) => {
                    if index + 1 == count {
                        break;
                    }
                }
                other => panic!("expected full/band packets, got {:?}", other),
            }
        }
        preview_due.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    summarize(
        "visible preview: due",
        preview_due,
        "preview built after packets queued",
    );

    shared.shutdown();
    drop(client);
    let _ = pipeline.join();
    server_task.abort();
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let mut args = std::env::args().skip(1);
    let quality_arg = args.next().unwrap_or_else(|| "all".into());
    let rounds: usize = args.next().and_then(|s| s.parse().ok()).unwrap_or(120);
    let qualities: Vec<Quality> = match quality_arg.to_ascii_lowercase().as_str() {
        "saver" => vec![Quality::Saver],
        "balanced" => vec![Quality::Balanced],
        "crisp" => vec![Quality::Crisp],
        "all" => vec![Quality::Crisp, Quality::Balanced, Quality::Saver],
        other => panic!("unknown quality {other:?}"),
    };
    for quality in qualities {
        run(quality, rounds).await;
    }
}
