//! Windows system tray integration backed by `tray-icon` and shared PNG assets
//! from `crate::branding`.

use std::sync::{mpsc, Arc, RwLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::appstate::{Mode, Model, Strength};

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
    menu: TrayMenu,
}

/// Windows delivers only 16 bits of a menu command ID. Reuse handles so
/// routine updates never exhaust those IDs. Each mic keeps its own slot
/// across disconnects so a queued click cannot select a different device.
struct TrayMenu {
    menu: Menu,
    visible_item: MenuItem,
    choices: Vec<(MenuItem, String)>,
    microphone_menu: Submenu,
    default_microphone: MenuItem,
    microphone_slots: Vec<MicrophoneMenuSlot>,
    slot_actions: Arc<RwLock<Vec<Option<String>>>>,
}

struct MicrophoneMenuSlot {
    item: MenuItem,
    microphone_id: String,
}

impl Tray {
    /// Create the Windows tray icon on the UI thread and start an event pump
    /// that wakes the window whenever a menu item or left click arrives.
    pub fn spawn(initial: TraySnapshot, wake: impl Fn() + Send + 'static) -> Result<Self, String> {
        let (action_tx, actions) = mpsc::channel();
        let menu = TrayMenu::new(&initial);
        let initial_icon = icon_for_snapshot(&initial)?;
        let builder = TrayIconBuilder::new()
            .with_tooltip(tooltip_for(&initial))
            .with_icon(initial_icon)
            .with_menu(Box::new(menu.menu.clone()))
            .with_menu_on_left_click(false);
        let icon = builder
            .build()
            .map_err(|e| format!("Creating the HushMic notification icon failed: {e}"))?;

        let (stop_events, stop_rx) = mpsc::channel();
        let slot_actions = Arc::clone(&menu.slot_actions);
        let dispatch = move |action: TrayAction| {
            if action_tx.send(action).is_err() {
                return false;
            }
            wake();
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
                    if let Some(action) = action_for_id_with_slots(id, &slot_actions) {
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
            menu,
        })
    }

    /// Update the menu, icon, and tooltip whenever `snapshot` changes.
    pub fn publish(&mut self, snapshot: &TraySnapshot) {
        if &self.last_snapshot == snapshot {
            return;
        }
        self.last_snapshot = snapshot.clone();
        self.menu.publish(snapshot);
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
        _ => return None,
    })
}

fn action_for_id_with_slots(id: &str, slots: &RwLock<Vec<Option<String>>>) -> Option<TrayAction> {
    if let Some(index) = id
        .strip_prefix(ENDPOINT_MENU_PREFIX)
        .and_then(|s| s.parse::<usize>().ok())
    {
        return slots
            .read()
            .ok()?
            .get(index)?
            .as_ref()
            .map(|id| TrayAction::SelectMicrophone(Some(id.clone())));
    }
    action_for_id(id)
}

impl TrayMenu {
    fn new(snapshot: &TraySnapshot) -> Self {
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
        let mut choices = Vec::new();
        for (id, label, mode) in [
            ("hushmic.mode.suppress", "Suppress noise", Mode::Suppress),
            ("hushmic.mode.bypass", "Pass through", Mode::Bypass),
            ("hushmic.mode.mute", "Mute", Mode::Mute),
            ("hushmic.mode.off", "Off", Mode::Off),
        ] {
            let item = choice_item(id, label, snapshot.mode == mode);
            let _ = modes.append(&item);
            choices.push((item, label.to_owned()));
        }
        let _ = menu.append(&modes);

        let microphones = Submenu::new("Microphone", true);
        let default = choice_item(
            "hushmic.mic.default",
            "System default",
            snapshot.selected_microphone.is_none(),
        );
        let _ = microphones.append(&default);
        let _ = menu.append(&microphones);

        let models = Submenu::new("Denoising model", true);
        for (id, label, model) in [
            ("hushmic.model.quality", "Quality", Model::Quality),
            ("hushmic.model.light", "Light", Model::Light),
        ] {
            let item = choice_item(id, label, snapshot.model == model);
            let _ = models.append(&item);
            choices.push((item, label.to_owned()));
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
            choices.push((item, label.to_owned()));
        }
        let _ = menu.append(&strengths);

        let _ = menu.append(&PredefinedMenuItem::separator());
        let quit = MenuItem::with_id("hushmic.quit", "Quit HushMic", true, None);
        let _ = menu.append(&quit);

        let mut state = Self {
            menu,
            visible_item: hide,
            choices,
            microphone_menu: microphones,
            default_microphone: default,
            microphone_slots: Vec::new(),
            slot_actions: Arc::new(RwLock::new(Vec::new())),
        };
        state.publish(snapshot);
        state
    }

