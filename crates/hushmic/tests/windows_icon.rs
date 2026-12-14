#![cfg(all(windows, target_env = "msvc"))]

#[test]
fn explorer_can_extract_the_desktop_icon() {
    use windows::core::HSTRING;
    use windows::Win32::UI::Shell::ExtractIconExW;
    use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, PrivateExtractIconsW, HICON};

    // Test the linked executable, since the title bar and tray load PNGs
    // independently and can look correct even when Explorer shows a fallback.
    let exe_path = env!("CARGO_BIN_EXE_hushmic");
    let path = HSTRING::from(exe_path);
    let mut large = HICON::default();
    let mut small = HICON::default();
    let count = unsafe { ExtractIconExW(&path, 0, Some(&mut large), Some(&mut small), 1) };
    assert_eq!(count, 2);
    assert!(!large.is_invalid());
    assert!(!small.is_invalid());
    unsafe {
        DestroyIcon(large).unwrap();
        DestroyIcon(small).unwrap();
    }

    let wide: Vec<u16> = exe_path.encode_utf16().chain(std::iter::once(0)).collect();
    assert!(
        wide.len() <= 260,
        "executable path exceeds MAX_PATH for PrivateExtractIconsW: {exe_path}"
    );
    let mut filename = [0u16; 260];
    filename[..wide.len()].copy_from_slice(&wide);
    for size in [16i32, 24, 32, 48, 64, 128, 256] {
        let mut extracted = [HICON::default()];
        let mut icon_id = 0u32;
        let got = unsafe {
            PrivateExtractIconsW(
                &filename,
                0,
                size,
                size,
                Some(&mut extracted),
                Some(&mut icon_id),
                0,
            )
        };
        assert_eq!(got, 1, "failed extracting {size}x{size} desktop icon");
        assert!(
            !extracted[0].is_invalid(),
            "invalid {size}x{size} HICON extracted"
        );
        unsafe { DestroyIcon(extracted[0]) }.unwrap();
    }
}
