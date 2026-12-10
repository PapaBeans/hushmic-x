//! Global Win32 hotkeys (`RegisterHotKey` + `GetAsyncKeyState` release tracking)
//! bound to `hushmic_core::types::ShortcutAction`.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};

use hushmic_core::types::ShortcutAction;

/// Bitmask matching Win32 `RegisterHotKey` modifier flags.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modifiers(u32);

impl Modifiers {
    pub const NONE: Self = Self(0);
    pub const ALT: Self = Self(0x0001);
    pub const CONTROL: Self = Self(0x0002);
    pub const SHIFT: Self = Self(0x0004);
    pub const WINDOWS: Self = Self(0x0008);

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub const fn bits(self) -> u32 {
        self.0
    }
}

/// Parsed keyboard shortcut chord (`modifiers` + Win32 virtual key code).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shortcut {
    pub modifiers: Modifiers,
    pub virtual_key: u16,
}

/// A bindable shortcut pairing an action with a parsed Win32 key chord.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShortcutRegistration {
    pub action: ShortcutAction,
    pub shortcut: Shortcut,
}

/// Events emitted by [`Hotkeys`], supporting both toggle and push-to-talk/mute actions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShortcutEvent {
    Pressed(ShortcutAction),
    Released(ShortcutAction),
}

/// Parse user text such as `"Ctrl+Alt+M"`, `"Win+Shift+F9"`, or `"Pause"`
/// into a Win32 [`Shortcut`].
pub fn parse_shortcut(text: &str) -> Result<Shortcut, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("shortcut string is empty".into());
    }
    let mut modifiers = Modifiers::NONE;
    let mut virtual_key: Option<u16> = None;

    for raw in trimmed.split('+') {
        let token = raw.trim();
        if token.is_empty() {
            return Err(format!("invalid empty token in shortcut \"{trimmed}\""));
        }
        let upper = token.to_ascii_uppercase();
        match upper.as_str() {
            "CTRL" | "CONTROL" => modifiers = modifiers.union(Modifiers::CONTROL),
            "ALT" => modifiers = modifiers.union(Modifiers::ALT),
            "SHIFT" => modifiers = modifiers.union(Modifiers::SHIFT),
            "WIN" | "SUPER" | "META" | "WINDOWS" => {
                modifiers = modifiers.union(Modifiers::WINDOWS)
            }
            _ => {
                if virtual_key.is_some() {
                    return Err(format!(
                        "multiple primary keys specified in shortcut \"{trimmed}\""
                    ));
                }
                virtual_key = Some(parse_vk(&upper)?);
            }
        }
    }

    let vk = virtual_key
        .ok_or_else(|| format!("shortcut \"{trimmed}\" has modifiers without a key"))?;
    Ok(Shortcut {
        modifiers,
        virtual_key: vk,
    })
}

fn parse_vk(upper: &str) -> Result<u16, String> {
    if upper.len() == 1 {
        let b = upper.as_bytes()[0];
        if b.is_ascii_alphanumeric() {
            return Ok(u16::from(b));
        }
    }
    if let Some(num) = upper.strip_prefix('F').and_then(|s| s.parse::<u16>().ok()) {
        if (1..=24).contains(&num) {
            return Ok(0x70 + (num - 1));
        }
    }
    Ok(match upper {
        "SPACE" => 0x20,
        "TAB" => 0x09,
        "ENTER" | "RETURN" => 0x0D,
        "ESC" | "ESCAPE" => 0x1B,
        "BACKSPACE" | "BACK" => 0x08,
        "DELETE" | "DEL" => 0x2E,
        "INSERT" | "INS" => 0x2D,
        "HOME" => 0x24,
        "END" => 0x23,
        "PAGEUP" | "PGUP" => 0x21,
        "PAGEDOWN" | "PGDN" => 0x22,
        "UP" => 0x26,
        "DOWN" => 0x28,
        "LEFT" => 0x25,
        "RIGHT" => 0x27,
        "PAUSE" => 0x13,
        "CAPSLOCK" => 0x14,
        "SCROLLLOCK" => 0x91,
        "PRINTSCREEN" | "PRTSC" => 0x2C,
        "OEM_MINUS" | "MINUS" | "-" => 0xBD,
        "OEM_PLUS" | "EQUALS" | "=" => 0xBB,
        "OEM_4" | "[" => 0xDB,
        "OEM_6" | "]" => 0xDD,
        "OEM_5" | "\\" => 0xDC,
        "OEM_1" | ";" => 0xBA,
        "OEM_7" | "'" => 0xDE,
        "OEM_COMMA" | "," => 0xBC,
        "OEM_PERIOD" | "." => 0xBE,
        "OEM_2" | "/" => 0xBF,
        "OEM_3" | "`" => 0xC0,
        other => return Err(format!("unrecognized virtual key \"{other}\"")),
    })
}

