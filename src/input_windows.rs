//! Windows mouse injection through SendInput.

use std::sync::Arc;

use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_MOUSE, MOUSEINPUT, SendInput,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

use super::{MouseEvent, MouseSink};

/// Real Windows SendInput backend. Event flags are the portable FLAG_* values,
/// whose numeric values match MOUSEEVENTF_*.
pub struct SendInputSink;

impl MouseSink for SendInputSink {
    fn send(&self, events: &[MouseEvent]) -> Result<(), String> {
        if events.is_empty() {
            return Ok(());
        }
        let inputs: Vec<INPUT> = events
            .iter()
            .map(|e| INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: e.dx,
                        dy: e.dy,
                        mouseData: 0,
                        dwFlags: e.flags,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            })
            .collect();
        let sent = unsafe {
            SendInput(
                inputs.len() as u32,
                inputs.as_ptr(),
                std::mem::size_of::<INPUT>() as i32,
            )
        };
        if sent as usize == inputs.len() {
            Ok(())
        } else {
            Err(format!(
                "SendInput injected {sent} of {} events",
                inputs.len()
            ))
        }
    }

    fn virtual_screen(&self) -> (i32, i32, i32, i32) {
        unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            )
        }
    }
}

pub fn default_sink() -> Arc<dyn MouseSink> {
    Arc::new(SendInputSink)
}
