//! Linux input injection through the X11 XTest extension.
//!
//! This backend targets X11 sessions (including XWayland for X11 clients). A
//! pure Wayland session has no XTest root pointer; a Wayland/libei backend can
//! be added beside this one later. Mouse, wheel, keys, shortcuts and literal
//! Unicode text are supported.

use std::sync::{Arc, Mutex};

use x11rb::connection::{Connection, RequestConnection as _};
use x11rb::protocol::xproto::{
    BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, ConnectionExt as _, KEY_PRESS_EVENT,
    KEY_RELEASE_EVENT, MOTION_NOTIFY_EVENT, Window,
};
use x11rb::protocol::xtest::{self, ConnectionExt as _};
use x11rb::rust_connection::RustConnection;

use super::{
    FLAG_ABSOLUTE, FLAG_LEFTDOWN, FLAG_LEFTUP, FLAG_MIDDLEDOWN, FLAG_MIDDLEUP, FLAG_MOVE,
    FLAG_RIGHTDOWN, FLAG_RIGHTUP, FLAG_VIRTUALDESK, KeyInput, MouseEvent, MouseSink,
};

// X11 keysyms (see <X11/keysymdef.h>).
const KS_BACKSPACE: u32 = 0xFF08;
const KS_TAB: u32 = 0xFF09;
const KS_RETURN: u32 = 0xFF0D;
const KS_PAUSE: u32 = 0xFF13;
const KS_SCROLL_LOCK: u32 = 0xFF14;
const KS_ESCAPE: u32 = 0xFF1B;
const KS_HOME: u32 = 0xFF50;
const KS_LEFT: u32 = 0xFF51;
const KS_UP: u32 = 0xFF52;
const KS_RIGHT: u32 = 0xFF53;
const KS_DOWN: u32 = 0xFF54;
const KS_PRIOR: u32 = 0xFF55;
const KS_NEXT: u32 = 0xFF56;
const KS_END: u32 = 0xFF57;
const KS_PRINT: u32 = 0xFF61;
const KS_INSERT: u32 = 0xFF63;
const KS_MENU: u32 = 0xFF67;
const KS_NUM_LOCK: u32 = 0xFF7F;
const KS_KP_ENTER: u32 = 0xFF8D;
const KS_DELETE: u32 = 0xFF9F;
const KS_KP_MULTIPLY: u32 = 0xFFAA;
const KS_KP_ADD: u32 = 0xFFAB;
const KS_KP_SUBTRACT: u32 = 0xFFAD;
const KS_KP_DECIMAL: u32 = 0xFFAE;
const KS_KP_DIVIDE: u32 = 0xFFAF;
const KS_KP_0: u32 = 0xFFB0;
const KS_F1: u32 = 0xFFBE;
const KS_SHIFT_L: u32 = 0xFFE1;
const KS_CONTROL_L: u32 = 0xFFE3;
const KS_CAPS_LOCK: u32 = 0xFFE5;
const KS_ALT_L: u32 = 0xFFE9;
const KS_SUPER_L: u32 = 0xFFEB;

struct X11State {
    conn: RustConnection,
    root: Window,
}

