//! Windows GDI screen capture: direct-to-DIB BitBlt on a pooled surface.
//!
//! BitBlt + the cursor draw write straight into a pooled top-down 32-bit DIB
//! section, so there is no GetDIBits copy and no per-frame allocation. Buffers
//! that are not in flight live in a tiny pool and are freed when the display
//! changes or the pipeline sleeps.

use std::mem::size_of;
use std::ptr;
use std::slice;
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HANDLE, POINT};
use windows_sys::Win32::Graphics::Gdi::{
    BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HBITMAP, HDC, HGDIOBJ, ReleaseDC, SRCCOPY,
    SelectObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, DI_NORMAL, DrawIconEx, GetCursorInfo, GetIconInfo, ICONINFO,
};

use crate::monitors::MonitorInfo;

/// A pooled top-down 32-bit top-down DIB section selected into its own memory
/// DC. BitBlt draws directly into the mapped pixels.
struct CaptureBuffer {
    mem_dc: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    len: usize,
    width: u32,
    height: u32,
}

// The raw pixel pointer is only mutated through GDI on a freshly acquired,
// uniquely owned surface. Once published, every holder only reads the pixels.
unsafe impl Send for CaptureBuffer {}
unsafe impl Sync for CaptureBuffer {}

impl CaptureBuffer {
    fn new(screen_dc: HDC, width: u32, height: u32) -> Result<Self, String> {
        let w = width.max(2);
        let h = height.max(2);
        unsafe {
            let mem_dc = CreateCompatibleDC(screen_dc);
            if mem_dc.is_null() {
                return Err("CreateCompatibleDC failed".into());
            }
            let mut bmi = BITMAPINFO::default();
            bmi.bmiHeader = BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32), // top-down rows
                biPlanes: 1,
                biBitCount: 32,
                biCompression: 0, // BI_RGB
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            };
            let mut bits: *mut core::ffi::c_void = ptr::null_mut();
            let bmp = CreateDIBSection(
                screen_dc,
                &bmi,
                DIB_RGB_COLORS,
                &mut bits,
                ptr::null_mut::<core::ffi::c_void>() as HANDLE,
                0,
            );
            if bmp.is_null() || bits.is_null() {
                if !bmp.is_null() {
                    DeleteObject(bmp);
                }
                DeleteDC(mem_dc);
                return Err("CreateDIBSection failed".into());
            }
            let old = SelectObject(mem_dc, bmp);
            if old.is_null() {
                DeleteObject(bmp);
                DeleteDC(mem_dc);
                return Err("SelectObject failed".into());
            }
            Ok(Self {
                mem_dc,
                bmp,
                old,
                bits: bits as *mut u8,
                len: w as usize * h as usize * 4,
                width: w,
                height: h,
            })
        }
    }

    fn blit(&mut self, screen_dc: HDC, monitor: &MonitorInfo) -> Result<(), String> {
        let w = self.width as i32;
        let h = self.height as i32;
        unsafe {
            let ok = BitBlt(
                self.mem_dc,
                0,
                0,
                w,
                h,
                screen_dc,
                monitor.x,
                monitor.y,
                SRCCOPY | CAPTUREBLT,
            );
            if ok == 0 {
                return Err(format!(
                    "BitBlt failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
            draw_cursor(self.mem_dc, monitor.x, monitor.y, w, h);
        }
        Ok(())
    }

    fn bytes(&self) -> &[u8] {
        unsafe { slice::from_raw_parts(self.bits, self.len) }
    }
}

impl Drop for CaptureBuffer {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.mem_dc, self.old);
            DeleteObject(self.bmp);
            DeleteDC(self.mem_dc);
        }
    }
}

struct SurfacePoolState {
    free: Vec<CaptureBuffer>,
    created: usize,
}

/// Fixed-size pool of capture surfaces. A surface returns to the pool when the
/// last Arc (capture reference, hub latest, or in-flight pipeline frame) drops.
struct SurfacePool {
    state: Mutex<SurfacePoolState>,
    cv: Condvar,
    max: usize,
    width: u32,
    height: u32,
}

