//! Display enumeration and per-monitor geometry.
//!
//! `MonitorInfo` and coordinate mapping are shared; enumeration is dispatched
//! to the platform backend:
//! - Windows: Win32 virtual-screen coordinates with per-monitor DPI awareness.
//! - Linux: X11 RandR 1.5 monitor objects (falls back to the X screen root).
//! - Other targets: a placeholder 1920×1080 monitor so the UI/tests still run.

/// A physical display in virtual-screen coordinates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MonitorInfo {
    /// Zero-based index in the sorted monitor list.
    pub index: usize,
    /// GDI device name on Windows, RandR monitor name on Linux, for example `\\.\DISPLAY1`.
    pub device: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

impl MonitorInfo {
    /// Short label used in the desktop app and browser.
    pub fn label(&self) -> String {
        let primary = if self.primary { " · primary" } else { "" };
        format!(
            "Display {} · {}×{}{}",
            self.index + 1,
            self.width,
            self.height,
            primary
        )
    }

    pub fn pixel_at(&self, x_norm: f32, y_norm: f32) -> (i32, i32) {
        let x = if x_norm.is_finite() {
            x_norm.clamp(0.0, 1.0)
        } else {
            0.5
        };
        let y = if y_norm.is_finite() {
            y_norm.clamp(0.0, 1.0)
        } else {
            0.5
        };
        let px = self.x + (x * (self.width.saturating_sub(1)) as f32).round() as i32;
        let py = self.y + (y * (self.height.saturating_sub(1)) as f32).round() as i32;
        (px, py)
    }
}

#[cfg(target_os = "windows")]
#[path = "monitors_windows.rs"]
mod backend;
#[cfg(target_os = "linux")]
#[path = "monitors_linux.rs"]
mod backend;
#[cfg(not(any(target_os = "windows", target_os = "linux")))]
#[path = "monitors_unsupported.rs"]
mod backend;

/// Opt this process into per-monitor DPI awareness as early as possible.
/// No-op on platforms that do not need it (X11 reports device pixels).
pub fn ensure_dpi_awareness() {
    backend::ensure_dpi_awareness();
}

/// Enumerate active displays, primary first, then left-to-right/top-to-bottom.
pub fn enumerate() -> Vec<MonitorInfo> {
    ensure_dpi_awareness();
    let mut found = backend::enumerate();
    if found.is_empty() {
        found.push(MonitorInfo {
            index: 0,
            device: backend::fallback_device().to_owned(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            primary: true,
        });
    }
    // X11/RandR and some virtual displays can report every monitor as
    // non-primary; keep the "primary first" invariant for the UI and default
    // monitor selection by promoting the first enumerated display.
    if !found.iter().any(|m| m.primary) {
        if let Some(first) = found.first_mut() {
            first.primary = true;
        }
    }
    found.sort_by(|a, b| {
        b.primary
            .cmp(&a.primary)
            .then(a.x.cmp(&b.x))
            .then(a.y.cmp(&b.y))
    });
    for (i, m) in found.iter_mut().enumerate() {
        m.index = i;
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pixel_mapping_stays_inside_the_monitor() {
        let m = MonitorInfo {
            index: 1,
            device: "TEST".into(),
            x: 1920,
            y: 176,
            width: 1440,
            height: 900,
            primary: false,
        };
        assert_eq!(m.pixel_at(0.0, 0.0), (1920, 176));
        assert_eq!(m.pixel_at(1.0, 1.0), (1920 + 1439, 176 + 899));
        assert_eq!(m.pixel_at(0.5, 0.5), (1920 + 720, 176 + 450));
        assert_eq!(m.pixel_at(f32::NAN, 5.0), (1920 + 720, 176 + 899));
        assert_eq!(m.pixel_at(-3.0, -2.0), (1920, 176));
    }

    #[test]
    fn enumeration_has_sorted_indices() {
        let monitors = enumerate();
        assert!(!monitors.is_empty());
        assert!(monitors[0].primary);
        for (i, m) in monitors.iter().enumerate() {
            assert_eq!(m.index, i);
            assert!(m.width > 0 && m.height > 0);
        }
    }
}