/// Manages a background message loop thread holding active Win32 `RegisterHotKey`
/// bindings and releasing any held push-to-talk/mute state when dropped.
pub struct Hotkeys {
    stop: Arc<AtomicBool>,
    events: mpsc::Receiver<ShortcutEvent>,
    worker: Option<JoinHandle<()>>,
}

impl Hotkeys {
    /// Register `registrations` on a dedicated Win32 message thread.
    pub fn start(
        registrations: Vec<ShortcutRegistration>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_worker = Arc::clone(&stop);
        let (event_tx, events) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("hushmic-hotkeys".into())
            .spawn(move || win32::run(registrations, stop_worker, event_tx, ready_tx, wake))
            .map_err(|e| format!("starting HushMic hotkeys thread failed: {e}"))?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                stop,
                events,
                worker: Some(worker),
            }),
            Ok(Err(err)) => {
                let _ = worker.join();
                Err(err)
            }
            Err(_) => {
                let _ = worker.join();
                Err("HushMic hotkeys thread exited during startup".into())
            }
        }
    }

    /// Drain all queued shortcut events without blocking.
    pub fn poll(&self) -> Vec<ShortcutEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.events.try_recv() {
            out.push(ev);
        }
        out
    }
}

impl Drop for Hotkeys {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

mod win32 {
    use super::*;

    const WM_HOTKEY: u32 = 0x0312;
    const PM_REMOVE: u32 = 0x0001;
    const MOD_NOREPEAT: u32 = 0x4000;

    #[repr(C)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    struct Message {
        hwnd: *mut c_void,
        message: u32,
        w_param: usize,
        l_param: isize,
        time: u32,
        point: Point,
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn RegisterHotKey(hwnd: *mut c_void, id: i32, modifiers: u32, virtual_key: u32) -> i32;
        fn UnregisterHotKey(hwnd: *mut c_void, id: i32) -> i32;
        fn PeekMessageW(
            message: *mut Message,
            hwnd: *mut c_void,
            min: u32,
            max: u32,
            remove: u32,
        ) -> i32;
        fn GetAsyncKeyState(virtual_key: i32) -> i16;
        fn Sleep(milliseconds: u32);
    }

    struct Active {
        action: ShortcutAction,
        shortcut: Shortcut,
        down: bool,
    }

    pub(super) fn run(
        registrations: Vec<ShortcutRegistration>,
        stop: Arc<AtomicBool>,
        events: mpsc::Sender<ShortcutEvent>,
        ready: mpsc::SyncSender<Result<(), String>>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) {
        let mut active = Vec::with_capacity(registrations.len());
        for (index, registration) in registrations.iter().enumerate() {
            let result = unsafe {
                RegisterHotKey(
                    std::ptr::null_mut(),
                    index as i32 + 1,
                    registration.shortcut.modifiers.bits() | MOD_NOREPEAT,
                    u32::from(registration.shortcut.virtual_key),
                )
            };
            if result == 0 {
                let error = std::io::Error::last_os_error();
                unregister(active.len());
                let _ = ready.send(Err(format!(
                    "Windows could not register {} ({}): {error}; the chord may already be in use",
                    registration.action.id(),
                    describe(registration.shortcut),
                )));
                return;
            }
            active.push(Active {
                action: registration.action,
                shortcut: registration.shortcut,
                down: false,
            });
        }
        if ready.send(Ok(())).is_err() {
            unregister(active.len());
            return;
        }

        let ids: HashMap<usize, usize> =
            active.iter().enumerate().map(|(i, _)| (i + 1, i)).collect();
        let mut message = Message {
            hwnd: std::ptr::null_mut(),
            message: 0,
            w_param: 0,
            l_param: 0,
            time: 0,
            point: Point { x: 0, y: 0 },
        };
        while !stop.load(Ordering::Acquire) {
            while unsafe { PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, PM_REMOVE) } != 0
            {
                if message.message == WM_HOTKEY {
                    if let Some(&index) = ids.get(&message.w_param) {
                        if !active[index].down {
                            active[index].down = true;
                            if events
                                .send(ShortcutEvent::Pressed(active[index].action))
                                .is_ok()
                            {
                                wake();
                            } else {
                                stop.store(true, Ordering::Release);
                                break;
                            }
                        }
                    }
                }
            }
            for binding in &mut active {
                if binding.down && !chord_down(binding.shortcut) {
                    binding.down = false;
                    if events
                        .send(ShortcutEvent::Released(binding.action))
                        .is_ok()
                    {
                        wake();
                    } else {
                        stop.store(true, Ordering::Release);
                        break;
                    }
                }
            }
            unsafe { Sleep(4) };
        }

