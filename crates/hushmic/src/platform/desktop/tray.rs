//! Windows system tray integration backed by `tray-icon` and shared PNG assets
//! from `crate::branding`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};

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

enum RawTrayEvent {
    Show,
    Menu(String),
}

struct TrayDispatch {
    id: u64,
    tx: mpsc::Sender<RawTrayEvent>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

static NEXT_DISPATCH_ID: AtomicU64 = AtomicU64::new(1);

fn dispatch_slot() -> &'static Mutex<Option<TrayDispatch>> {
    static SLOT: OnceLock<Mutex<Option<TrayDispatch>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

fn dispatch_raw(event: RawTrayEvent) {
    let wake = {
        let slot = dispatch_slot().lock().unwrap_or_else(|e| e.into_inner());
        match slot.as_ref() {
            Some(dispatch) if dispatch.tx.send(event).is_ok() => Some(Arc::clone(&dispatch.wake)),
            _ => None,
        }
    };
    if let Some(wake) = wake {
        wake();
    }
}

fn ensure_event_handlers_registered() {
    static REGISTERED: OnceLock<()> = OnceLock::new();
    REGISTERED.get_or_init(|| {
        TrayIconEvent::set_event_handler(Some(|event| {
            if matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                }
            ) {
                dispatch_raw(RawTrayEvent::Show);
            }
        }));
        MenuEvent::set_event_handler(Some(|event: MenuEvent| {
            dispatch_raw(RawTrayEvent::Menu(event.id.0));
        }));
    });
}

/// Owns the Windows taskbar notification icon and dispatches menu/click events
/// back to the UI thread.
pub struct Tray {
    dispatch_id: u64,
    icon: TrayIcon,
    actions: mpsc::Receiver<RawTrayEvent>,
    last_snapshot: TraySnapshot,
    menu: TrayMenu,
}

#[derive(Clone, Copy)]
enum ChoiceKind {
    Mode(Mode),
    Model(Model),
    Strength(Strength),
}

impl ChoiceKind {
    fn matches(self, snapshot: &TraySnapshot) -> bool {
        match self {
            Self::Mode(mode) => snapshot.mode == mode,
            Self::Model(model) => snapshot.model == model,
            Self::Strength(strength) => snapshot.strength == strength,
        }
    }
}

struct Choice {
    item: MenuItem,
    label: &'static str,
    kind: ChoiceKind,
}

/// Windows delivers only 16 bits of a menu command ID. Reuse handles so
/// routine updates never exhaust those IDs. Each mic keeps its own slot
/// across disconnects so a queued click cannot select a different device.
struct TrayMenu {
    menu: Menu,
    visible_item: MenuItem,
    choices: Vec<Choice>,
    microphone_menu: Submenu,
    default_microphone: MenuItem,
    microphone_slots: Vec<MicrophoneMenuSlot>,
    slot_index: HashMap<String, usize>,
    active_slots: Vec<Option<String>>,
}

struct MicrophoneMenuSlot {
    item: MenuItem,
    microphone_id: String,
    last_label: String,
    displayed_text: String,
    enabled: bool,
}

