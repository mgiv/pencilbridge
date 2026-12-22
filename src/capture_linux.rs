//! Linux X11 screen capture through GetImage.
//!
//! Connects to the X server named by DISPLAY and reads the selected monitor's
//! rectangle from the root window, converting the server's TrueColor pixels to
//! BGRA (BGRX). Works on X11 sessions and Xvfb; a native Wayland capture backend
//! (PipeWire/portal) can be added beside this module later.

use std::sync::Arc;

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt as _, ImageFormat, ImageOrder, Window};
use x11rb::rust_connection::RustConnection;

use crate::monitors::MonitorInfo;

pub struct CapturedBuffer {
    data: Vec<u8>,
}

impl CapturedBuffer {
    pub fn bytes(&self) -> &[u8] {
        &self.data
    }
}

#[derive(Clone, Copy, Debug)]
struct PixelLayout {
    msb_first: bool,
    bpp: u8,
    scanline_pad: u8,
    red_mask: u32,
    green_mask: u32,
    blue_mask: u32,
}

pub struct CaptureSession {
    conn: RustConnection,
    root: Window,
    monitor: MonitorInfo,
    layout: PixelLayout,
}

impl CaptureSession {
    pub fn new(monitor: &MonitorInfo) -> Result<Self, String> {
        if monitor.width == 0
            || monitor.height == 0
            || monitor.width > u16::MAX as u32
            || monitor.height > u16::MAX as u32
        {
            return Err(format!(
                "invalid X11 capture size {}x{}",
                monitor.width, monitor.height
            ));
        }
        let (conn, screen_num) = x11rb::connect(None)
            .map_err(|e| format!("cannot connect to X11 display (set DISPLAY; Wayland-only sessions are not supported yet): {e}"))?;
        let setup = conn.setup();
        let screen = setup
            .roots
            .get(screen_num)
            .ok_or_else(|| format!("X11 screen {screen_num} not found"))?;
        let root = screen.root;
        let depth = screen.root_depth;
        let format = setup.pixmap_formats.iter().find(|f| f.depth == depth);
        let bpp = format.map(|f| f.bits_per_pixel).unwrap_or(32);
        let scanline_pad = format
            .map(|f| f.scanline_pad)
            .unwrap_or(setup.bitmap_format_scanline_pad)
            .max(8);
        if bpp != 16 && bpp != 32 {
            return Err(format!(
                "unsupported X11 root pixel format: {bpp} bits per pixel (expected 16 or 32)"
            ));
        }
        let mut masks = None;
        'search: for allowed in &screen.allowed_depths {
            for visual in &allowed.visuals {
                if visual.visual_id == screen.root_visual {
                    masks = Some((visual.red_mask, visual.green_mask, visual.blue_mask));
                    break 'search;
                }
            }
        }
        let (red_mask, green_mask, blue_mask) =
            masks.unwrap_or((0x00FF_0000, 0x0000_FF00, 0x0000_00FF));
        let layout = PixelLayout {
            msb_first: setup.image_byte_order == ImageOrder::MSB_FIRST,
            bpp,
            scanline_pad,
            red_mask,
            green_mask,
            blue_mask,
        };
        Ok(Self {
            conn,
            root,
            monitor: monitor.clone(),
            layout,
        })
    }

    /// Read the monitor rectangle from the X11 root window as BGRA pixels.
    pub fn capture(&self) -> Result<Option<Arc<CapturedBuffer>>, String> {
        let reply = self
            .conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                self.root,
                self.monitor
                    .x
                    .clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16,
                self.monitor
                    .y
                    .clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16,
                self.monitor.width as u16,
                self.monitor.height as u16,
                u32::MAX,
            )
            .map_err(|e| format!("X11 GetImage request failed: {e}"))?
            .reply()
            .map_err(|e| format!("X11 GetImage failed: {e}"))?;
        let data = convert_to_bgra(
            reply.data,
            self.monitor.width,
            self.monitor.height,
            self.layout,
        )?;
        Ok(Some(Arc::new(CapturedBuffer { data })))
    }

    /// Current X11 root pointer position in root-window pixels, or None when
    /// the query fails. Read-only; used for cursor-hot tile scheduling.
    pub fn cursor_position(&self) -> Option<(i32, i32)> {
        let reply = self.conn.query_pointer(self.root).ok()?.reply().ok()?;
        Some((i32::from(reply.root_x), i32::from(reply.root_y)))
    }
}

impl std::fmt::Debug for CaptureSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CaptureSession")
            .field("monitor", &self.monitor.device)
            .field("layout", &self.layout)
            .finish()
    }
}

fn channel_to_u8(raw: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let bits = (mask >> shift).count_ones();
    let value = (raw & mask) >> shift;
    if bits >= 8 {
        (value >> (bits - 8)) as u8
    } else {
        let max = (1u32 << bits) - 1;
        ((value * 255 + max / 2) / max) as u8
    }
}

