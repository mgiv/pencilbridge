//! Linux mouse injection through the X11 XTest extension.
//!
//! This backend targets X11 sessions (including XWayland for X11 clients). A
//! pure Wayland session has no XTest root pointer; a Wayland/libei backend can
//! be added beside this one later.

use std::sync::{Arc, Mutex};

use x11rb::connection::{Connection, RequestConnection as _};
use x11rb::protocol::xproto::{
    BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, MOTION_NOTIFY_EVENT, Window,
};
use x11rb::protocol::xtest::{self, ConnectionExt as _};
use x11rb::rust_connection::RustConnection;

use super::{
    FLAG_ABSOLUTE, FLAG_LEFTDOWN, FLAG_LEFTUP, FLAG_MIDDLEDOWN, FLAG_MIDDLEUP, FLAG_MOVE,
    FLAG_RIGHTDOWN, FLAG_RIGHTUP, FLAG_VIRTUALDESK, MouseEvent, MouseSink,
};

struct X11State {
    conn: RustConnection,
    root: Window,
}

/// X11 XTest mouse backend.
pub struct XTestSink {
    state: Mutex<Option<X11State>>,
    /// Cached root-window rectangle: left, top, width, height.
    screen: (i32, i32, i32, i32),
    xtest_ok: bool,
    init_error: Option<String>,
}

impl XTestSink {
    pub fn new() -> Self {
        match x11rb::connect(None) {
            Ok((conn, screen_num)) => {
                let setup = conn.setup();
                let screen = &setup.roots[screen_num];
                let root = screen.root;
                let rect = (
                    0,
                    0,
                    i32::from(screen.width_in_pixels),
                    i32::from(screen.height_in_pixels),
                );
                let (xtest_ok, init_error) =
                    match conn.extension_information(xtest::X11_EXTENSION_NAME) {
                        Ok(Some(_)) => (true, None),
                        Ok(None) => (
                            false,
                            Some("XTest extension is not available on this X server".to_owned()),
                        ),
                        Err(e) => (false, Some(format!("XTest extension query failed: {e}"))),
                    };
                Self {
                    state: Mutex::new(Some(X11State { conn, root })),
                    screen: rect,
                    xtest_ok,
                    init_error,
                }
            }
            Err(e) => Self {
                state: Mutex::new(None),
                screen: (0, 0, 0, 0),
                xtest_ok: false,
                init_error: Some(format!(
                    "X11 display unavailable ({e}); the Linux backend needs an X11 or XWayland DISPLAY"
                )),
            },
        }
    }
}

impl Default for XTestSink {
    fn default() -> Self {
        Self::new()
    }
}

/// Map a 0..65535 normalized virtual-desktop coordinate to a pixel coordinate.
/// Matches the inverse of `norm_axis` in input.rs.
fn absolute_to_pixel(norm: i32, origin: i32, size: i32) -> i32 {
    if size <= 1 {
        return origin;
    }
    let n = i64::from(norm.clamp(0, 65535));
    let max = i64::from(size) - 1;
    let rel = (n * max + 32767) / 65535;
    origin + rel as i32
}

fn button_number(button: u8) -> u8 {
    // X11 button numbering: 1 = left, 2 = middle, 3 = right.
    match button {
        0 => 1,
        1 => 2,
        2 => 3,
        other => other,
    }
}

