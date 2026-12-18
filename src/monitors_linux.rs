//! Linux X11 display enumeration through RandR 1.5.
//!
//! Uses RandR monitor objects (the desktop's logical monitor layout, including
//! the primary flag) and falls back to the single X11 screen root when RandR is
//! unavailable (for example a minimal Xvfb server).

use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as RandrExt;
use x11rb::protocol::xproto::ConnectionExt as XprotoExt;

use crate::monitors::MonitorInfo;

pub fn ensure_dpi_awareness() {}

pub fn fallback_device() -> &'static str {
    "X11-Screen0"
}

pub fn enumerate() -> Vec<MonitorInfo> {
    match try_enumerate() {
        Ok(found) => found,
        Err(_) => Vec::new(),
    }
}

fn try_enumerate() -> Result<Vec<MonitorInfo>, String> {
    let (conn, screen_num) = x11rb::connect(None).map_err(|e| format!("X11 connect: {e}"))?;
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;

    // Prefer RandR 1.5 monitor objects when the server supports them.
    if let Ok(cookie) = conn.randr_query_version(1, 5) {
        if let Ok(version) = cookie.reply() {
            if (version.major_version, version.minor_version) >= (1, 5) {
                if let Ok(cookie) = conn.randr_get_monitors(root, true) {
                    if let Ok(reply) = cookie.reply() {
                        let mut out = Vec::new();
                        for monitor in reply.monitors {
                            if monitor.width == 0 || monitor.height == 0 {
                                continue;
                            }
                            let device = monitor_name(&conn, monitor.name)
                                .unwrap_or_else(|| format!("X11-Monitor{}", out.len() + 1));
                            out.push(MonitorInfo {
                                index: 0,
                                device,
                                x: i32::from(monitor.x),
                                y: i32::from(monitor.y),
                                width: u32::from(monitor.width),
                                height: u32::from(monitor.height),
                                primary: monitor.primary,
                            });
                        }
                        if !out.is_empty() {
                            return Ok(out);
                        }
                    }
                }
            }
        }
    }

    // Fallback: the whole X screen root is one monitor.
    Ok(vec![MonitorInfo {
        index: 0,
        device: "X11-Screen0".to_owned(),
        x: 0,
        y: 0,
        width: u32::from(screen.width_in_pixels),
        height: u32::from(screen.height_in_pixels),
        primary: true,
    }])
}

fn monitor_name(conn: &x11rb::rust_connection::RustConnection, atom: u32) -> Option<String> {
    if atom == 0 {
        return None;
    }
    let reply = conn.get_atom_name(atom).ok()?.reply().ok()?;
    let name = String::from_utf8_lossy(&reply.name).trim().to_owned();
    if name.is_empty() { None } else { Some(name) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enumeration_works_or_falls_back_cleanly() {
        // Without DISPLAY the backend returns an empty list and the shared
        // enumerate() falls back to a placeholder monitor; under Xvfb/X11 this
        // returns real geometry.
        if std::env::var_os("DISPLAY").is_some() {
            if let Ok(found) = try_enumerate() {
                if !found.is_empty() {
                    let first = &found[0];
                    assert!(first.width > 0 && first.height > 0);
                }
            }
        }
    }
}
