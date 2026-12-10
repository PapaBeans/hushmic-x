//! Windows desktop shell services: single-instance lock, HWND control,
//! global hotkeys, system tray, toast notifications, and Registry theme/autostart.

pub mod desktop_window;
pub mod hotkeys;
pub mod instance;
pub mod notifications;
pub mod registry;
pub mod tray;

pub use desktop_window::{register_app_id, DesktopWindow, APP_USER_MODEL_ID};
pub use hotkeys::{
    parse_shortcut, Hotkeys, Modifiers, Shortcut, ShortcutEvent, ShortcutRegistration,
};
pub use instance::Instance;
pub use notifications::Notifier;
pub use registry::{
    is_autostart_enabled, set_autostart_enabled, system_look, system_reduced_motion,
    system_scheme,
};
pub use tray::{Tray, TrayAction, TrayMic, TraySnapshot};
