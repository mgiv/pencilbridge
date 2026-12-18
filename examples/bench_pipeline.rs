//! Synthetic full-pipeline throughput benchmark (no window, no capture):
//! publishes realistic 1080p/1440p desktop-like frames into the real encoder
//! pipeline and measures per-frame latency for full frames (banded vs legacy
//! single JPEG) and for small single-tile updates.
//!
//! Usage: cargo run --release --example bench_pipeline

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use pencilbridge::app::{AppShared, Quality};
use pencilbridge::monitors::MonitorInfo;
use pencilbridge::protocol::{PacketView, parse_packet};
use pencilbridge::stream::{BAND_COUNT, EncodedPacket, run_pipeline};

fn make_desktop(w: usize, h: usize) -> Vec<u8> {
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
    // Window + dense text-like strokes so JPEG has realistic high-frequency work.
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

/// Realistic frame shifted horizontally by shift pixels (every tile changes).
fn shifted_frame(base: &[u8], w: usize, h: usize, shift: usize) -> Vec<u8> {
    let row_bytes = w * 4;
    let s = (shift % w) * 4;
    let mut out = vec![0u8; base.len()];
    if s == 0 {
        out.copy_from_slice(base);
        return out;
    }
    for y in 0..h {
        let src = &base[y * row_bytes..(y + 1) * row_bytes];
        let dst = &mut out[y * row_bytes..(y + 1) * row_bytes];
        dst[..row_bytes - s].copy_from_slice(&src[s..]);
        dst[row_bytes - s..].copy_from_slice(&src[..s]);
    }
    out
}

fn drain_until_complete(
    rx: &mut tokio::sync::broadcast::Receiver<Arc<EncodedPacket>>,
    frame_id: u64,
    expect_bands: Option<usize>,
    timeout: Duration,
) -> (usize, usize, usize) {
    // returns (packet_count, total_bytes, full_or_band_packets)
    let start = Instant::now();
    let mut packets = 0usize;
    let mut bytes = 0usize;
    let mut full_like = 0usize;
    while start.elapsed() < timeout {
        match rx.try_recv() {
            Ok(pkt) => {
                if pkt.frame_id != frame_id {
                    continue;
                }
                packets += 1;
                bytes += pkt.bytes.len();
                if let Some(view) = parse_packet(pkt.bytes.as_ref()) {
                    match view {
                        PacketView::Full { .. } => {
                            full_like += 1;
                            if expect_bands.is_none() {
                                return (packets, bytes, full_like);
                            }
                        }
                        PacketView::Band { index, count, .. } => {
                            full_like += 1;
                            if expect_bands == Some(count as usize)
                                && index as usize + 1 == count as usize
                            {
                                return (packets, bytes, full_like);
                            }
                        }
                        PacketView::Tile { .. } => {
                            if expect_bands.is_none() {
                                return (packets, bytes, full_like);
                            }
                        }
                    }
                }
            }
            Err(tokio::sync::broadcast::error::TryRecvError::Empty) => {
                std::thread::sleep(Duration::from_micros(100))
            }
            Err(_) => break,
        }
    }
    (packets, bytes, full_like)
}

fn run_case(label: &str, w: u32, h: u32, quality: Quality, banded: bool) {
    let shared = AppShared::new_live(
        vec![MonitorInfo {
            index: 0,
            device: "TEST".into(),
            x: 0,
            y: 0,
            width: w,
            height: h,
            primary: true,
        }],
        "BENCH1".into(),
        0,
        "127.0.0.1".into(),
        quality,
        0,
        false,
    );
    shared.set_ui_visible(false); // isolate stream pipeline work from mirror previews
    if banded {
        shared.clients.store(1, Ordering::Relaxed);
        shared.band_clients.store(1, Ordering::Relaxed);
    }
    let mut rx = shared.stream_tx.subscribe();
    let pipe = shared.clone();
    let handle = std::thread::spawn(move || run_pipeline(pipe));

    let base = make_desktop(w as usize, h as usize);
    let expect_bands = if banded && h >= pencilbridge::stream::BAND_MIN_HEIGHT {
        Some(BAND_COUNT)
    } else {
        None
    };

    // Warm up the first full frame.
    let first = shared.frames.publish(w, h, base.clone());
    let _ = drain_until_complete(&mut rx, first.seq, expect_bands, Duration::from_secs(3));

    // Full-frame latency: each frame shifts the desktop by a few pixels so all
    // tiles change and the encoder emits a complete frame.
    let frames = 24usize;
    let mut full_total = 0.0f64;
    let mut full_bytes = 0usize;
    let mut full_packets = 0usize;
    for i in 1..=frames {
        let frame = shifted_frame(&base, w as usize, h as usize, i * 3 + 1);
        // Re-arm a keyframe so the complete-frame encode path runs on every
        // iteration; rapid-motion full frames use the exact same encoder.
        shared.frames.request_keyframe();
        let t = Instant::now();
        let published = shared.frames.publish(w, h, frame);
        let (packets, bytes, _) =
            drain_until_complete(&mut rx, published.seq, expect_bands, Duration::from_secs(5));
        full_total += t.elapsed().as_secs_f64() * 1000.0;
        full_bytes += bytes;
        full_packets += packets;
    }
    let full_ms = full_total / frames as f64;

    // Tile latency: modify an 8x8 block inside tile 0 on a copy of the base.
    let tiles = 30usize;
    let mut tile_total = 0.0f64;
    let mut tile_bytes = 0usize;
    let mut tile_packets = 0usize;
    let mut current = base.clone();
    // Reset the encoder's sent baseline to base so the first small change is a
    // single-tile update rather than a full frame.
    shared.frames.request_keyframe();
    let baseline = shared.frames.publish(w, h, current.clone());
    let _ = drain_until_complete(&mut rx, baseline.seq, expect_bands, Duration::from_secs(3));
    for i in 0..tiles {
        // Clone and mutate before starting the timer so only the publish and
        // encoder tick are measured.
        let x = 16 + (i % 8) * 8;
        let shade = 40 + (i * 7 % 200) as u8;
        let mut to_publish = current.clone();
        for buf in [&mut to_publish, &mut current] {
            for y in 16..24usize {
                let off = (y * w as usize + x) * 4;
                buf[off] = shade;
                buf[off + 1] = 255 - shade;
                buf[off + 2] = 128;
                buf[off + 3] = 255;
            }
        }
        let t = Instant::now();
        let published = shared.frames.publish(w, h, to_publish);
        let (packets, bytes, _) =
            drain_until_complete(&mut rx, published.seq, None, Duration::from_secs(2));
        tile_total += t.elapsed().as_secs_f64() * 1000.0;
        tile_bytes += bytes;
        tile_packets += packets;
    }
    let tile_ms = tile_total / tiles as f64;

    println!(
        "{label}: full-frame {full_ms:.2} ms ({:.0} fps ceiling, {:.1} Mbps at that rate, {:.0} packets/frame, {:.0} KB/frame) | tile {tile_ms:.2} ms ({:.0} tiles/s, {:.0} packets, {:.1} KB)",
        1000.0 / full_ms,
        full_bytes as f64 * 8.0 / (full_ms * frames as f64 * 1000.0),
        full_packets as f64 / frames as f64,
        full_bytes as f64 / frames as f64 / 1024.0,
        1000.0 / tile_ms,
        tile_packets as f64 / tiles as f64,
        tile_bytes as f64 / tiles as f64 / 1024.0
    );
    shared.shutdown();
    handle.join().unwrap();
}

fn main() {
    run_case(
        "Crisp 1080p  banded (v2 client)",
        1920,
        1080,
        Quality::Crisp,
        true,
    );
    run_case(
        "Crisp 1080p  legacy single JPEG",
        1920,
        1080,
        Quality::Crisp,
        false,
    );
    run_case(
        "Balanced 1440x810 banded (v2 client)",
        1920,
        1080,
        Quality::Balanced,
        true,
    );
    run_case(
        "Balanced 1440x810 legacy single JPEG",
        1920,
        1080,
        Quality::Balanced,
        false,
    );
    run_case(
        "Saver 1024x576 banded (v2 client)",
        1920,
        1080,
        Quality::Saver,
        true,
    );
}