        // Fail-closed release on shutdown so push-to-talk/mute does not stay latched.
        for binding in active.iter_mut().filter(|binding| binding.down) {
            if events
                .send(ShortcutEvent::Released(binding.action))
                .is_ok()
            {
                wake();
            }
            binding.down = false;
        }
        unregister(active.len());
    }

    fn chord_down(shortcut: Shortcut) -> bool {
        if !key_down(shortcut.virtual_key) {
            return false;
        }
        [
            (Modifiers::ALT, 0x12, None),
            (Modifiers::CONTROL, 0x11, None),
            (Modifiers::SHIFT, 0x10, None),
            (Modifiers::WINDOWS, 0x5b, Some(0x5c)),
        ]
        .into_iter()
        .all(|(modifier, key, right_key)| {
            !shortcut.modifiers.contains(modifier)
                || key_down(key)
                || right_key.is_some_and(key_down)
        })
    }

    fn key_down(key: u16) -> bool {
        unsafe { GetAsyncKeyState(i32::from(key)) as u16 & 0x8000 != 0 }
    }

    fn unregister(count: usize) {
        for id in 1..=count as i32 {
            unsafe { UnregisterHotKey(std::ptr::null_mut(), id) };
        }
    }

    fn describe(shortcut: Shortcut) -> String {
        let mut parts = Vec::new();
        for (modifier, label) in [
            (Modifiers::CONTROL, "Ctrl"),
            (Modifiers::ALT, "Alt"),
            (Modifiers::SHIFT, "Shift"),
            (Modifiers::WINDOWS, "Win"),
        ] {
            if shortcut.modifiers.contains(modifier) {
                parts.push(label.to_owned());
            }
        }
        parts.push(format!("VK_{:02X}", shortcut.virtual_key));
        parts.join("+")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_shortcut_chords() {
        let s = parse_shortcut("Ctrl+Alt+M").unwrap();
        assert_eq!(s.modifiers, Modifiers::CONTROL.union(Modifiers::ALT));
        assert_eq!(s.virtual_key, u16::from(b'M'));

        let f9 = parse_shortcut("Win + Shift + F9").unwrap();
        assert_eq!(f9.modifiers, Modifiers::WINDOWS.union(Modifiers::SHIFT));
        assert_eq!(f9.virtual_key, 0x78);

        let bare = parse_shortcut("Pause").unwrap();
        assert_eq!(bare.modifiers, Modifiers::NONE);
        assert_eq!(bare.virtual_key, 0x13);
    }

    #[test]
    fn rejects_empty_or_bare_modifier_chords() {
        assert!(parse_shortcut("").is_err());
        assert!(parse_shortcut("Ctrl+Alt").is_err());
        assert!(parse_shortcut("Ctrl+A+B").is_err());
        assert!(parse_shortcut("Ctrl+UnknownKey").is_err());
    }

    #[test]
    fn empty_hotkeys_service_starts_and_drops_cleanly() {
        let hotkeys = Hotkeys::start(Vec::new(), Arc::new(|| {})).unwrap();
        assert!(hotkeys.poll().is_empty());
    }
}