    fn publish(&mut self, snapshot: &TraySnapshot) {
        self.visible_item.set_enabled(snapshot.window_visible);
        for (item, label) in &self.choices {
            let selected = match item.id().0.as_str() {
                "hushmic.mode.suppress" => snapshot.mode == Mode::Suppress,
                "hushmic.mode.bypass" => snapshot.mode == Mode::Bypass,
                "hushmic.mode.mute" => snapshot.mode == Mode::Mute,
                "hushmic.mode.off" => snapshot.mode == Mode::Off,
                "hushmic.model.quality" => snapshot.model == Model::Quality,
                "hushmic.model.light" => snapshot.model == Model::Light,
                "hushmic.strength.gentle" => snapshot.strength == Strength::Gentle,
                "hushmic.strength.medium" => snapshot.strength == Strength::Medium,
                "hushmic.strength.strong" => snapshot.strength == Strength::Strong,
                "hushmic.strength.maximum" => snapshot.strength == Strength::Maximum,
                _ => false,
            };
            item.set_text(if selected {
                format!("✓ {label}")
            } else {
                label.clone()
            });
        }
        self.default_microphone
            .set_text(if snapshot.selected_microphone.is_none() {
                "✓ System default"
            } else {
                "System default"
            });

        for microphone in &snapshot.microphones {
            if !self
                .microphone_slots
                .iter()
                .any(|slot| slot.microphone_id == microphone.id)
            {
                let index = self.microphone_slots.len();
                let item =
                    MenuItem::with_id(format!("{ENDPOINT_MENU_PREFIX}{index}"), "", false, None);
                let _ = self.microphone_menu.append(&item);
                self.microphone_slots.push(MicrophoneMenuSlot {
                    item,
                    microphone_id: microphone.id.clone(),
                });
            }
        }
        let mut current_slots = vec![None; self.microphone_slots.len()];
        for microphone in &snapshot.microphones {
            if let Some((index, slot)) = self
                .microphone_slots
                .iter()
                .enumerate()
                .find(|(_, slot)| slot.microphone_id == microphone.id)
            {
                let selected =
                    snapshot.selected_microphone.as_deref() == Some(microphone.id.as_str());
                slot.item.set_text(if selected {
                    format!("✓ {}", microphone.label)
                } else {
                    microphone.label.clone()
                });
                slot.item.set_enabled(true);
                current_slots[index] = Some(microphone.id.clone());
            }
        }
        for (index, slot) in self.microphone_slots.iter().enumerate() {
            if current_slots[index].is_none() {
                slot.item.set_text("Unavailable microphone");
                slot.item.set_enabled(false);
            }
        }
        if let Ok(mut slots) = self.slot_actions.write() {
            *slots = current_slots;
        }
    }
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
    Icon::from_rgba(rgba, w, h).map_err(|e| format!("Creating the HushMic tray glyph failed: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(microphones: Vec<TrayMic>, selected_microphone: Option<&str>) -> TraySnapshot {
        TraySnapshot {
            mode: Mode::Mute,
            model: Model::Light,
            strength: Strength::Strong,
            microphones,
            selected_microphone: selected_microphone.map(str::to_owned),
            window_visible: false,
            attention: None,
        }
    }

    #[test]
    fn native_menu_checks_and_dispatches_the_current_endpoint_and_settings() {
        let state = TrayMenu::new(&snapshot(
            vec![
                TrayMic {
                    id: "other".into(),
                    label: "Another input".into(),
                },
                TrayMic {
                    id: "wasapi:chat".into(),
                    label: "Chat Mic".into(),
                },
            ],
            Some("wasapi:chat"),
        ));
        let items = state.menu.items();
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
                            action_for_id_with_slots(&item.id().0, &state.slot_actions)?,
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

    #[test]
    fn repeated_updates_reuse_native_menu_and_microphone_slots() {
        let first = snapshot(
            vec![
                TrayMic {
                    id: "mic-a".into(),
                    label: "Mic A".into(),
                },
                TrayMic {
                    id: "mic-b".into(),
                    label: "Mic B".into(),
                },
            ],
            Some("mic-b"),
        );
        let mut state = TrayMenu::new(&first);
        let menu_id = state.menu.id().0.clone();
        let slot_ids: Vec<_> = state
            .microphone_slots
            .iter()
            .map(|slot| slot.item.id().0.clone())
            .collect();
        let item_count = state.menu.items().len();
        let microphone_item_count = state.microphone_menu.items().len();

        for cycle in 0..2_582 {
            let devices = if cycle % 2 == 0 {
                vec![
                    TrayMic {
                        id: "mic-a".into(),
                        label: format!("Input A {cycle}"),
                    },
                    TrayMic {
                        id: "mic-b".into(),
                        label: format!("Input B {cycle}"),
                    },
                ]
            } else {
                vec![TrayMic {
                    id: "mic-a".into(),
                    label: format!("Input A {cycle}"),
                }]
            };
            let selected = devices.last().unwrap().id.clone();
            state.publish(&snapshot(devices.clone(), Some(&selected)));

            assert_eq!(state.menu.id().0, menu_id);
            assert_eq!(state.menu.items().len(), item_count);
            assert_eq!(state.microphone_menu.items().len(), microphone_item_count);
            assert_eq!(
                state
                    .microphone_slots
                    .iter()
                    .map(|slot| slot.item.id().0.clone())
                    .collect::<Vec<_>>(),
                slot_ids,
            );
            let clicked_slot = format!("{ENDPOINT_MENU_PREFIX}{}", devices.len() - 1);
            assert_eq!(
                action_for_id_with_slots(&clicked_slot, &state.slot_actions),
                Some(TrayAction::SelectMicrophone(Some(selected))),
            );
            if devices.len() == 1 {
                assert_eq!(
                    action_for_id_with_slots("hushmic.endpoint.1", &state.slot_actions),
                    None,
                    "a now-unused slot must not dispatch an old microphone",
                );
            }
        }

        assert_eq!(state.microphone_slots.len(), 2);
        let changed = TraySnapshot {
            mode: Mode::Bypass,
            model: Model::Quality,
            strength: Strength::Gentle,
            microphones: vec![TrayMic {
                id: "mic-b".into(),
                label: "Renamed B".into(),
            }],
            selected_microphone: Some("mic-b".into()),
            window_visible: true,
            attention: None,
        };
        state.publish(&changed);
        assert_eq!(
            state.microphone_slots[0].item.text(),
            "Unavailable microphone"
        );
        assert_eq!(state.microphone_slots[1].item.text(), "✓ Renamed B");
        assert!(state.microphone_slots[1].item.is_enabled());
        assert!(state.visible_item.is_enabled());
        assert!(state
            .choices
            .iter()
            .any(|(item, _)| item.text() == "✓ Pass through"));
        assert!(state
            .choices
            .iter()
            .any(|(item, _)| item.text() == "✓ Quality"));
        assert!(state
            .choices
            .iter()
            .any(|(item, _)| item.text() == "✓ Gentle"));
        assert_eq!(
            action_for_id_with_slots("hushmic.endpoint.1", &state.slot_actions),
            Some(TrayAction::SelectMicrophone(Some("mic-b".into()))),
        );
        assert_eq!(
            action_for_id_with_slots("hushmic.endpoint.0", &state.slot_actions),
            None,
            "a removed device remains inactive even when another device is selected",
        );
        assert_eq!(
            action_for_id_with_slots("hushmic.show", &state.slot_actions),
            Some(TrayAction::Show),
        );
        assert_eq!(
            action_for_id_with_slots("hushmic.quit", &state.slot_actions),
            Some(TrayAction::Quit),
        );
    }
}
