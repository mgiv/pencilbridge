//! Windows input injection through SendInput (mouse, wheel, keyboard keys,
//! shortcuts, Unicode text) and InjectTouchInput (native multi-touch contacts).

use std::sync::{Arc, OnceLock};

use windows_sys::Win32::Foundation::{GetLastError, POINT, RECT};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_WHEEL, MOUSEINPUT,
    SendInput,
};
use windows_sys::Win32::UI::Input::Pointer::{
    InitializeTouchInjection, InjectTouchInput, POINTER_FLAG_CANCELED, POINTER_FLAG_DOWN,
    POINTER_FLAG_INCONTACT, POINTER_FLAG_INRANGE, POINTER_FLAG_UP, POINTER_FLAG_UPDATE,
    POINTER_TOUCH_INFO, TOUCH_FEEDBACK_NONE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, PT_TOUCH, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN,
};

use super::{KeyInput, MouseEvent, MouseSink, TouchContact, TouchPhase};

const VK_BACK: u16 = 0x08;
const VK_TAB: u16 = 0x09;
const VK_RETURN: u16 = 0x0D;
const VK_SHIFT: u16 = 0x10;
const VK_CONTROL: u16 = 0x11;
const VK_MENU: u16 = 0x12;
const VK_PAUSE: u16 = 0x13;
const VK_CAPITAL: u16 = 0x14;
const VK_ESCAPE: u16 = 0x1B;
const VK_SPACE: u16 = 0x20;
const VK_PRIOR: u16 = 0x21;
const VK_NEXT: u16 = 0x22;
const VK_END: u16 = 0x23;
const VK_HOME: u16 = 0x24;
const VK_LEFT: u16 = 0x25;
const VK_UP: u16 = 0x26;
const VK_RIGHT: u16 = 0x27;
const VK_DOWN: u16 = 0x28;
const VK_SNAPSHOT: u16 = 0x2C;
const VK_INSERT: u16 = 0x2D;
const VK_DELETE: u16 = 0x2E;
const VK_LWIN: u16 = 0x5B;
const VK_NUMPAD0: u16 = 0x60;
const VK_MULTIPLY: u16 = 0x6A;
const VK_ADD: u16 = 0x6B;
const VK_SUBTRACT: u16 = 0x6D;
const VK_DECIMAL: u16 = 0x6E;
const VK_DIVIDE: u16 = 0x6F;
const VK_NUMLOCK: u16 = 0x90;
const VK_SCROLL: u16 = 0x91;
const VK_LSHIFT: u16 = 0xA0;
const VK_LCONTROL: u16 = 0xA2;
const VK_RCONTROL: u16 = 0xA3;
const VK_LMENU: u16 = 0xA4;
const VK_RMENU: u16 = 0xA5;
const VK_OEM_1: u16 = 0xBA;
const VK_OEM_PLUS: u16 = 0xBB;
const VK_OEM_COMMA: u16 = 0xBC;
const VK_OEM_MINUS: u16 = 0xBD;
const VK_OEM_PERIOD: u16 = 0xBE;
const VK_OEM_2: u16 = 0xBF;
const VK_OEM_3: u16 = 0xC0;
const VK_OEM_4: u16 = 0xDB;
const VK_OEM_5: u16 = 0xDC;
const VK_OEM_6: u16 = 0xDD;
const VK_OEM_7: u16 = 0xDE;
const VK_APPS: u16 = 0x5D;

