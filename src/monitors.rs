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

/// How the stream is composed from the available displays.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayMode {
    /// Capture one selected display.
    Single,
    /// Capture every display in one top-aligned horizontal canvas.
    SideBySide,
}

impl DisplayMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "single" | "one" => Some(Self::Single),
            "side_by_side" | "side-by-side" | "sidebyside" | "side" | "all" => {
                Some(Self::SideBySide)
            }
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Single => "single",
            Self::SideBySide => "side_by_side",
        }
    }
}

/// One display placed inside the composed stream canvas (native pixels before
/// the stream is fitted to the quality preset and 1080p ceiling).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisplayPanel {
    pub monitor: MonitorInfo,
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Geometry of the captured stream canvas and its display panels. Normalized
/// browser pointer/touch coordinates are relative to this canvas; input on a
/// panel maps back to that panel's physical monitor pixels.
#[derive(Clone, Debug, PartialEq)]
pub struct DisplayLayout {
    pub mode: DisplayMode,
    pub width: u32,
    pub height: u32,
    pub panels: Vec<DisplayPanel>,
}

impl DisplayLayout {
    pub fn single(monitor: &MonitorInfo) -> Self {
        let width = monitor.width.max(2);
        let height = monitor.height.max(2);
        Self {
            mode: DisplayMode::Single,
            width,
            height,
            panels: vec![DisplayPanel {
                monitor: monitor.clone(),
                x: 0,
                y: 0,
                width,
                height,
            }],
        }
    }

    /// Arrange all displays left-to-right in physical desktop order, aligned at
    /// the top. Shorter displays leave black canvas below them.
    pub fn side_by_side(monitors: &[MonitorInfo]) -> Self {
        let mut ordered: Vec<&MonitorInfo> = monitors.iter().collect();
        ordered.sort_by_key(|m| (m.x, m.y, m.index));
        let mut panels = Vec::with_capacity(ordered.len());
        let mut cursor_x: u32 = 0;
        let mut height: u32 = 2;
        for monitor in ordered {
            let width = monitor.width.max(2);
            let panel_h = monitor.height.max(2);
            panels.push(DisplayPanel {
                monitor: monitor.clone(),
                x: cursor_x,
                y: 0,
                width,
                height: panel_h,
            });
            cursor_x = cursor_x.saturating_add(width);
            height = height.max(panel_h);
        }
        Self {
            mode: DisplayMode::SideBySide,
            width: cursor_x.max(2),
            height,
            panels,
        }
    }

    /// Find the panel under normalized stream coordinates and return its index
    /// plus panel-local normalized coordinates (0..1 inside that monitor).
    pub fn panel_at(&self, x_norm: f32, y_norm: f32) -> Option<(usize, f32, f32)> {
        if self.panels.is_empty() {
            return None;
        }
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
        if self.panels.len() == 1 {
            return Some((0, x, y));
        }
        let px = x * self.width as f32;
        let mut chosen = self.panels.len() - 1;
        for (i, panel) in self.panels.iter().enumerate() {
            let start = panel.x as f32;
            let end = (panel.x.saturating_add(panel.width)) as f32;
            if px >= start && px < end {
                chosen = i;
                break;
            }
        }
        let panel = &self.panels[chosen];
        let local_x =
            ((x * self.width as f32 - panel.x as f32) / panel.width.max(1) as f32).clamp(0.0, 1.0);
        let local_y = ((y * self.height as f32 - panel.y as f32) / panel.height.max(1) as f32)
            .clamp(0.0, 1.0);
        Some((chosen, local_x, local_y))
    }

    /// Map normalized stream coordinates to physical screen pixels on the
    /// selected display panel.
    pub fn point_pixel(&self, x_norm: f32, y_norm: f32) -> Option<(i32, i32)> {
        let (idx, local_x, local_y) = self.panel_at(x_norm, y_norm)?;
        Some(self.panels[idx].monitor.pixel_at(local_x, local_y))
    }

