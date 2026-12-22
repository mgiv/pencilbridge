//! Placeholder capture backend for targets without a native implementation.
//! Enumerating monitors succeeds with a placeholder, but capture reports an error.

use std::sync::Arc;

pub struct CapturedBuffer {
    data: Vec<u8>,
}

impl CapturedBuffer {
    pub fn bytes(&self) -> &[u8] {
        &self.data
    }
}

pub struct CaptureSession;

impl CaptureSession {
    pub fn new(_monitor: &crate::monitors::MonitorInfo) -> Result<Self, String> {
        Err("screen capture is not implemented on this platform yet (Windows and Linux/X11 are supported)".to_owned())
    }

    pub fn capture(&self) -> Result<Option<Arc<CapturedBuffer>>, String> {
        Err("screen capture is not implemented on this platform yet".to_owned())
    }

    pub fn cursor_position(&self) -> Option<(i32, i32)> {
        None
    }
}
