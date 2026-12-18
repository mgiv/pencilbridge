//! Native message box for startup failures in the windowed release build.

/// Show a blocking error dialog owned by no window (Windows).
#[cfg(target_os = "windows")]
pub fn show_error(title: &str, message: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MessageBoxW,
    };

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }
    let title = wide(title);
    let message = wide(message);
    // SAFETY: Both strings are NUL-terminated and outlive the call; no owner window is needed.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            message.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
        );
    }
}

#[cfg(not(target_os = "windows"))]
pub fn show_error(_title: &str, _message: &str) {}
