//! Placeholder display enumeration for targets without a native backend.
//! Returns no monitors; the shared enumerate() supplies a 1920×1080 placeholder.

use crate::monitors::MonitorInfo;

pub fn ensure_dpi_awareness() {}

pub fn fallback_device() -> &'static str {
    "Desktop"
}

pub fn enumerate() -> Vec<MonitorInfo> {
    Vec::new()
}