/// X11 XTest input backend.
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

    /// Run a closure with the X11 connection while holding the backend lock,
    /// checking that XTest is usable and flushing requests afterwards.
    fn with_xtest<T>(
        &self,
        f: impl FnOnce(&RustConnection, Window) -> Result<T, String>,
    ) -> Result<T, String> {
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
        let out = f(&state.conn, state.root)?;
        state
            .conn
            .flush()
            .map_err(|e| format!("X11 flush failed: {e}"))?;
        Ok(out)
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

fn fake_button(conn: &RustConnection, root: Window, button: u8, press: bool) -> Result<(), String> {
    let kind = if press {
        BUTTON_PRESS_EVENT
    } else {
        BUTTON_RELEASE_EVENT
    };
    conn.xtest_fake_input(kind, button, 0, root, 0, 0, 0)
        .map_err(|e| format!("XTest button request failed: {e}"))?
        .check()
        .map_err(|e| format!("XTest button event failed: {e}"))
}

fn fake_key(conn: &RustConnection, root: Window, keycode: u8, press: bool) -> Result<(), String> {
    let kind = if press {
        KEY_PRESS_EVENT
    } else {
        KEY_RELEASE_EVENT
    };
    conn.xtest_fake_input(kind, keycode, 0, root, 0, 0, 0)
        .map_err(|e| format!("XTest key request failed: {e}"))?
        .check()
        .map_err(|e| format!("XTest key event failed: {e}"))
}

/// Snapshot of the X server keyboard mapping.
struct KeyboardMap {
    min: u8,
    max: u8,
    per: u8,
    keysyms: Vec<u32>,
}

impl KeyboardMap {
    fn query(conn: &RustConnection) -> Result<Self, String> {
        let setup = conn.setup();
        let min = setup.min_keycode;
        let max = setup.max_keycode;
        if max < min {
            return Err("X11 keyboard has no keycodes".to_owned());
        }
        let count = max - min + 1;
        let reply = conn
            .get_keyboard_mapping(min, count)
            .map_err(|e| format!("X11 GetKeyboardMapping request failed: {e}"))?
            .reply()
            .map_err(|e| format!("X11 GetKeyboardMapping failed: {e}"))?;
        let per = reply.keysyms_per_keycode.max(1);
        Ok(Self {
            min,
            max,
            per,
            keysyms: reply.keysyms,
        })
    }

    fn base(&self, keycode: u8) -> Option<usize> {
        if keycode < self.min || keycode > self.max {
            return None;
        }
        Some(usize::from(keycode - self.min) * usize::from(self.per))
    }

    /// Find a keycode for keysym at level 0 or 1; the bool reports whether
    /// Shift must be held for that level.
    fn find(&self, keysym: u32) -> Option<(u8, bool)> {
        if keysym == 0 {
            return None;
        }
        let levels = usize::from(self.per.min(2));
        for keycode in self.min..=self.max {
            let base = self.base(keycode)?;
            for level in 0..levels {
                if self.keysyms.get(base + level).copied() == Some(keysym) {
                    return Some((keycode, level == 1));
                }
            }
        }
        None
    }

    fn spare_keycode(&self) -> Option<u8> {
        for keycode in (self.min..=self.max).rev() {
            let base = self.base(keycode)?;
            let end = base + usize::from(self.per);
            if self
                .keysyms
                .get(base..end)
                .is_some_and(|s| s.iter().all(|&k| k == 0))
            {
                return Some(keycode);
            }
        }
        None
    }

    fn saved_keysyms(&self, keycode: u8) -> Vec<u32> {
        match self.base(keycode) {
            Some(base) => self
                .keysyms
                .get(base..base + usize::from(self.per))
                .map(|s| s.to_vec())
                .unwrap_or_else(|| vec![0; usize::from(self.per)]),
            None => vec![0; usize::from(self.per)],
        }
    }
}

/// Convert a Unicode scalar to its X11 keysym (Latin-1 direct, otherwise the
/// Unicode keysym range 0x01000000 | codepoint).
fn char_keysym(ch: char) -> u32 {
    let cp = ch as u32;
    if cp >= 0x20 && cp <= 0xFF {
        cp
    } else {
        0x0100_0000 | cp
    }
}

fn named_keysym(name: &str) -> Option<u32> {
    if let Some(rest) = name.strip_prefix('F') {
        if let Ok(n) = rest.parse::<u32>() {
            if (1..=24).contains(&n) {
                return Some(KS_F1 + n - 1);
            }
        }
    }
    let ks = match name {
        "Enter" | "Return" => KS_RETURN,
        "Backspace" => KS_BACKSPACE,
        "Tab" => KS_TAB,
        "Space" | " " => 0x20,
        "Escape" | "Esc" => KS_ESCAPE,
        "Delete" | "Del" => KS_DELETE,
        "Insert" => KS_INSERT,
        "Home" => KS_HOME,
        "End" => KS_END,
        "PageUp" => KS_PRIOR,
        "PageDown" => KS_NEXT,
        "ArrowLeft" | "Left" => KS_LEFT,
        "ArrowUp" | "Up" => KS_UP,
        "ArrowRight" | "Right" => KS_RIGHT,
        "ArrowDown" | "Down" => KS_DOWN,
        "CapsLock" => KS_CAPS_LOCK,
        "PrintScreen" => KS_PRINT,
        "ScrollLock" => KS_SCROLL_LOCK,
        "Pause" => KS_PAUSE,
        "ContextMenu" | "Menu" => KS_MENU,
        "NumLock" => KS_NUM_LOCK,
        "NumpadEnter" => KS_KP_ENTER,
        "NumpadAdd" => KS_KP_ADD,
        "NumpadSubtract" => KS_KP_SUBTRACT,
        "NumpadMultiply" => KS_KP_MULTIPLY,
        "NumpadDivide" => KS_KP_DIVIDE,
        "NumpadDecimal" => KS_KP_DECIMAL,
        "Minus" => 0x2D,
        "Equal" => 0x3D,
        "BracketLeft" => 0x5B,
        "BracketRight" => 0x5D,
        "Backslash" | "IntlBackslash" => 0x5C,
        "Semicolon" => 0x3B,
        "Quote" => 0x27,
        "Backquote" => 0x60,
        "Comma" => 0x2C,
        "Period" => 0x2E,
        "Slash" | "IntlRo" => 0x2F,
        "ControlLeft" | "ControlRight" | "Control" => KS_CONTROL_L,
        "ShiftLeft" | "ShiftRight" | "Shift" => KS_SHIFT_L,
        "AltLeft" | "AltRight" | "Alt" => KS_ALT_L,
        "MetaLeft" | "MetaRight" | "OSLeft" | "OSRight" | "Meta" | "OS" | "Super" | "Win" => {
            KS_SUPER_L
        }
        _ => return None,
    };
    Some(ks)
}

fn code_keysym(code: &str) -> Option<u32> {
    if let Some(rest) = code.strip_prefix("Key") {
        let bytes = rest.as_bytes();
        if bytes.len() == 1 && bytes[0].is_ascii_alphabetic() {
            return Some(u32::from(bytes[0].to_ascii_lowercase()));
        }
    }
    if let Some(rest) = code.strip_prefix("Digit") {
        let bytes = rest.as_bytes();
        if bytes.len() == 1 && bytes[0].is_ascii_digit() {
            return Some(u32::from(bytes[0]));
        }
    }
    if let Some(rest) = code.strip_prefix("Numpad") {
        if rest.len() == 1 {
            let b = rest.as_bytes()[0];
            if b.is_ascii_digit() {
                return Some(KS_KP_0 + u32::from(b - b'0'));
            }
        }
    }
    named_keysym(code)
}

/// Resolve a KeyInput to the keysym to press. `code` (physical key) is
/// preferred so modifier state produces the right character/shortcut; the
/// logical `key` is the fallback.
fn key_keysym(key: &KeyInput) -> Option<u32> {
    if !key.code.is_empty() {
        if let Some(ks) = code_keysym(&key.code) {
            return Some(ks);
        }
    }
    if let Some(ks) = named_keysym(&key.key) {
        return Some(ks);
    }
    let mut chars = key.key.chars();
    let ch = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    Some(char_keysym(ch))
}

/// Press modifier keys, tap keycode, then release modifiers in reverse order.
fn tap_keycode_with_modifiers(
    conn: &RustConnection,
    root: Window,
    keycode: u8,
    modifiers: &[u32],
    map: &KeyboardMap,
) -> Result<(), String> {
    let mut pressed = Vec::with_capacity(modifiers.len());
    for &mod_keysym in modifiers {
        let Some(mod_code) = map.find(mod_keysym).map(|(kc, _)| kc) else {
            // Release any modifiers already pressed before returning the error.
            for &kc in pressed.iter().rev() {
                let _ = fake_key(conn, root, kc, false);
            }
            return Err(format!(
                "modifier keysym 0x{mod_keysym:x} not found in X11 keymap"
            ));
        };
        if let Err(err) = fake_key(conn, root, mod_code, true) {
            for &kc in pressed.iter().rev() {
                let _ = fake_key(conn, root, kc, false);
            }
            return Err(err);
        }
        pressed.push(mod_code);
    }
    let result =
        fake_key(conn, root, keycode, true).and_then(|_| fake_key(conn, root, keycode, false));
    for &kc in pressed.iter().rev() {
        let release = fake_key(conn, root, kc, false);
        if result.is_ok() {
            release?;
        }
    }
    result
}

/// Type one character, remapping a spare keycode when it is not in the
/// current keymap. Used for Unicode text.
fn type_char(
    conn: &RustConnection,
    root: Window,
    map: &KeyboardMap,
    ch: char,
) -> Result<(), String> {
    if ch == '\n' || ch == '\r' {
        let Some((kc, shift)) = map.find(KS_RETURN) else {
            return Err("Return key not found in X11 keymap".to_owned());
        };
        return tap_keycode_with_modifiers(
            conn,
            root,
            kc,
            if shift { &[KS_SHIFT_L] } else { &[] },
            map,
        );
    }
    if ch == '\t' {
        let Some((kc, shift)) = map.find(KS_TAB) else {
            return Err("Tab key not found in X11 keymap".to_owned());
        };
        return tap_keycode_with_modifiers(
            conn,
            root,
            kc,
            if shift { &[KS_SHIFT_L] } else { &[] },
            map,
        );
    }
    let ks = char_keysym(ch);
    if let Some((kc, shift)) = map.find(ks) {
        return tap_keycode_with_modifiers(
            conn,
            root,
            kc,
            if shift { &[KS_SHIFT_L] } else { &[] },
            map,
        );
    }
    // Uppercase ASCII is usually mapped as level 1 of the lowercase keycode.
    if ch.is_ascii_uppercase() {
        if let Some((kc, _)) = map.find(ks + 0x20) {
            return tap_keycode_with_modifiers(conn, root, kc, &[KS_SHIFT_L], map);
        }
    }
    let Some(spare) = map.spare_keycode() else {
        return Err("no spare X11 keycode available for Unicode input".to_owned());
    };
    let saved = map.saved_keysyms(spare);
    let mut mapped = vec![0u32; usize::from(map.per)];
    mapped[0] = ks;
    if mapped.len() > 1 {
        mapped[1] = ks;
    }
    conn.change_keyboard_mapping(1, spare, map.per, &mapped)
        .map_err(|e| format!("X11 ChangeKeyboardMapping request failed: {e}"))?
        .check()
        .map_err(|e| format!("X11 ChangeKeyboardMapping failed: {e}"))?;
    let result = fake_key(conn, root, spare, true).and_then(|_| fake_key(conn, root, spare, false));
    let restore = conn
        .change_keyboard_mapping(1, spare, map.per, &saved)
        .map_err(|e| format!("X11 restore keyboard mapping request failed: {e}"))?
        .check()
        .map_err(|e| format!("X11 restore keyboard mapping failed: {e}"));
    result?;
    restore
}

impl MouseSink for XTestSink {
    fn send(&self, events: &[MouseEvent]) -> Result<(), String> {
        if events.is_empty() {
            return Ok(());
        }
        self.with_xtest(|conn, root| {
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
                    conn.xtest_fake_input(MOTION_NOTIFY_EVENT, 0, CURRENT_TIME, root, px, py, 0)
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
                            root,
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
            Ok(())
        })
    }

    fn virtual_screen(&self) -> (i32, i32, i32, i32) {
        self.screen
    }

    fn send_key(&self, key: &KeyInput) -> Result<(), String> {
        let Some(keysym) = key_keysym(key) else {
            return Err(format!("unsupported key: {}", key.key));
        };
        self.with_xtest(|conn, root| {
            let map = KeyboardMap::query(conn)?;
            let Some((keycode, needs_shift)) = map.find(keysym).or_else(|| {
                // Logical uppercase letters can resolve to the lowercase key
                // plus Shift when the upper keysym is not level 1.
                if keysym >= 0x41 && keysym <= 0x5A {
                    map.find(keysym + 0x20).map(|(kc, _)| (kc, true))
                } else {
                    None
                }
            }) else {
                return Err(format!("keysym 0x{keysym:x} not found in X11 keymap"));
            };
            let mut modifiers = Vec::with_capacity(4);
            if key.ctrl {
                modifiers.push(KS_CONTROL_L);
            }
            if key.alt {
                modifiers.push(KS_ALT_L);
            }
            if key.shift || needs_shift {
                modifiers.push(KS_SHIFT_L);
            }
            if key.meta {
                modifiers.push(KS_SUPER_L);
            }
            tap_keycode_with_modifiers(conn, root, keycode, &modifiers, &map)
        })
    }

    fn send_text(&self, text: &str) -> Result<(), String> {
        if text.is_empty() {
            return Ok(());
        }
        self.with_xtest(|conn, root| {
            let map = KeyboardMap::query(conn)?;
            let mut prev_cr = false;
            for ch in text.chars() {
                if ch == '\n' && prev_cr {
                    prev_cr = false;
                    continue;
                }
                prev_cr = ch == '\r';
                type_char(conn, root, &map, ch)?;
            }
            Ok(())
        })
    }

    fn send_scroll(&self, dx: i32, dy: i32) -> Result<(), String> {
        if dx == 0 && dy == 0 {
            return Ok(());
        }
        // X11 wheel buttons: 4 up, 5 down, 6 left, 7 right.
        let mut clicks: Vec<u8> = Vec::new();
        let vertical = if dy > 0 { 4 } else { 5 };
        clicks.extend(std::iter::repeat_n(vertical, dy.unsigned_abs() as usize));
        let horizontal = if dx > 0 { 7 } else { 6 };
        clicks.extend(std::iter::repeat_n(horizontal, dx.unsigned_abs() as usize));
        self.with_xtest(|conn, root| {
            for button in clicks {
                fake_button(conn, root, button, true)?;
                fake_button(conn, root, button, false)?;
            }
            Ok(())
        })
    }
}

pub fn default_sink() -> Arc<dyn MouseSink> {
    Arc::new(XTestSink::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolute_coordinates_round_trip_through_the_pixel_mapping() {
        assert_eq!(absolute_to_pixel(0, 0, 3360), 0);
        assert_eq!(absolute_to_pixel(65535, 0, 3360), 3359);
        assert_eq!(absolute_to_pixel(32768, 0, 1921), 960);
    }

    #[test]
    fn browser_codes_and_names_map_to_x11_keysyms() {
        assert_eq!(code_keysym("KeyC"), Some(0x63));
        assert_eq!(code_keysym("Digit7"), Some(0x37));
        assert_eq!(code_keysym("Enter"), Some(KS_RETURN));
        assert_eq!(code_keysym("ArrowLeft"), Some(KS_LEFT));
        assert_eq!(code_keysym("F12"), Some(KS_F1 + 11));
        assert_eq!(code_keysym("Numpad5"), Some(KS_KP_0 + 5));
        assert_eq!(code_keysym("BracketLeft"), Some(0x5B));
        assert_eq!(char_keysym('A'), 0x41);
        assert_eq!(char_keysym('é'), 0xE9);
        assert_eq!(char_keysym('€'), 0x0100_20AC);
    }

    #[test]
    fn synthetic_keyboard_map_finds_keys_and_spare_codes() {
        let map = KeyboardMap {
            min: 8,
            max: 11,
            per: 2,
            // keycode 8: a/A, 9: Return/Return, 10: unused, 11: c/C
            keysyms: vec![0x61, 0x41, KS_RETURN, KS_RETURN, 0, 0, 0x63, 0x43],
        };
        assert_eq!(map.find(0x61), Some((8, false)));
        assert_eq!(map.find(0x41), Some((8, true)));
        assert_eq!(map.find(KS_RETURN), Some((9, false)));
        assert_eq!(map.find(0x63), Some((11, false)));
        assert_eq!(map.find(0x7A), None);
        assert_eq!(map.spare_keycode(), Some(10));
        assert_eq!(map.saved_keysyms(11), vec![0x63, 0x43]);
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

        // Keyboard, Unicode text (including a spare-keycode remap) and wheel
        // buttons work through XTest, and the temporary remap is restored.
        let setup = conn.setup();
        let min_kc = setup.min_keycode;
        let kc_count = setup.max_keycode - setup.min_keycode + 1;
        let keysyms_before = conn
            .get_keyboard_mapping(min_kc, kc_count)
            .unwrap()
            .reply()
            .unwrap()
            .keysyms;
        sink.send_key(&KeyInput {
            key: "a".into(),
            code: "KeyA".into(),
            ..KeyInput::default()
        })
        .expect("XTest key tap");
        sink.send_key(&KeyInput {
            key: "Enter".into(),
            code: "Enter".into(),
            ..KeyInput::default()
        })
        .expect("XTest Enter tap");
        sink.send_text("Hello €")
            .expect("XTest Unicode text with spare-keycode remap");
        sink.send_scroll(0, -2).expect("XTest wheel down");
        sink.send_scroll(1, 0).expect("XTest wheel right");
        let keysyms_after = conn
            .get_keyboard_mapping(min_kc, kc_count)
            .unwrap()
            .reply()
            .unwrap()
            .keysyms;
        assert_eq!(
            keysyms_before, keysyms_after,
            "spare-keycode Unicode remap must be restored"
        );
    }
}
