use std::{env, fs, path::PathBuf};

// Explorer reads the executable's icon even when the window has its own
// WM_SETICON. Build the MSVC .res from the same artwork as the desktop app.
// This also works with rust-lld on builders without the Windows SDK tools.
fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows")
        || env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc")
    {
        return;
    }

    const RT_ICON: u16 = 3;
    const RT_GROUP_ICON: u16 = 14;
    const SIZES: [u16; 7] = [16, 24, 32, 48, 64, 128, 256];
    let mut res = Vec::with_capacity(32 * 1024);
    resource(&mut res, 0, 0, &[]); // Required null record.
    let mut group = Vec::with_capacity(6 + SIZES.len() * 14);
    group.extend([0, 0, 1, 0, SIZES.len() as u8, 0]);
    for size in SIZES {
        assert!(size <= 256, "icon size exceeds GRPICONDIRENTRY range: {size}");
        let path = format!("../../packaging/tray/hicolor/{size}x{size}/apps/hushmic.png");
        println!("cargo::rerun-if-changed={path}");
        let png = fs::read(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
        assert!(
            png.starts_with(b"\x89PNG\r\n\x1a\n"),
            "{path} is not a valid PNG image"
        );
        resource(&mut res, RT_ICON, size, &png);

        // GRPICONDIRENTRY uses zero for 256 px and an ID instead of an offset.
        group.extend([size as u8, size as u8, 0, 0, 1, 0, 32, 0]);
        group.extend((png.len() as u32).to_le_bytes());
        group.extend(size.to_le_bytes());
    }
    resource(&mut res, RT_GROUP_ICON, 1, &group);
    let output = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("hushmic.res");
    fs::write(&output, res).unwrap();
    println!("cargo::rustc-link-arg-bin=hushmic={}", output.display());
}

// A language-neutral RESOURCEHEADER with numeric type/name and DWORD alignment.
fn resource(res: &mut Vec<u8>, kind: u16, id: u16, data: &[u8]) {
    res.extend((data.len() as u32).to_le_bytes());
    res.extend(32u32.to_le_bytes());
    for word in [0xffff, kind, 0xffff, id] {
        res.extend(word.to_le_bytes());
    }
    res.extend([0; 16]);
    res.extend_from_slice(data);
    res.resize(res.len().next_multiple_of(4), 0);
}
