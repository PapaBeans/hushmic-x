//! Native Win32 HWND handle wrapper and AppUserModelID registration.

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
use windows::Win32::UI::WindowsAndMessaging::{
    PostMessageW, SetForegroundWindow, ShowWindow, SW_HIDE, SW_RESTORE, WM_NULL,
};

/// Stable Windows AppUserModelID used for taskbar grouping and toast attribution.
pub const APP_USER_MODEL_ID: &str = "org.hushmic.HushMic";

/// Register [`APP_USER_MODEL_ID`] on the current process before creating the window.
pub fn register_app_id() -> Result<(), String> {
    let wide: Vec<u16> = APP_USER_MODEL_ID
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe { SetCurrentProcessExplicitAppUserModelID(PCWSTR(wide.as_ptr())) }
        .map_err(|e| format!("SetCurrentProcessExplicitAppUserModelID failed: {e}"))
}

/// Lightweight Send+Sync wrapper around a Win32 `HWND` for background threads
/// (tray click handlers, second-instance signals) to wake or restore the UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DesktopWindow {
    hwnd: isize,
}

impl DesktopWindow {
    /// Extract the Win32 `HWND` from an eframe `CreationContext`.
    pub fn from_creation_context(cc: &eframe::CreationContext<'_>) -> Option<Self> {
        let handle = cc.window_handle().ok()?;
        match handle.as_raw() {
            RawWindowHandle::Win32(win32) => Some(Self {
                hwnd: win32.hwnd.get(),
            }),
            _ => None,
        }
    }

    fn as_hwnd(self) -> HWND {
        HWND(self.hwnd as *mut std::ffi::c_void)
    }

    /// Restore a minimized or hidden window and bring it to the foreground.
    pub fn restore(self) {
        let hwnd = self.as_hwnd();
        unsafe {
            let _ = ShowWindow(hwnd, SW_RESTORE);
            let _ = SetForegroundWindow(hwnd);
        }
    }

    /// Hide the window (used when minimizing cleanly to the system tray).
    pub fn hide(self) {
        unsafe {
            let _ = ShowWindow(self.as_hwnd(), SW_HIDE);
        }
    }

    /// Post a harmless `WM_NULL` message so a blocked UI event loop wakes up.
    pub fn wake(self) {
        unsafe {
            let _ = PostMessageW(Some(self.as_hwnd()), WM_NULL, WPARAM(0), LPARAM(0));
        }
    }
}
