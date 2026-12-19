//! PencilBridge: turn an iPad + Apple Pencil (or any browser pointer) into a
//! LAN drawing tablet for a Windows or Linux PC. The desktop app is built with
//! the Rune UI framework; this library holds the capture, streaming, input
//! injection and web-server core. Platform-specific capture, display and mouse
//! backends live in `capture_*.rs`, `monitors_*.rs` and `input_*.rs`.

pub mod app;
pub mod capture;
pub mod crypto;
pub mod dialog;
pub mod input;
pub mod monitors;
pub mod protocol;
pub mod scheduler;
pub mod server;
pub mod stream;
pub mod tls;
pub mod trust;
