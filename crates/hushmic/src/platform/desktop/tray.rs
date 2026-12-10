//! Windows system tray integration backed by `tray-icon` and shared PNG assets
//! from `crate::branding`.

use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::appstate::{Mode, Model, Strength};

use super::desktop_window::DesktopWindow;

/// Action triggered by clicking the tray icon or selecting one of its menu entries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrayAction {
    Show,
    Hide,
    Setup,
    Quit,
    SetMode(Mode),
    SetModel(Model),
    SetStrength(Strength),
    SelectMicrophone(Option<String>),
}

/// Microphone entry shown in the tray's Microphone submenu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrayMic {
    pub id: String,
    pub label: String,
}

/// Minimal snapshot needed to keep the native Windows tray icon & menu in sync.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TraySnapshot {
    pub mode: Mode,
    pub model: Model,
    pub strength: Strength,
    pub microphones: Vec<TrayMic>,
    pub selected_microphone: Option<String>,
    pub window_visible: bool,
    pub attention: Option<String>,
}

/// Owns the Windows taskbar notification icon and dispatches menu/click events
/// back to the UI thread.
pub struct Tray {
    icon: TrayIcon,
    actions: mpsc::Receiver<TrayAction>,
    stop_events: mpsc::Sender<()>,
    worker: Option<JoinHandle<()>>,
    last_snapshot: TraySnapshot,
}

impl Tray {
    /// Create the Windows tray icon on the UI thread and start an event pump
    /// that wakes the window whenever a menu item or left click arrives.
    pub fn spawn(
        initial: TraySnapshot,
        repaint: eframe::egui::Context,
        window: Option<DesktopWindow>,
    ) -> Result<Self, String> {
        let (action_tx, actions) = mpsc::channel();
        let menu = make_menu(&initial);
        let initial_icon = icon_for_snapshot(&initial)?;
        let mut builder = TrayIconBuilder::new()
            .with_tooltip(tooltip_for(&initial))
            .with_icon(initial_icon)
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false);
        let _ = &mut builder;
        let icon = builder
            .build()
            .map_err(|e| format!("Creating the HushMic notification icon failed: {e}"))?;

        let (stop_events, stop_rx) = mpsc::channel();
        let dispatch = move |action: TrayAction| {
            let restore = matches!(
                action,
                TrayAction::Show | TrayAction::Setup | TrayAction::Quit
            );
            if action_tx.send(action).is_err() {
                return false;
            }
            if let Some(window) = window {
                if restore {
                    window.restore();
                }
                window.wake();
            }
            repaint.request_repaint_of(eframe::egui::ViewportId::ROOT);
            true
        };
        let worker = thread::Builder::new()
            .name("hushmic-tray-events".into())
            .spawn(move || loop {
                if stop_rx.try_recv().is_ok() {
                    break;
                }
                if let Ok(event) = TrayIconEvent::receiver().try_recv() {
                    let left_click = matches!(
                        event,
                        TrayIconEvent::Click {
                            button: MouseButton::Left,
                            button_state: MouseButtonState::Up,
                            ..
                        }
                    );
                    if left_click && !dispatch(TrayAction::Show) {
                        break;
                    }
                }
                if let Ok(event) = MenuEvent::receiver().recv_timeout(Duration::from_millis(50)) {
                    let id = event.id.0.as_str();
                    if let Some(action) = action_for_id(id) {
                        if !dispatch(action) {
                            break;
                        }
                    }
                }
            })
            .map_err(|e| format!("Starting the tray event worker failed: {e}"))?;