fn convert_to_bgra(
    data: Vec<u8>,
    width: u32,
    height: u32,
    layout: PixelLayout,
) -> Result<Vec<u8>, String> {
    let w = width as usize;
    let h = height as usize;
    let needed = w
        .checked_mul(h)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| "X11 capture dimensions overflow".to_owned())?;
    // Fast path: standard 32-bit little-endian BGRX root visual, already in the
    // layout JPEG encoding expects.
    if layout.bpp == 32
        && !layout.msb_first
        && layout.red_mask == 0x00FF_0000
        && layout.green_mask == 0x0000_FF00
        && layout.blue_mask == 0x0000_00FF
    {
        if data.len() < needed {
            return Err(format!(
                "X11 image is short: {} bytes for {}x{}",
                data.len(),
                width,
                height
            ));
        }
        let mut data = data;
        data.truncate(needed);
        return Ok(data);
    }
    let bytes_per_px = layout.bpp as usize / 8;
    let pad_bits = layout.scanline_pad.max(8) as usize;
    let row_bits = w * layout.bpp as usize;
    let row_stride = row_bits.div_ceil(pad_bits) * (pad_bits / 8);
    if data.len() < row_stride.saturating_mul(h) {
        return Err(format!(
            "X11 image is short: {} bytes for {}x{} ({} bpp)",
            data.len(),
            width,
            height,
            layout.bpp
        ));
    }
    let mut out = vec![0u8; needed];
    for y in 0..h {
        let row = &data[y * row_stride..y * row_stride + w * bytes_per_px];
        for x in 0..w {
            let off = x * bytes_per_px;
            let raw = if bytes_per_px == 4 {
                let b = [row[off], row[off + 1], row[off + 2], row[off + 3]];
                if layout.msb_first {
                    u32::from_be_bytes(b)
                } else {
                    u32::from_le_bytes(b)
                }
            } else {
                let b = [row[off], row[off + 1]];
                let v = if layout.msb_first {
                    u16::from_be_bytes(b)
                } else {
                    u16::from_le_bytes(b)
                };
                u32::from(v)
            };
            let r = channel_to_u8(raw, layout.red_mask);
            let g = channel_to_u8(raw, layout.green_mask);
            let b = channel_to_u8(raw, layout.blue_mask);
            let i = (y * w + x) * 4;
            out[i] = b;
            out[i + 1] = g;
            out[i + 2] = r;
            out[i + 3] = 255;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_bgrx_fast_path_and_rgb565() {
        let bgrx = PixelLayout {
            msb_first: false,
            bpp: 32,
            scanline_pad: 32,
            red_mask: 0x00FF_0000,
            green_mask: 0x0000_FF00,
            blue_mask: 0x0000_00FF,
        };
        // The fourth byte is ignored by the BGRX JPEG encoder, so the fast
        // path passes the 32-bit X11 words through untouched.
        let out = convert_to_bgra(vec![10, 20, 30, 0, 40, 50, 60, 0], 2, 1, bgrx).unwrap();
        assert_eq!(out, vec![10, 20, 30, 0, 40, 50, 60, 0]);

        let rgb565 = PixelLayout {
            msb_first: false,
            bpp: 16,
            scanline_pad: 32,
            red_mask: 0xF800,
            green_mask: 0x07E0,
            blue_mask: 0x001F,
        };
        // Little-endian RGB565: 0xF800 (red) = 00 F8, 0xFFFF (white) = FF FF.
        let out = convert_to_bgra(vec![0x00, 0xF8, 0xFF, 0xFF], 2, 1, rgb565).unwrap();
        assert_eq!(&out[0..4], &[0, 0, 255, 255]);
        assert_eq!(&out[4..8], &[255, 255, 255, 255]);

        // MSB-first 32-bit with standard masks swaps byte order back to BGRA.
        let msb = PixelLayout {
            msb_first: true,
            ..bgrx
        };
        let out = convert_to_bgra(vec![0, 30, 20, 10], 1, 1, msb).unwrap();
        assert_eq!(out, vec![10, 20, 30, 255]);
    }

    #[test]
    fn x11_capture_works_on_an_isolated_test_display() {
        // Read-only capture; still gated so CI/developers opt in to an Xvfb/X11 DISPLAY.
        if std::env::var("PENCILBRIDGE_X11_TESTS").as_deref() != Ok("1") {
            return;
        }
        let monitors = crate::monitors::enumerate();
        assert!(!monitors.is_empty());
        let monitor = monitors[0].clone();
        assert!(monitor.width > 0 && monitor.height > 0);
        let session = CaptureSession::new(&monitor).expect("X11 capture session");
        let frame = session
            .capture()
            .expect("capture request")
            .expect("captured frame");
        assert_eq!(
            frame.bytes().len(),
            (monitor.width * monitor.height * 4) as usize
        );
        let second = session
            .capture()
            .expect("second capture")
            .expect("second frame");
        assert_eq!(second.bytes().len(), frame.bytes().len());
    }
}
