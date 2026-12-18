//! Fallback mouse backend for targets without a native implementation yet.

use std::sync::Arc;

use super::{MouseEvent, MouseSink};

pub struct UnsupportedSink;

impl MouseSink for UnsupportedSink {
    fn send(&self, _events: &[MouseEvent]) -> Result<(), String> {
        Err("mouse input injection is not implemented on this platform yet".to_owned())
    }

    fn virtual_screen(&self) -> (i32, i32, i32, i32) {
        (0, 0, 0, 0)
    }
}

pub fn default_sink() -> Arc<dyn MouseSink> {
    Arc::new(UnsupportedSink)
}