fn mouse_input(dx: i32, dy: i32, mouse_data: u32, flags: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: mouse_data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn key_input(vk: u16, scan: u16, flags: u32) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn is_extended_key(vk: u16) -> bool {
    matches!(
        vk,
        VK_PRIOR
            | VK_NEXT
            | VK_END
            | VK_HOME
            | VK_LEFT
            | VK_UP
            | VK_RIGHT
            | VK_DOWN
            | VK_SNAPSHOT
            | VK_INSERT
            | VK_DELETE
            | VK_LWIN
            | VK_APPS
            | VK_NUMLOCK
            | VK_DIVIDE
            | VK_RCONTROL
            | VK_RMENU
    )
}

fn key_tap_inputs(vk: u16, modifiers: &[u16]) -> Vec<INPUT> {
    let extended = if is_extended_key(vk) {
        KEYEVENTF_EXTENDEDKEY
    } else {
        0
    };
    let mut out = Vec::with_capacity((modifiers.len() * 2 + 2) as usize);
    for &m in modifiers {
        let ext = if is_extended_key(m) {
            KEYEVENTF_EXTENDEDKEY
        } else {
            0
        };
        out.push(key_input(m, 0, ext));
    }
    out.push(key_input(vk, 0, extended));
    out.push(key_input(vk, 0, extended | KEYEVENTF_KEYUP));
    for &m in modifiers.iter().rev() {
        let ext = if is_extended_key(m) {
            KEYEVENTF_EXTENDEDKEY
        } else {
            0
        };
        out.push(key_input(m, 0, ext | KEYEVENTF_KEYUP));
    }
    out
}

fn unicode_input(unit: u16, keyup: bool) -> INPUT {
    key_input(
        0,
        unit,
        KEYEVENTF_UNICODE | if keyup { KEYEVENTF_KEYUP } else { 0 },
    )
}

fn chunked_send(inputs: &[INPUT]) -> Result<(), String> {
    for chunk in inputs.chunks(64) {
        let sent = unsafe {
            SendInput(
                chunk.len() as u32,
                chunk.as_ptr(),
                std::mem::size_of::<INPUT>() as i32,
            )
        };
        if sent as usize != chunk.len() {
            return Err(format!(
                "SendInput injected {sent} of {} events",
                chunk.len()
            ));
        }
    }
    Ok(())
}

fn resolve_code(code: &str) -> Option<u16> {
    if let Some(rest) = code.strip_prefix("Key") {
        let bytes = rest.as_bytes();
        if bytes.len() == 1 && bytes[0].is_ascii_alphabetic() {
            return Some(u16::from(bytes[0].to_ascii_uppercase()));
        }
    }
    if let Some(rest) = code.strip_prefix("Digit") {
        let bytes = rest.as_bytes();
        if bytes.len() == 1 && bytes[0].is_ascii_digit() {
            return Some(u16::from(bytes[0]));
        }
    }
    if let Some(rest) = code.strip_prefix("Numpad") {
        if rest.len() == 1 {
            let b = rest.as_bytes()[0];
            if b.is_ascii_digit() {
                return Some(VK_NUMPAD0 + u16::from(b - b'0'));
            }
        }
        return match rest {
            "Add" => Some(VK_ADD),
            "Subtract" => Some(VK_SUBTRACT),
            "Multiply" => Some(VK_MULTIPLY),
            "Divide" => Some(VK_DIVIDE),
            "Decimal" => Some(VK_DECIMAL),
            "Enter" => Some(VK_RETURN),
            _ => None,
        };
    }
    if let Some(rest) = code.strip_prefix('F') {
        if let Ok(n) = rest.parse::<u16>() {
            if (1..=24).contains(&n) {
                return Some(0x70 + n - 1);
            }
        }
    }
    let named = match code {
        "Enter" | "Return" => Some(VK_RETURN),
        "Backspace" => Some(VK_BACK),
        "Tab" => Some(VK_TAB),
        "Space" => Some(VK_SPACE),
        "Escape" => Some(VK_ESCAPE),
        "Delete" => Some(VK_DELETE),
        "Insert" => Some(VK_INSERT),
        "Home" => Some(VK_HOME),
        "End" => Some(VK_END),
        "PageUp" => Some(VK_PRIOR),
        "PageDown" => Some(VK_NEXT),
        "ArrowLeft" | "Left" => Some(VK_LEFT),
        "ArrowUp" | "Up" => Some(VK_UP),
        "ArrowRight" | "Right" => Some(VK_RIGHT),
        "ArrowDown" | "Down" => Some(VK_DOWN),
        "CapsLock" => Some(VK_CAPITAL),
        "PrintScreen" => Some(VK_SNAPSHOT),
        "ScrollLock" => Some(VK_SCROLL),
        "Pause" => Some(VK_PAUSE),
        "ContextMenu" => Some(VK_APPS),
        "NumLock" => Some(VK_NUMLOCK),
        "Minus" => Some(VK_OEM_MINUS),
        "Equal" => Some(VK_OEM_PLUS),
        "BracketLeft" => Some(VK_OEM_4),
        "BracketRight" => Some(VK_OEM_6),
        "Backslash" | "IntlBackslash" => Some(VK_OEM_5),
        "Semicolon" => Some(VK_OEM_1),
        "Quote" => Some(VK_OEM_7),
        "Backquote" => Some(VK_OEM_3),
        "Comma" => Some(VK_OEM_COMMA),
        "Period" => Some(VK_OEM_PERIOD),
        "Slash" | "IntlRo" => Some(VK_OEM_2),
        "ControlLeft" | "Control" | "ControlRight" => Some(VK_CONTROL),
        "ShiftLeft" | "Shift" | "ShiftRight" => Some(VK_SHIFT),
        "AltLeft" | "Alt" | "AltRight" => Some(VK_MENU),
        "MetaLeft" | "MetaRight" | "OSLeft" | "OSRight" => Some(VK_LWIN),
        _ => None,
    };
    named
}

fn resolve_virtual_key(key: &KeyInput) -> Option<u16> {
    if let Some(vk) = resolve_code(&key.code) {
        return Some(vk);
    }
    let logical = key.key.as_str();
    if let Some(vk) = resolve_code(logical) {
        return Some(vk);
    }
    // Logical key names (when code is missing) and single-character fallbacks.
    match logical {
        "Enter" | "Return" => Some(VK_RETURN),
        "Backspace" => Some(VK_BACK),
        "Tab" => Some(VK_TAB),
        "Escape" | "Esc" => Some(VK_ESCAPE),
        "Delete" | "Del" => Some(VK_DELETE),
        "Insert" => Some(VK_INSERT),
        "Home" => Some(VK_HOME),
        "End" => Some(VK_END),
        "PageUp" => Some(VK_PRIOR),
        "PageDown" => Some(VK_NEXT),
        "ArrowLeft" | "Left" => Some(VK_LEFT),
        "ArrowUp" | "Up" => Some(VK_UP),
        "ArrowRight" | "Right" => Some(VK_RIGHT),
        "ArrowDown" | "Down" => Some(VK_DOWN),
        "CapsLock" => Some(VK_CAPITAL),
        "PrintScreen" => Some(VK_SNAPSHOT),
        "ScrollLock" => Some(VK_SCROLL),
        "Pause" => Some(VK_PAUSE),
        "ContextMenu" | "Menu" => Some(VK_APPS),
        "NumLock" => Some(VK_NUMLOCK),
        " " => Some(VK_SPACE),
        "Control" => Some(VK_CONTROL),
        "Shift" => Some(VK_SHIFT),
        "Alt" => Some(VK_MENU),
        "Meta" | "OS" | "Super" | "Win" => Some(VK_LWIN),
        _ => {
            let bytes = logical.as_bytes();
            if bytes.len() == 1 {
                let b = bytes[0];
                if b.is_ascii_alphabetic() {
                    return Some(u16::from(b.to_ascii_uppercase()));
                }
                if b.is_ascii_digit() {
                    return Some(u16::from(b));
                }
                return match b {
                    b'-' | b'_' => Some(VK_OEM_MINUS),
                    b'=' | b'+' => Some(VK_OEM_PLUS),
                    b'[' | b'{' => Some(VK_OEM_4),
                    b']' | b'}' => Some(VK_OEM_6),
                    b'\\' | b'|' => Some(VK_OEM_5),
                    b';' | b':' => Some(VK_OEM_1),
                    b'\'' | b'"' => Some(VK_OEM_7),
                    b'`' | b'~' => Some(VK_OEM_3),
                    b',' | b'<' => Some(VK_OEM_COMMA),
                    b'.' | b'>' => Some(VK_OEM_PERIOD),
                    b'/' | b'?' => Some(VK_OEM_2),
                    _ => None,
                };
            }
            None
        }
    }
}

const TOUCH_MASK_CONTACTAREA: u32 = 0x0000_0001;
const TOUCH_MASK_ORIENTATION: u32 = 0x0000_0002;
const TOUCH_MASK_PRESSURE: u32 = 0x0000_0004;

fn ensure_touch_injection() -> Result<(), String> {
    static READY: OnceLock<Result<(), String>> = OnceLock::new();
    READY
        .get_or_init(|| {
            let ok = unsafe {
                InitializeTouchInjection(super::MAX_TOUCH_CONTACTS as u32, TOUCH_FEEDBACK_NONE)
            };
            if ok != 0 {
                Ok(())
            } else {
                Err(format!(
                    "InitializeTouchInjection failed (Windows error {})",
                    unsafe { GetLastError() }
                ))
            }
        })
        .clone()
}

fn touch_pointer_flags(phase: TouchPhase) -> u32 {
    match phase {
        TouchPhase::Down => POINTER_FLAG_DOWN | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT,
        TouchPhase::Move => POINTER_FLAG_UPDATE | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT,
        TouchPhase::Up => POINTER_FLAG_UP,
        TouchPhase::Cancel => POINTER_FLAG_UP | POINTER_FLAG_CANCELED,
    }
}

/// Build one `POINTER_TOUCH_INFO` entry without injecting anything (pure, so
/// tests can validate coordinates/flags without touching the real desktop).
fn touch_pointer_info(contact: &TouchContact) -> POINTER_TOUCH_INFO {
    let x = contact.x;
    let y = contact.y;
    let pressure = (contact.pressure.clamp(0.0, 1.0) * 32_000.0).round() as u32;
    POINTER_TOUCH_INFO {
        pointerInfo: windows_sys::Win32::UI::Input::Pointer::POINTER_INFO {
            pointerType: PT_TOUCH,
            pointerId: contact.id,
            pointerFlags: touch_pointer_flags(contact.phase),
            ptPixelLocation: POINT { x, y },
            ..Default::default()
        },
        touchFlags: 0,
        touchMask: TOUCH_MASK_CONTACTAREA | TOUCH_MASK_ORIENTATION | TOUCH_MASK_PRESSURE,
        rcContact: RECT {
            left: x - 2,
            top: y - 2,
            right: x + 2,
            bottom: y + 2,
        },
        rcContactRaw: RECT {
            left: x - 2,
            top: y - 2,
            right: x + 2,
            bottom: y + 2,
        },
        orientation: 90,
        pressure,
    }
}

/// Real Windows SendInput / touch-injection backend. Mouse event flags are the
/// portable FLAG_* values, whose numeric values match MOUSEEVENTF_*.
pub struct SendInputSink;

impl MouseSink for SendInputSink {
    fn send(&self, events: &[MouseEvent]) -> Result<(), String> {
        if events.is_empty() {
            return Ok(());
        }
        let inputs: Vec<INPUT> = events
            .iter()
            .map(|e| mouse_input(e.dx, e.dy, 0, e.flags))
            .collect();
        chunked_send(&inputs)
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

    fn send_key(&self, key: &KeyInput) -> Result<(), String> {
        let Some(vk) = resolve_virtual_key(key) else {
            return Err(format!("unsupported key: {}", key.key));
        };
        let mut modifiers = Vec::with_capacity(4);
        if key.ctrl {
            modifiers.push(VK_LCONTROL);
        }
        if key.alt {
            modifiers.push(VK_LMENU);
        }
        if key.shift {
            modifiers.push(VK_LSHIFT);
        }
        if key.meta {
            modifiers.push(VK_LWIN);
        }
        chunked_send(&key_tap_inputs(vk, &modifiers))
    }

    fn send_text(&self, text: &str) -> Result<(), String> {
        let mut inputs = Vec::with_capacity(text.len() * 2);
        let mut prev_cr = false;
        for ch in text.chars() {
            if ch == '\r' {
                prev_cr = true;
                inputs.extend(key_tap_inputs(VK_RETURN, &[]));
                continue;
            }
            if ch == '\n' {
                if !prev_cr {
                    inputs.extend(key_tap_inputs(VK_RETURN, &[]));
                }
                prev_cr = false;
                continue;
            }
            prev_cr = false;
            if ch == '\t' {
                inputs.extend(key_tap_inputs(VK_TAB, &[]));
                continue;
            }
            let mut buf = [0u16; 2];
            for unit in ch.encode_utf16(&mut buf) {
                let unit = *unit;
                inputs.push(unicode_input(unit, false));
                inputs.push(unicode_input(unit, true));
            }
        }
        chunked_send(&inputs)
    }

    fn send_scroll(&self, dx: i32, dy: i32) -> Result<(), String> {
        let mut inputs = Vec::with_capacity(2);
        if dy != 0 {
            inputs.push(mouse_input(
                0,
                0,
                (dy.saturating_mul(120)) as u32,
                MOUSEEVENTF_WHEEL,
            ));
        }
        if dx != 0 {
            inputs.push(mouse_input(
                0,
                0,
                (dx.saturating_mul(120)) as u32,
                MOUSEEVENTF_HWHEEL,
            ));
        }
        chunked_send(&inputs)
    }

    fn supports_touch(&self) -> bool {
        true
    }

    fn send_touch(&self, contacts: &[TouchContact]) -> Result<(), String> {
        if contacts.is_empty() {
            return Ok(());
        }
        if contacts.len() > super::MAX_TOUCH_CONTACTS {
            return Err(format!(
                "too many touch contacts: {} (max {})",
                contacts.len(),
                super::MAX_TOUCH_CONTACTS
            ));
        }
        ensure_touch_injection()?;
        let infos: Vec<POINTER_TOUCH_INFO> = contacts.iter().map(touch_pointer_info).collect();
        let ok = unsafe { InjectTouchInput(infos.len() as u32, infos.as_ptr()) };
        if ok == 0 {
            Err(format!(
                "InjectTouchInput failed (Windows error {})",
                unsafe { GetLastError() }
            ))
        } else {
            Ok(())
        }
    }
}

pub fn default_sink() -> Arc<dyn MouseSink> {
    Arc::new(SendInputSink)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(key: &str, code: &str) -> KeyInput {
        KeyInput {
            key: key.into(),
            code: code.into(),
            ..KeyInput::default()
        }
    }

    #[test]
    fn browser_codes_resolve_to_windows_virtual_keys() {
        assert_eq!(resolve_virtual_key(&key("a", "KeyA")), Some(0x41));
        assert_eq!(resolve_virtual_key(&key("7", "Digit7")), Some(0x37));
        assert_eq!(resolve_virtual_key(&key("Enter", "Enter")), Some(VK_RETURN));
        assert_eq!(resolve_virtual_key(&key("ArrowLeft", "")), Some(VK_LEFT));
        assert_eq!(resolve_virtual_key(&key("F12", "")), Some(0x7B));
        assert_eq!(resolve_virtual_key(&key("c", "KeyC")), Some(0x43));
        assert_eq!(resolve_virtual_key(&key("?", "")), Some(VK_OEM_2));
        assert_eq!(resolve_virtual_key(&key("Unidentified", "")), None);
    }

    #[test]
    fn key_taps_wrap_the_key_in_modifier_down_up_events() {
        let events = key_tap_inputs(0x43, &[VK_LCONTROL, VK_LSHIFT]);
        assert_eq!(events.len(), 6);
        let ki = |i: usize| unsafe { events[i].Anonymous.ki };
        assert_eq!(ki(0).wVk, VK_LCONTROL);
        assert_eq!(ki(0).dwFlags & KEYEVENTF_KEYUP, 0);
        assert_eq!(ki(1).wVk, VK_LSHIFT);
        assert_eq!(ki(2).wVk, 0x43);
        assert_eq!(ki(2).dwFlags & KEYEVENTF_KEYUP, 0);
        assert_eq!(ki(3).wVk, 0x43);
        assert_eq!(ki(3).dwFlags & KEYEVENTF_KEYUP, KEYEVENTF_KEYUP);
        assert_eq!(ki(4).wVk, VK_LSHIFT);
        assert_eq!(ki(4).dwFlags & KEYEVENTF_KEYUP, KEYEVENTF_KEYUP);
        assert_eq!(ki(5).wVk, VK_LCONTROL);
        assert_eq!(ki(5).dwFlags & KEYEVENTF_KEYUP, KEYEVENTF_KEYUP);
    }

    #[test]
    fn touch_pointer_info_sets_native_flags_and_contact_rect() {
        let down = touch_pointer_info(&TouchContact {
            id: 1,
            x: 400,
            y: 300,
            pressure: 0.5,
            phase: TouchPhase::Down,
        });
        assert_eq!(down.pointerInfo.pointerType, PT_TOUCH);
        assert_eq!(down.pointerInfo.pointerId, 1);
        assert_eq!(down.pointerInfo.ptPixelLocation.x, 400);
        assert_eq!(down.pointerInfo.ptPixelLocation.y, 300);
        assert_eq!(
            down.pointerInfo.pointerFlags,
            POINTER_FLAG_DOWN | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT
        );
        assert_eq!(down.rcContact.left, 398);
        assert_eq!(down.rcContact.right, 402);
        assert_eq!(down.rcContact.top, 298);
        assert_eq!(down.rcContact.bottom, 302);
        assert_eq!(down.pressure, 16_000);
        assert_ne!(down.touchMask & TOUCH_MASK_CONTACTAREA, 0);

        let moved = touch_pointer_info(&TouchContact {
            id: 1,
            x: 410,
            y: 300,
            pressure: 0.5,
            phase: TouchPhase::Move,
        });
        assert_eq!(
            moved.pointerInfo.pointerFlags,
            POINTER_FLAG_UPDATE | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT
        );
        let up = touch_pointer_info(&TouchContact {
            id: 1,
            x: 410,
            y: 300,
            pressure: 0.0,
            phase: TouchPhase::Up,
        });
        assert_eq!(up.pointerInfo.pointerFlags, POINTER_FLAG_UP);
        let cancel = touch_pointer_info(&TouchContact {
            id: 1,
            x: 410,
            y: 300,
            pressure: 0.0,
            phase: TouchPhase::Cancel,
        });
        assert_eq!(
            cancel.pointerInfo.pointerFlags,
            POINTER_FLAG_UP | POINTER_FLAG_CANCELED
        );
        assert_eq!(
            touch_pointer_flags(TouchPhase::Down),
            down.pointerInfo.pointerFlags
        );
    }

    #[test]
    fn arrow_taps_set_the_extended_key_flag() {
        let events = key_tap_inputs(VK_LEFT, &[]);
        let ki = unsafe { events[0].Anonymous.ki };
        assert_ne!(ki.dwFlags & KEYEVENTF_EXTENDEDKEY, 0);
        let events = key_tap_inputs(0x41, &[]);
        let ki = unsafe { events[0].Anonymous.ki };
        assert_eq!(ki.dwFlags & KEYEVENTF_EXTENDEDKEY, 0);
    }
}