    /// If a physical cursor position lies inside one of the panels, return its
    /// normalized position on the composed stream canvas.
    pub fn cursor_normalized(&self, px: i32, py: i32) -> Option<(f32, f32)> {
        for panel in &self.panels {
            let m = &panel.monitor;
            if m.width == 0 || m.height == 0 {
                continue;
            }
            let inside = px >= m.x
                && py >= m.y
                && (px as i64) < m.x as i64 + m.width as i64
                && (py as i64) < m.y as i64 + m.height as i64;
            if !inside {
                continue;
            }
            let local_x =
                ((px - m.x) as f32 / m.width.saturating_sub(1).max(1) as f32).clamp(0.0, 1.0);
            let local_y =
                ((py - m.y) as f32 / m.height.saturating_sub(1).max(1) as f32).clamp(0.0, 1.0);
            let cx = ((panel.x as f32 + local_x * panel.width as f32) / self.width.max(1) as f32)
                .clamp(0.0, 1.0);
            let cy = ((panel.y as f32 + local_y * panel.height as f32) / self.height.max(1) as f32)
                .clamp(0.0, 1.0);
            return Some((cx, cy));
        }
        None
    }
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

    fn monitor(index: usize, x: i32, y: i32, width: u32, height: u32) -> MonitorInfo {
        MonitorInfo {
            index,
            device: format!("TEST{index}"),
            x,
            y,
            width,
            height,
            primary: index == 0,
        }
    }

    #[test]
    fn single_layout_maps_norm_coordinates_exactly() {
        let m = monitor(0, 100, 50, 1920, 1080);
        let layout = DisplayLayout::single(&m);
        assert_eq!(layout.width, 1920);
        assert_eq!(layout.height, 1080);
        assert_eq!(layout.panel_at(0.25, 0.75), Some((0, 0.25, 0.75)));
        assert_eq!(layout.point_pixel(0.5, 0.5), Some((100 + 960, 50 + 540)));
        let (cx, cy) = layout.cursor_normalized(100 + 960, 50 + 540).unwrap();
        assert!((cx - 0.5).abs() < 0.001 && (cy - 0.5).abs() < 0.001);
    }

    #[test]
    fn side_by_side_layout_orders_by_physical_position_and_maps_panels() {
        let right = monitor(0, 1920, 0, 1920, 1080);
        let left = monitor(1, 0, 0, 1440, 900);
        let layout = DisplayLayout::side_by_side(&[right.clone(), left.clone()]);
        // Physical left-to-right order, regardless of primary-first list order.
        assert_eq!(layout.width, 3360);
        assert_eq!(layout.height, 1080);
        assert_eq!(layout.panels[0].monitor.index, 1);
        assert_eq!(layout.panels[0].x, 0);
        assert_eq!(layout.panels[1].monitor.index, 0);
        assert_eq!(layout.panels[1].x, 1440);

        let (idx, lx, ly) = layout.panel_at(0.1, 0.5).unwrap();
        assert_eq!(idx, 0);
        assert!((lx - (0.1 * 3360.0 / 1440.0)).abs() < 0.001);
        assert!((ly - (0.5 * 1080.0 / 900.0)).abs() < 0.001);
        let (px, py) = layout.point_pixel(0.1, 0.5).unwrap();
        assert!(px >= left.x && px < left.x + left.width as i32);
        assert!(py >= left.y && py < left.y + left.height as i32);

        // Right panel starts at 1440/3360 of the canvas width.
        let (idx, lx, _) = layout.panel_at(1440.0 / 3360.0 + 0.001, 0.2).unwrap();
        assert_eq!(idx, 1);
        assert!(lx < 0.01);
        let (px, py) = layout.point_pixel(0.9, 0.25).unwrap();
        assert!(px >= right.x && px < right.x + right.width as i32);
        assert!(py >= right.y && py < right.y + right.height as i32);

        // Cursor on the shorter left panel maps to the upper-left part of the
        // composite, not vertically stretched across the full canvas.
        let (cx, cy) = layout.cursor_normalized(720, 450).unwrap();
        assert!((cx - (720.0 / 3360.0)).abs() < 0.001);
        assert!((cy - (450.0 / 1080.0)).abs() < 0.001);
        assert_eq!(layout.cursor_normalized(-50, 10), None);
    }

    #[test]
    fn display_mode_parses_wire_names() {
        assert_eq!(DisplayMode::parse("single"), Some(DisplayMode::Single));
        assert_eq!(
            DisplayMode::parse("side_by_side"),
            Some(DisplayMode::SideBySide)
        );
        assert_eq!(DisplayMode::parse("side"), Some(DisplayMode::SideBySide));
        assert_eq!(DisplayMode::parse("nope"), None);
        assert_eq!(DisplayMode::SideBySide.as_str(), "side_by_side");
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
