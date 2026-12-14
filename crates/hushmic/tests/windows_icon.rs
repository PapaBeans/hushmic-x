#![cfg(all(windows, target_env = "msvc"))]

#[test]
fn explorer_can_extract_the_desktop_icon() {
    use windows::core::HSTRING;
    use windows::Win32::UI::Shell::ExtractIconExW;
    use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, HICON};

    // Test the linked executable, since the title bar and tray load PNGs
    // independently and can look correct even when Explorer shows a fallback.
    let path = HSTRING::from(env!("CARGO_BIN_EXE_hushmic"));
    let mut icon = HICON::default();
    let count = unsafe { ExtractIconExW(&path, 0, Some(&mut icon), None, 1) };
    assert_eq!(count, 1);
    assert!(!icon.is_invalid());
    unsafe { DestroyIcon(icon) }.unwrap();
}