/// Owns one pooled capture surface and returns it to the pool on drop.
pub struct CapturedBuffer {
    pool: Weak<SurfacePool>,
    buf: Option<CaptureBuffer>,
}

unsafe impl Send for CapturedBuffer {}
unsafe impl Sync for CapturedBuffer {}

impl CapturedBuffer {
    pub fn bytes(&self) -> &[u8] {
        self.buf
            .as_ref()
            .expect("capture surface present until drop")
            .bytes()
    }
}

impl Drop for CapturedBuffer {
    fn drop(&mut self) {
        if let (Some(buf), Some(pool)) = (self.buf.take(), self.pool.upgrade()) {
            let mut st = pool.state.lock().unwrap_or_else(|e| e.into_inner());
            st.free.push(buf);
            drop(st);
            pool.cv.notify_one();
        }
    }
}

/// Two surfaces cover the previous-frame reference and the target being drawn.
/// While the encoder is still reading the previous frame, acquire waits briefly
/// for it to be returned; if it is still busy the tick is skipped (natural
/// backpressure) instead of allocating a third full-screen buffer.
const CAPTURE_POOL_SIZE: usize = 2;
const POOL_ACQUIRE_TIMEOUT: Duration = Duration::from_millis(12);

pub struct CaptureSession {
    screen_dc: HDC,
    pool: Arc<SurfacePool>,
    monitor: MonitorInfo,
}

impl CaptureSession {
    pub fn new(monitor: &MonitorInfo) -> Result<Self, String> {
        let width = monitor.width.max(2);
        let height = monitor.height.max(2);
        let screen_dc = unsafe { GetDC(ptr::null_mut()) };
        if screen_dc.is_null() {
            return Err("GetDC(NULL) returned null".into());
        }
        let pool = Arc::new(SurfacePool {
            state: Mutex::new(SurfacePoolState {
                free: Vec::with_capacity(CAPTURE_POOL_SIZE),
                created: 0,
            }),
            cv: Condvar::new(),
            max: CAPTURE_POOL_SIZE,
            width,
            height,
        });
        Ok(Self {
            screen_dc,
            pool,
            monitor: monitor.clone(),
        })
    }