impl MouseSink for XTestSink {
    fn send(&self, events: &[MouseEvent]) -> Result<(), String> {
        if events.is_empty() {
            return Ok(());
        }
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(state) = guard.as_ref() else {
            return Err(self
                .init_error
                .clone()
                .unwrap_or_else(|| "X11 display unavailable".to_owned()));
        };
        if !self.xtest_ok {
            return Err(self
                .init_error
                .clone()
                .unwrap_or_else(|| "XTest extension unavailable".to_owned()));
        }
        let conn = &state.conn;
        // X11 CurrentTime (0) lets the server stamp the event itself.
        const CURRENT_TIME: u32 = 0;
        let (vx, vy, vw, vh) = self.screen;
        let mut last = (0i16, 0i16);
        for event in events {
            let abs = event.flags & FLAG_ABSOLUTE != 0;
            let virtual_desk = event.flags & FLAG_VIRTUALDESK != 0;
            if event.flags & FLAG_MOVE != 0 && abs && virtual_desk {
                let px = absolute_to_pixel(event.dx, vx, vw)
                    .clamp(i32::from(i16::MIN), i32::from(i16::MAX))
                    as i16;
                let py = absolute_to_pixel(event.dy, vy, vh)
                    .clamp(i32::from(i16::MIN), i32::from(i16::MAX))
                    as i16;
                last = (px, py);
                conn.xtest_fake_input(MOTION_NOTIFY_EVENT, 0, CURRENT_TIME, state.root, px, py, 0)
                    .map_err(|e| format!("XTest motion request failed: {e}"))?
                    .check()
                    .map_err(|e| format!("XTest motion failed: {e}"))?;
            }
            let buttons: [(u32, u8, bool); 6] = [
                (FLAG_LEFTDOWN, 0, true),
                (FLAG_LEFTUP, 0, false),
                (FLAG_MIDDLEDOWN, 1, true),
                (FLAG_MIDDLEUP, 1, false),
                (FLAG_RIGHTDOWN, 2, true),
                (FLAG_RIGHTUP, 2, false),
            ];
            for (flag, button, press) in buttons {
                if event.flags & flag != 0 {
                    let kind = if press {
                        BUTTON_PRESS_EVENT
                    } else {
                        BUTTON_RELEASE_EVENT
                    };
                    conn.xtest_fake_input(
                        kind,
                        button_number(button),
                        CURRENT_TIME,
                        state.root,
                        last.0,
                        last.1,
                        0,
                    )
                    .map_err(|e| format!("XTest button request failed: {e}"))?
                    .check()
                    .map_err(|e| format!("XTest button event failed: {e}"))?;
                }
            }
        }
        conn.flush().map_err(|e| format!("X11 flush failed: {e}"))
    }

    fn virtual_screen(&self) -> (i32, i32, i32, i32) {
        self.screen
    }
}

pub fn default_sink() -> Arc<dyn MouseSink> {
    Arc::new(XTestSink::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use x11rb::protocol::xproto::ConnectionExt as _;

    #[test]
    fn absolute_coordinates_round_trip_through_the_pixel_mapping() {
        assert_eq!(absolute_to_pixel(0, 0, 3360), 0);
        assert_eq!(absolute_to_pixel(65535, 0, 3360), 3359);
        assert_eq!(absolute_to_pixel(32768, 0, 1921), 960);
    }

    #[test]
    fn xtest_moves_and_clicks_only_when_x11_tests_are_explicitly_enabled() {
        // Safety gate: never touch the pointer on a developer's real desktop.
        // Set PENCILBRIDGE_X11_TESTS=1 with an isolated Xvfb display (see CI).
        if std::env::var("PENCILBRIDGE_X11_TESTS").as_deref() != Ok("1") {
            return;
        }
        let (conn, screen_num) = x11rb::connect(None).expect("connect to test X server");
        let screen = &conn.setup().roots[screen_num];
        let root = screen.root;
        let w = i32::from(screen.width_in_pixels);
        let h = i32::from(screen.height_in_pixels);
        let sink = XTestSink::new();
        assert_eq!(sink.virtual_screen(), (0, 0, w, h));

        // Move to the centre of the virtual screen.
        sink.send(&[MouseEvent {
            flags: FLAG_MOVE | FLAG_ABSOLUTE | FLAG_VIRTUALDESK,
            dx: 32768,
            dy: 32768,
        }])
        .expect("XTest motion");
        let reply = conn.query_pointer(root).unwrap().reply().unwrap();
        assert!(
            (i32::from(reply.root_x) - (w - 1) / 2).abs() <= 2,
            "x={}",
            reply.root_x
        );
        assert!(
            (i32::from(reply.root_y) - (h - 1) / 2).abs() <= 2,
            "y={}",
            reply.root_y
        );

        // Press and release the right button while moving to the top-left.
        sink.send(&[MouseEvent {
            flags: FLAG_MOVE | FLAG_ABSOLUTE | FLAG_VIRTUALDESK | FLAG_RIGHTDOWN,
            dx: 100,
            dy: 100,
        }])
        .expect("right press");
        let reply = conn.query_pointer(root).unwrap().reply().unwrap();
        assert_ne!(
            u16::from(reply.mask) & (1 << 10),
            0,
            "button 3 should be held: {:?}",
            reply.mask
        );
        sink.send(&[MouseEvent {
            flags: FLAG_MOVE | FLAG_ABSOLUTE | FLAG_VIRTUALDESK | FLAG_RIGHTUP,
            dx: 100,
            dy: 100,
        }])
        .expect("right release");
        let reply = conn.query_pointer(root).unwrap().reply().unwrap();
        assert_eq!(
            u16::from(reply.mask) & (1 << 10),
            0,
            "button 3 should be released"
        );
        assert!(
            i32::from(reply.root_x) < w / 4,
            "pointer should have moved left: {}",
            reply.root_x
        );
    }
}