impl Tray {
    /// Create the Windows tray icon on the UI thread and register push-based
    /// handlers that wake the active UI/message loop when events arrive.
    pub fn spawn(
        initial: TraySnapshot,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self, String> {
        ensure_event_handlers_registered();
        let (action_tx, actions) = mpsc::channel();
        let dispatch_id = NEXT_DISPATCH_ID.fetch_add(1, Ordering::Relaxed);
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(wake);
        *dispatch_slot().lock().unwrap_or_else(|e| e.into_inner()) = Some(TrayDispatch {
            id: dispatch_id,
            tx: action_tx,
            wake,
        });

        let menu = TrayMenu::new(&initial);
        let initial_icon = match icon_for_snapshot(&initial) {
            Ok(icon) => icon,
            Err(err) => {
                Self::clear_dispatch(dispatch_id);
                return Err(err);
            }
        };
        let builder = TrayIconBuilder::new()
            .with_tooltip(tooltip_for(&initial))
            .with_icon(initial_icon)
            .with_menu(Box::new(menu.menu.clone()))
            .with_menu_on_left_click(false);
        let icon = match builder.build() {
            Ok(icon) => icon,
            Err(e) => {
                Self::clear_dispatch(dispatch_id);
                return Err(format!("Creating the HushMic notification icon failed: {e}"));
            }
        };

        Ok(Self {
            dispatch_id,
            icon,
            actions,
            last_snapshot: initial,
            menu,
        })
    }

    fn clear_dispatch(dispatch_id: u64) {
        let mut slot = dispatch_slot().lock().unwrap_or_else(|e| e.into_inner());
        if slot.as_ref().is_some_and(|d| d.id == dispatch_id) {
            *slot = None;
        }
    }

    /// Underlying Win32 HWND owned by the notification icon.
    pub fn hwnd(&self) -> isize {
        self.icon.window_handle() as isize
    }

    /// Update changed menu entries, icon, and tooltip when `snapshot` differs.
    pub fn publish(&mut self, snapshot: &TraySnapshot) {
        if &self.last_snapshot == snapshot {
            return;
        }
        let prev = std::mem::replace(&mut self.last_snapshot, snapshot.clone());
        self.menu.publish(&prev, snapshot);
        if prev.mode != snapshot.mode || prev.attention.is_some() != snapshot.attention.is_some() {
            if let Ok(icon) = icon_for_snapshot(snapshot) {
                let _ = self.icon.set_icon(Some(icon));
            }
        }
        if prev.mode != snapshot.mode || prev.attention != snapshot.attention {
            let _ = self.icon.set_tooltip(Some(tooltip_for(snapshot)));
        }
    }

    /// Non-blocking poll of pending tray actions.
    pub fn try_recv(&self) -> Option<TrayAction> {
        while let Ok(raw) = self.actions.try_recv() {
            match raw {
                RawTrayEvent::Show => return Some(TrayAction::Show),
                RawTrayEvent::Menu(id) => {
                    if let Some(action) = self.menu.action_for_id(&id) {
                        return Some(action);
                    }
                }
            }
        }
        None
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        Self::clear_dispatch(self.dispatch_id);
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

fn action_for_id_with_slots(id: &str, slots: &[Option<String>]) -> Option<TrayAction> {
    if let Some(index) = id
        .strip_prefix(ENDPOINT_MENU_PREFIX)
        .and_then(|s| s.parse::<usize>().ok())
    {
        return slots
            .get(index)?
            .as_ref()
            .map(|id| TrayAction::SelectMicrophone(Some(id.clone())));
    }
    action_for_id(id)
}

fn choice_text(label: &str, selected: bool) -> String {
    if selected {
        format!("✓ {label}")
    } else {
        label.to_owned()
    }
}

impl TrayMenu {
    fn new(snapshot: &TraySnapshot) -> Self {
        let menu = Menu::new();
        let show = MenuItem::with_id("hushmic.show", "Show HushMic", true, None);
        let _ = menu.append(&show);
        let hide = MenuItem::with_id(
            "hushmic.hide",
            "Hide to tray",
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
            let kind = ChoiceKind::Mode(mode);
            let item = choice_item(id, label, kind.matches(snapshot));
            let _ = modes.append(&item);
            choices.push(Choice { item, label, kind });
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
            let kind = ChoiceKind::Model(model);
            let item = choice_item(id, label, kind.matches(snapshot));
            let _ = models.append(&item);
            choices.push(Choice { item, label, kind });
        }
        let _ = menu.append(&models);

        let strengths = Submenu::new("Strength", true);
        for (id, label, strength) in [
            ("hushmic.strength.gentle", "Gentle", Strength::Gentle),
            ("hushmic.strength.medium", "Medium", Strength::Medium),
            ("hushmic.strength.strong", "Strong", Strength::Strong),
            ("hushmic.strength.maximum", "Maximum", Strength::Maximum),
        ] {
            let kind = ChoiceKind::Strength(strength);
            let item = choice_item(id, label, kind.matches(snapshot));
            let _ = strengths.append(&item);
            choices.push(Choice { item, label, kind });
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
            slot_index: HashMap::new(),
            active_slots: Vec::new(),
        };
        state.sync_microphones(snapshot);
        state
    }

    fn action_for_id(&self, id: &str) -> Option<TrayAction> {
        action_for_id_with_slots(id, &self.active_slots)
    }

    fn publish(&mut self, prev: &TraySnapshot, snapshot: &TraySnapshot) {
        if prev.window_visible != snapshot.window_visible {
            self.visible_item.set_enabled(snapshot.window_visible);
        }
        for choice in &self.choices {
            let was_selected = choice.kind.matches(prev);
            let is_selected = choice.kind.matches(snapshot);
            if was_selected != is_selected {
                choice.item.set_text(choice_text(choice.label, is_selected));
            }
        }
        if prev.selected_microphone.is_none() != snapshot.selected_microphone.is_none() {
            self.default_microphone
                .set_text(choice_text(
                    "System default",
                    snapshot.selected_microphone.is_none(),
                ));
        }
        if prev.microphones != snapshot.microphones
            || prev.selected_microphone != snapshot.selected_microphone
        {
            self.sync_microphones(snapshot);
        }
    }

    fn sync_microphones(&mut self, snapshot: &TraySnapshot) {
        let mut active_slots = vec![None; self.microphone_slots.len()];
        for microphone in &snapshot.microphones {
            let index = if let Some(&existing) = self.slot_index.get(&microphone.id) {
                existing
            } else {
                let index = self.microphone_slots.len();
                let item =
                    MenuItem::with_id(format!("{ENDPOINT_MENU_PREFIX}{index}"), "", false, None);
                let _ = self.microphone_menu.append(&item);
                self.slot_index.insert(microphone.id.clone(), index);
                self.microphone_slots.push(MicrophoneMenuSlot {
                    item,
                    microphone_id: microphone.id.clone(),
                    last_label: microphone.label.clone(),
                    displayed_text: String::new(),
                    enabled: false,
                });
                active_slots.push(None);
                index
            };
            let slot = &mut self.microphone_slots[index];
            slot.last_label.clone_from(&microphone.label);
            let selected =
                snapshot.selected_microphone.as_deref() == Some(microphone.id.as_str());
            let next_text = choice_text(&microphone.label, selected);
            if slot.displayed_text != next_text {
                slot.item.set_text(&next_text);
                slot.displayed_text = next_text;
            }
            if !slot.enabled {
                slot.item.set_enabled(true);
                slot.enabled = true;
            }
            active_slots[index] = Some(slot.microphone_id.clone());
        }
        for (index, slot) in self.microphone_slots.iter_mut().enumerate() {
            if active_slots[index].is_none() {
                let next_text = if slot.last_label.is_empty() {
                    "Unavailable microphone".to_owned()
                } else {
                    format!("{} (unavailable)", slot.last_label)
                };
                if slot.displayed_text != next_text {
                    slot.item.set_text(&next_text);
                    slot.displayed_text = next_text;
                }
                if slot.enabled {
                    slot.item.set_enabled(false);
                    slot.enabled = false;
                }
            }
        }
        self.active_slots = active_slots;
    }
}

fn choice_item(id: impl Into<tray_icon::menu::MenuId>, label: &str, selected: bool) -> MenuItem {
    MenuItem::with_id(id, choice_text(label, selected), true, None)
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
    let (w, h, rgba) = crate::branding::tray_icon_rgba_largest(name)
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
        assert!(items
            .iter()
            .filter_map(|item| item.as_menuitem())
            .any(|item| item.id().0 == "hushmic.hide" && item.text() == "Hide to tray"));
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
                            state.action_for_id(&item.id().0)?,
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
        let mut prev = first.clone();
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
            let next = snapshot(devices.clone(), Some(&selected));
            state.publish(&prev, &next);
            prev = next;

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
                state.action_for_id(&clicked_slot),
                Some(TrayAction::SelectMicrophone(Some(selected))),
            );
            if devices.len() == 1 {
                assert_eq!(
                    state.action_for_id("hushmic.endpoint.1"),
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
        state.publish(&prev, &changed);
        assert_eq!(
            state.microphone_slots[0].item.text(),
            "Input A 2581 (unavailable)"
        );
        assert!(!state.microphone_slots[0].item.is_enabled());
        assert_eq!(state.microphone_slots[1].item.text(), "✓ Renamed B");
        assert!(state.microphone_slots[1].item.is_enabled());
        assert!(state.visible_item.is_enabled());
        assert!(state
            .choices
            .iter()
            .any(|choice| choice.item.text() == "✓ Pass through"));
        assert!(state
            .choices
            .iter()
            .any(|choice| choice.item.text() == "✓ Quality"));
        assert!(state
            .choices
            .iter()
            .any(|choice| choice.item.text() == "✓ Gentle"));
        assert_eq!(
            state.action_for_id("hushmic.endpoint.1"),
            Some(TrayAction::SelectMicrophone(Some("mic-b".into()))),
        );
        assert_eq!(
            state.action_for_id("hushmic.endpoint.0"),
            None,
            "a removed device remains inactive even when another device is selected",
        );
        assert_eq!(state.action_for_id("hushmic.show"), Some(TrayAction::Show));
        assert_eq!(state.action_for_id("hushmic.quit"), Some(TrayAction::Quit));
    }
}
