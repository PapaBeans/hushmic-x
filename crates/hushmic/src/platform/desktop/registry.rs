//! Native Win32 Registry and SystemParametersInfo queries for autostart,
//! Windows Light/Dark app theme, and reduced-motion preferences.

use std::ffi::c_void;

use hushmic_core::types::{Look, Scheme};
use windows::core::PCWSTR;
use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_DWORD, REG_SZ, REG_VALUE_TYPE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    SystemParametersInfoW, SPI_GETCLIENTAREAANIMATION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
};

const AUTOSTART_RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const AUTOSTART_VALUE_NAME: &str = "HushMic";
const PERSONALIZE_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize";
const APPS_USE_LIGHT_THEME: &str = "AppsUseLightTheme";

/// Quote an executable path cleanly for the `HKCU\...\Run` command value.
pub fn format_run_command(exe_path: &str, args: &str) -> String {
    let trimmed = exe_path.trim();
    if args.is_empty() {
        format!("\"{trimmed}\"")
    } else {
        format!("\"{trimmed}\" {args}")
    }
}

/// Check whether HushMic's HKCU Run autostart entry is currently present.
pub fn is_autostart_enabled() -> Result<bool, String> {
    let subkey = wide(AUTOSTART_RUN_KEY);
    let value = wide(AUTOSTART_VALUE_NAME);
    let mut hkey = HKEY::default();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_READ,
            &mut hkey,
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(false);
    }
    if status.is_err() {
        return Err(format!("RegOpenKeyExW failed: {:?}", status));
    }
    let _guard = KeyGuard(hkey);

    let mut kind = REG_VALUE_TYPE(0);
    let mut bytes = 0u32;
    let query = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(value.as_ptr()),
            None,
            Some(&mut kind),
            None,
            Some(&mut bytes),
        )
    };
    if query == ERROR_FILE_NOT_FOUND {
        return Ok(false);
    }
    if query.is_err() {
        return Err(format!("RegQueryValueExW failed: {:?}", query));
    }
    Ok(bytes > 0)
}

/// Enable or disable HushMic's HKCU `Run` autostart value using native Win32 Registry APIs.
pub fn set_autostart_enabled(enabled: bool, command: &str) -> Result<(), String> {
    let subkey = wide(AUTOSTART_RUN_KEY);
    let value = wide(AUTOSTART_VALUE_NAME);
    let mut hkey = HKEY::default();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_SET_VALUE,
            &mut hkey,
        )
    };
    if status.is_err() {
        return Err(format!("RegOpenKeyExW (write) failed: {:?}", status));
    }
    let _guard = KeyGuard(hkey);

    if enabled {
        let data = wide(command);
        let bytes = unsafe {
            std::slice::from_raw_parts(data.as_ptr().cast::<u8>(), data.len() * 2)
        };
        let set = unsafe {
            RegSetValueExW(
                hkey,
                PCWSTR(value.as_ptr()),
                Some(0),
                REG_SZ,
                Some(bytes),
            )
        };
        if set.is_err() {
            return Err(format!("RegSetValueExW failed: {:?}", set));
        }
    } else {
        let del = unsafe { RegDeleteValueW(hkey, PCWSTR(value.as_ptr())) };
        if del.is_err() && del != ERROR_FILE_NOT_FOUND {
            return Err(format!("RegDeleteValueW failed: {:?}", del));
        }
    }
    Ok(())
}

/// Read `HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize\AppsUseLightTheme`.
pub fn system_scheme() -> Option<Scheme> {
    let subkey = wide(PERSONALIZE_KEY);
    let value = wide(APPS_USE_LIGHT_THEME);
    let mut hkey = HKEY::default();
    let open = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_READ,
            &mut hkey,
        )
    };
    if open.is_err() {
        return None;
    }
    let _guard = KeyGuard(hkey);

    let mut kind = REG_VALUE_TYPE(0);
    let mut raw: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    let query = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(value.as_ptr()),
            None,
            Some(&mut kind),
            Some((&mut raw as *mut u32).cast::<u8>()),
            Some(&mut size),
        )
    };
    if query.is_err() || kind != REG_DWORD || size != std::mem::size_of::<u32>() as u32 {
        return None;
    }
    Some(if raw == 0 { Scheme::Dark } else { Scheme::Light })
}

/// Query Windows animation preference (`SPI_GETCLIENTAREAANIMATION`); returns
/// `Some(true)` when animations are turned off (reduced motion requested).
pub fn system_reduced_motion() -> Option<bool> {
    let mut animations_enabled: i32 = 1;
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&mut animations_enabled as *mut i32).cast::<c_void>()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    if ok.is_ok() {
        Some(animations_enabled == 0)
    } else {
        None
    }
}

/// Read Windows' current desktop look (`scheme` + `reduced_motion`).
pub fn system_look() -> Look {
    Look {
        scheme: system_scheme(),
        reduced_motion: system_reduced_motion(),
    }
}

struct KeyGuard(HKEY);

impl Drop for KeyGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_run_command_with_quoted_path_and_args() {
        assert_eq!(
            format_run_command(r"C:\Program Files\HushMic\hushmic.exe", "--tray"),
            "\"C:\\Program Files\\HushMic\\hushmic.exe\" --tray"
        );
        assert_eq!(
            format_run_command(r"C:\HushMic\hushmic.exe", ""),
            "\"C:\\HushMic\\hushmic.exe\""
        );
    }

    #[test]
    fn system_look_reads_without_panicking() {
        let look = system_look();
        // Either readable on this Windows host or None in constrained environments; never panics.
        let _ = (look.scheme, look.reduced_motion);
    }
}