        Ok(Self {
            icon,
            actions,
            stop_events,
            worker: Some(worker),
            last_snapshot: initial,
        })
    }

    /// Update the menu, icon, and tooltip whenever `snapshot` changes.
    pub fn publish(&mut self, snapshot: &TraySnapshot) {
        if &self.last_snapshot == snapshot {
            return;
        }
        self.last_snapshot = snapshot.clone();
        let menu = make_menu(snapshot);
        let _ = self.icon.set_menu(Some(Box::new(menu)));
        if let Ok(icon) = icon_for_snapshot(snapshot) {
            let _ = self.icon.set_icon(Some(icon));
        }
        let _ = self.icon.set_tooltip(Some(tooltip_for(snapshot)));
    }

    /// Non-blocking poll of pending tray actions.
    pub fn try_recv(&self) -> Option<TrayAction> {
        self.actions.try_recv().ok()
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        let _ = self.stop_events.send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn tooltip_for(snapshot: &TraySnapshot) -> String {
    if let Some(detail) = snapshot.attention.as_deref() {
        format!("HushMic needs attention: {detail}")
    } else {
        match snapshot.mode {
            Mode::Suppress => "HushMic is cleaning your microphone".to_owned(),
            Mode::Bypass => "HushMic is passing your microphone through".to_owned(),
            Mode::Mute => "Your HushMic microphone is muted".to_owned(),
            Mode::Off => "HushMic is off".to_owned(),
        }
    }
}

const ENDPOINT_MENU_PREFIX: &str = "hushmic.endpoint.";

fn action_for_id(id: &str) -> Option<TrayAction> {
    Some(match id {
        "hushmic.show" => TrayAction::Show,
        "hushmic.hide" => TrayAction::Hide,
        "hushmic.setup" => TrayAction::Setup,
        "hushmic.quit" => TrayAction::Quit,
        "hushmic.mode.suppress" => TrayAction::SetMode(Mode::Suppress),
        "hushmic.mode.bypass" => TrayAction::SetMode(Mode::Bypass),
        "hushmic.mode.mute" => TrayAction::SetMode(Mode::Mute),
        "hushmic.mode.off" => TrayAction::SetMode(Mode::Off),
        "hushmic.model.quality" => TrayAction::SetModel(Model::Quality),
        "hushmic.model.light" => TrayAction::SetModel(Model::Light),
        "hushmic.strength.gentle" => TrayAction::SetStrength(Strength::Gentle),
        "hushmic.strength.medium" => TrayAction::SetStrength(Strength::Medium),
        "hushmic.strength.strong" => TrayAction::SetStrength(Strength::Strong),
        "hushmic.strength.maximum" => TrayAction::SetStrength(Strength::Maximum),
        "hushmic.mic.default" => TrayAction::SelectMicrophone(None),
        other => {
            let endpoint = other.strip_prefix(ENDPOINT_MENU_PREFIX)?;
            if endpoint.is_empty() {
                return None;
            }
            TrayAction::SelectMicrophone(Some(endpoint.to_owned()))
        }
    })
}

fn make_menu(snapshot: &TraySnapshot) -> Menu {
    let menu = Menu::new();
    let show = MenuItem::with_id("hushmic.show", "Show HushMic", true, None);
    let _ = menu.append(&show);
    let hide = MenuItem::with_id(
        "hushmic.hide",
        "Minimize HushMic",
        snapshot.window_visible,
        None,
    );
    let _ = menu.append(&hide);
    let setup = MenuItem::with_id("hushmic.setup", "Setup guide", true, None);
    let _ = menu.append(&setup);
    let _ = menu.append(&PredefinedMenuItem::separator());

    let modes = Submenu::new("Microphone mode", true);
    for (id, label, mode) in [
        ("hushmic.mode.suppress", "Suppress noise", Mode::Suppress),
        ("hushmic.mode.bypass", "Pass through", Mode::Bypass),
        ("hushmic.mode.mute", "Mute", Mode::Mute),
        ("hushmic.mode.off", "Off", Mode::Off),
    ] {
        let item = choice_item(id, label, snapshot.mode == mode);
        let _ = modes.append(&item);
    }
    let _ = menu.append(&modes);

    let microphones = Submenu::new("Microphone", true);
    let default = choice_item(
        "hushmic.mic.default",
        "System default",
        snapshot.selected_microphone.is_none(),
    );
    let _ = microphones.append(&default);
    for microphone in &snapshot.microphones {
        let item = choice_item(
            format!("{ENDPOINT_MENU_PREFIX}{}", microphone.id),
            &microphone.label,
            snapshot.selected_microphone.as_deref() == Some(microphone.id.as_str()),
        );
        let _ = microphones.append(&item);
    }
    let _ = menu.append(&microphones);

    let models = Submenu::new("Denoising model", true);
    for (id, label, model) in [
        ("hushmic.model.quality", "Quality", Model::Quality),
        ("hushmic.model.light", "Light", Model::Light),
    ] {
        let item = choice_item(id, label, snapshot.model == model);
        let _ = models.append(&item);
    }
    let _ = menu.append(&models);

    let strengths = Submenu::new("Strength", true);
    for (id, label, strength) in [
        ("hushmic.strength.gentle", "Gentle", Strength::Gentle),
        ("hushmic.strength.medium", "Medium", Strength::Medium),
        ("hushmic.strength.strong", "Strong", Strength::Strong),
        ("hushmic.strength.maximum", "Maximum", Strength::Maximum),
    ] {
        let item = choice_item(id, label, snapshot.strength == strength);
        let _ = strengths.append(&item);
    }
    let _ = menu.append(&strengths);

    let _ = menu.append(&PredefinedMenuItem::separator());
    let quit = MenuItem::with_id("hushmic.quit", "Quit HushMic", true, None);
    let _ = menu.append(&quit);

    menu
}

fn choice_item(id: impl Into<tray_icon::menu::MenuId>, label: &str, selected: bool) -> MenuItem {
    let label = if selected {
        format!("✓ {label}")
    } else {
        label.to_owned()
    };
    MenuItem::with_id(id, label, true, None)
}

fn icon_for_snapshot(snapshot: &TraySnapshot) -> Result<Icon, String> {
    let name = if snapshot.attention.is_some() {
        "hushmic-tray-error"
    } else {
        match snapshot.mode {
            Mode::Suppress => "hushmic-tray",
            Mode::Bypass => "hushmic-tray-bypass",
            Mode::Mute => "hushmic-tray-mute",
            Mode::Off => "hushmic-tray-off",
        }
    };
    let frames = crate::branding::tray_icon_rgba(name);
    let (w, h, rgba) = frames
        .into_iter()
        .max_by_key(|(w, _, _)| *w)
        .ok_or_else(|| format!("missing branding tray icon assets for {name}"))?;
    Icon::from_rgba(rgba, w, h)
        .map_err(|e| format!("Creating the HushMic tray glyph failed: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_menu_checks_and_dispatches_the_current_endpoint_and_settings() {
        let menu = make_menu(&TraySnapshot {
            mode: Mode::Mute,
            model: Model::Light,
            strength: Strength::Strong,
            microphones: vec![
                TrayMic {
                    id: "other".into(),
                    label: "Another input".into(),
                },
                TrayMic {
                    id: "wasapi:chat".into(),
                    label: "Chat Mic".into(),
                },
            ],
            selected_microphone: Some("wasapi:chat".into()),
            window_visible: false,
            attention: None,
        });
        let items = menu.items();
        let submenu_actions: Vec<_> = items
            .iter()
            .filter_map(|item| item.as_submenu())
            .map(|submenu| {
                let checked: Vec<_> = submenu
                    .items()
                    .iter()
                    .filter_map(|item| item.as_menuitem())
                    .filter_map(|item| {
                        let text = item.text();
                        Some((
                            text.strip_prefix("✓ ")?.to_owned(),
                            action_for_id(&item.id().0).unwrap(),
                        ))
                    })
                    .collect();
                assert_eq!(checked.len(), 1);
                checked.into_iter().next().unwrap()
            })
            .collect();
        assert_eq!(
            submenu_actions,
            [
                ("Mute".into(), TrayAction::SetMode(Mode::Mute)),
                (
                    "Chat Mic".into(),
                    TrayAction::SelectMicrophone(Some("wasapi:chat".into()))
                ),
                ("Light".into(), TrayAction::SetModel(Model::Light)),
                ("Strong".into(), TrayAction::SetStrength(Strength::Strong)),
            ]
        );
        assert!(items
            .iter()
            .filter_map(|item| item.as_menuitem())
            .any(|item| item.text() == "Quit HushMic"
                && action_for_id(&item.id().0) == Some(TrayAction::Quit)));
    }
}