    fn acquire(&self) -> Result<Option<Arc<CapturedBuffer>>, String> {
        let pool = &self.pool;
        let deadline = Instant::now() + POOL_ACQUIRE_TIMEOUT;
        let mut guard = pool.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(buf) = guard.free.pop() {
                drop(guard);
                return Ok(Some(Arc::new(CapturedBuffer {
                    pool: Arc::downgrade(pool),
                    buf: Some(buf),
                })));
            }
            if guard.created < pool.max {
                guard.created += 1;
                drop(guard);
                return match CaptureBuffer::new(self.screen_dc, pool.width, pool.height) {
                    Ok(buf) => Ok(Some(Arc::new(CapturedBuffer {
                        pool: Arc::downgrade(pool),
                        buf: Some(buf),
                    }))),
                    Err(e) => {
                        let mut st = pool.state.lock().unwrap_or_else(|e| e.into_inner());
                        st.created = st.created.saturating_sub(1);
                        drop(st);
                        pool.cv.notify_one();
                        Err(e)
                    }
                };
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            let (g, _) = pool
                .cv
                .wait_timeout(guard, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            guard = g;
        }
    }

    /// Acquire a pooled surface, BitBlt the monitor and composite the cursor.
    /// Returns Ok(None) when both pooled surfaces are still in flight.
    pub fn capture(&self) -> Result<Option<Arc<CapturedBuffer>>, String> {
        let Some(mut surface) = self.acquire()? else {
            return Ok(None);
        };
        let unique = Arc::get_mut(&mut surface)
            .ok_or_else(|| "capture surface was shared before drawing".to_owned())?;
        let buf = unique
            .buf
            .as_mut()
            .ok_or_else(|| "capture surface buffer is missing".to_owned())?;
        buf.blit(self.screen_dc, &self.monitor)?;
        Ok(Some(surface))
    }

    /// Current visible system cursor position in virtual-screen pixels
    /// (hotspot), or None when the cursor is hidden/unavailable. Read-only.
    pub fn cursor_position(&self) -> Option<(i32, i32)> {
        unsafe {
            let mut ci = CURSORINFO {
                cbSize: size_of::<CURSORINFO>() as u32,
                flags: 0,
                hCursor: ptr::null_mut(),
                ptScreenPos: POINT { x: 0, y: 0 },
            };
            if GetCursorInfo(&mut ci) == 0
                || (ci.flags & CURSOR_SHOWING) == 0
                || ci.hCursor.is_null()
            {
                return None;
            }
            Some((ci.ptScreenPos.x, ci.ptScreenPos.y))
        }
    }
}

impl Drop for CaptureSession {
    fn drop(&mut self) {
        unsafe {
            ReleaseDC(ptr::null_mut(), self.screen_dc);
        }
    }
}

/// Compose the OS cursor into the captured bitmap so the tablet mirror shows it.
unsafe fn draw_cursor(mem_dc: HDC, mon_x: i32, mon_y: i32, mon_w: i32, mon_h: i32) {
    unsafe {
        let mut ci = CURSORINFO {
            cbSize: size_of::<CURSORINFO>() as u32,
            flags: 0,
            hCursor: ptr::null_mut(),
            ptScreenPos: POINT { x: 0, y: 0 },
        };
        if GetCursorInfo(&mut ci) == 0 || (ci.flags & CURSOR_SHOWING) == 0 || ci.hCursor.is_null() {
            return;
        }
        let mut ii = ICONINFO::default();
        let (hot_x, hot_y) = if GetIconInfo(ci.hCursor, &mut ii) != 0 {
            let hx = ii.xHotspot as i32;
            let hy = ii.yHotspot as i32;
            if !ii.hbmColor.is_null() {
                DeleteObject(ii.hbmColor);
            }
            if !ii.hbmMask.is_null() {
                DeleteObject(ii.hbmMask);
            }
            (hx, hy)
        } else {
            (0, 0)
        };
        let x = ci.ptScreenPos.x - mon_x - hot_x;
        let y = ci.ptScreenPos.y - mon_y - hot_y;
        // Skip cursors fully outside the captured monitor.
        if x + 64 < 0 || y + 64 < 0 || x > mon_w || y > mon_h {
            return;
        }
        DrawIconEx(
            mem_dc,
            x,
            y,
            ci.hCursor,
            0,
            0,
            0,
            ptr::null_mut(),
            DI_NORMAL,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dib_capture_surfaces_blit_and_recycle() {
        // Small 64x64 read-only BitBlt from the primary display; moves no input.
        let monitor = MonitorInfo {
            index: 0,
            device: "TEST".into(),
            x: 0,
            y: 0,
            width: 64,
            height: 64,
            primary: true,
        };
        let session = CaptureSession::new(&monitor).expect("DIB capture session");
        let first = session
            .capture()
            .expect("first capture")
            .expect("first surface");
        let first_bits = first.bytes().as_ptr() as usize;
        let second = session
            .capture()
            .expect("second capture")
            .expect("second surface");
        let second_bits = second.bytes().as_ptr() as usize;
        assert_ne!(
            first_bits, second_bits,
            "pool creates a second surface while the first is held"
        );
        // Pool has two surfaces; a third capture waits briefly and returns None.
        assert!(session.capture().expect("third capture").is_none());
        drop(first);
        let recycled = session
            .capture()
            .expect("recycled capture")
            .expect("recycled surface");
        assert_eq!(
            recycled.bytes().as_ptr() as usize,
            first_bits,
            "dropped surface returns to the pool"
        );
        drop(recycled);
        drop(second);
        let a = session.capture().unwrap().unwrap();
        let b = session.capture().unwrap().unwrap();
        assert_ne!(a.bytes().as_ptr(), b.bytes().as_ptr());
        assert_eq!(a.bytes().len(), 64 * 64 * 4);
    }
}
