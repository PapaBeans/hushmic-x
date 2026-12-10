//! Platform-neutral domain enums and telemetry structures shared by core, UI, and backends.

use serde::{Deserialize, Serialize};

/// The light model's identifier: the fallback tier under CPU pressure.
pub const LIGHT_MODEL: &str = "dpdfnet2_48khz_hr";

/// The level scale floor in dBFS (`LEVEL_FLOOR_DB` -> 0.0, 0 dBFS -> 1.0).
pub const LEVEL_FLOOR_DB: f32 = -60.0;

/// Clamp an attenuation limit in dB to `[0.0, 100.0]`, defaulting non-finite values to `100.0`.
pub fn attn_sanitized(db: f32) -> f32 {
    if db.is_finite() {
        db.clamp(0.0, 100.0)
    } else {
        100.0
    }
}

/// Runtime processing mode of the active denoiser chain.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum RunMode {
    #[default]
    Suppress,
    Bypass,
    Mute,
}

impl RunMode {
    /// Control-port numeric representation (`0 = Process`, `1 = Bypass`, `2 = Mute`).
    pub fn control_value(&self) -> u8 {
        match self {
            RunMode::Suppress => 0,
            RunMode::Bypass => 1,
            RunMode::Mute => 2,
        }
    }
}

/// Active engine tier reported by the denoiser worker.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EngineTier {
    Quality,
    Light,
    Passthrough,
}

impl EngineTier {
    /// Stable wire/log identifier for this tier.
    pub fn word(self) -> &'static str {
        match self {
            EngineTier::Quality => "quality",
            EngineTier::Light => "light",
            EngineTier::Passthrough => "passthrough",
        }
    }
}

/// Bindable global shortcut actions.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ShortcutAction {
    ToggleMute,
    ToggleBypass,
    PushToTalk,
    PushToMute,
}

impl ShortcutAction {
    pub const ALL: [ShortcutAction; 4] = [
        ShortcutAction::ToggleMute,
        ShortcutAction::ToggleBypass,
        ShortcutAction::PushToTalk,
        ShortcutAction::PushToMute,
    ];

    /// Stable action identifier.
    pub fn id(&self) -> &'static str {
        match self {
            ShortcutAction::ToggleMute => "toggle-mute",
            ShortcutAction::ToggleBypass => "toggle-bypass",
            ShortcutAction::PushToTalk => "push-to-talk",
            ShortcutAction::PushToMute => "push-to-mute",
        }
    }

    /// User-facing description for OS hotkey configuration dialogs.
    pub fn description(&self) -> &'static str {
        match self {
            ShortcutAction::ToggleMute => "Toggle mute",
            ShortcutAction::ToggleBypass => "Toggle bypass",
            ShortcutAction::PushToTalk => "Push to talk",
            ShortcutAction::PushToMute => "Push to mute",
        }
    }

    /// Parse a shortcut action from its stable identifier.
    pub fn from_id(id: &str) -> Option<ShortcutAction> {
        ShortcutAction::ALL.into_iter().find(|a| a.id() == id)
    }
}

/// Color scheme preference reported by the desktop environment.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Scheme {
    NoPreference,
    Dark,
    Light,
}

/// Desktop appearance preferences (theme + reduced motion).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Look {
    pub scheme: Option<Scheme>,
    pub reduced_motion: Option<bool>,
}

/// Platform-neutral microphone/capture device descriptor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioSource {
    pub name: String,
    pub description: String,
}

/// User-visible problem states tracked for Status cards and desktop notifications.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NotifyProblem {
    Failure,
    Flapping,
    Recovered,
    Rerouted,
    MicFallback,
    MicBack,
    DefaultReleased,
    MicStuck,
    MicSilent,
}

impl NotifyProblem {
    pub const ALL: [NotifyProblem; 9] = [
        NotifyProblem::Failure,
        NotifyProblem::Flapping,
        NotifyProblem::Recovered,
        NotifyProblem::Rerouted,
        NotifyProblem::MicFallback,
        NotifyProblem::MicBack,
        NotifyProblem::DefaultReleased,
        NotifyProblem::MicStuck,
        NotifyProblem::MicSilent,
    ];

    /// Protocol token for `ui shows ...` updates.
    pub fn word(self) -> Option<&'static str> {
        match self {
            NotifyProblem::Failure => Some("failure"),
            NotifyProblem::Flapping => Some("flapping"),
            NotifyProblem::Rerouted => Some("rerouted"),
            NotifyProblem::MicFallback => Some("mic-fallback"),
            NotifyProblem::MicStuck => Some("mic-stuck"),
            NotifyProblem::MicSilent => Some("mic-silent"),
            NotifyProblem::Recovered | NotifyProblem::MicBack | NotifyProblem::DefaultReleased => {
                None
            }
        }
    }

    /// Parse a problem token emitted by the UI or IPC protocol.
    pub fn parse(word: &str) -> Option<NotifyProblem> {
        NotifyProblem::ALL
            .into_iter()
            .find(|p| p.word() == Some(word))
    }
}

/// File-cleaning failure categories shared across workers, app state, and UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileProblem {
    NoSound,
    Unsupported,
    Unreadable,
    Engine,
    Cache,
    Failed,
    NoSpace,
    Crashed,
    Moved,
    FolderGone,
    NoWrite,
    Encode,
    Incomplete,
    NotMedia,
    Empty,
}

/// Processing mode observed in a 50 ms meter column.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EngineMode {
    Filtering,
    Bypass,
    Muted,
}

/// 50 ms summary column of pre- and post-denoiser audio levels.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct MeterColumn {
    pub index: u64,
    pub input_peak: f32,
    pub output_peak: f32,
    pub input_rms: f32,
    pub output_rms: f32,
    pub mode: EngineMode,
    pub complete: bool,
}

impl MeterColumn {
    pub fn input_level(&self) -> f32 {
        level(self.input_rms)
    }

    pub fn output_level(&self) -> f32 {
        level(self.output_rms)
    }

    pub fn input_peak_level(&self) -> f32 {
        level(self.input_peak)
    }

    pub fn output_peak_level(&self) -> f32 {
        level(self.output_peak)
    }
}

/// Map linear amplitude to the UI's normalized 0..=1 level scale (`-60 dBFS..0 dBFS`).
pub fn level(linear: f32) -> f32 {
    if !(linear.is_finite() && linear > 0.0) {
        return 0.0;
    }
    ((20.0 * linear.log10() - LEVEL_FLOOR_DB) / -LEVEL_FLOOR_DB).clamp(0.0, 1.0)
}

/// Streaming state of the live engine meter.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MeterState {
    Flowing,
    Idle,
    Unavailable,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcut_action_round_trip() {
        for action in ShortcutAction::ALL {
            assert_eq!(ShortcutAction::from_id(action.id()), Some(action));
            assert!(!action.description().is_empty());
        }
        assert_eq!(ShortcutAction::from_id("unknown"), None);
    }

    #[test]
    fn notify_problem_round_trip() {
        for problem in NotifyProblem::ALL {
            if let Some(word) = problem.word() {
                assert_eq!(NotifyProblem::parse(word), Some(problem));
            }
        }
        assert_eq!(NotifyProblem::parse("bogus"), None);
    }

    #[test]
    fn level_scale_clamps_expected_range() {
        assert_eq!(level(0.0), 0.0);
        assert_eq!(level(f32::NAN), 0.0);
        assert!((level(1.0) - 1.0).abs() < 1e-6);
        assert_eq!(level(2.0), 1.0);
        assert!((level(0.001) - 0.0).abs() < 1e-5);
    }
}
