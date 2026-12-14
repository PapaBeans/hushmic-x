//! Windows in-process supervisor coordinating [`Config`], [`WindowState`],
//! low-latency WASAPI [`LiveEngine`], optional [`SpeakerPoller`], background
//! file-cleaning [`Jobs`], and system desktop state, publishing snapshots via
//! [`InProcessBackend`].

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

use hushmic_core::output_gain::normalize_output_gain_db;
use hushmic_core::types::{AudioSource, EngineTier, Look, NotifyProblem, RunMode};
use hushmic_denoiser::{Inference as DenoiserInference, Mode as DspMode};

use crate::appstate::{
    Action, AppRef, AppState, Model, Phase, ShortcutsState, TrayHost, UiState,
};
use crate::config::{Config, Inference};
use crate::files::ffmpeg::Ffmpeg;
use crate::files::jobs::{sweep_stale, EngineChoice, JobEvent, Jobs, Processes};
use crate::meter;
use crate::snapshot::{self, Lifecycle, Start};
use crate::window::link::InProcessBackend;
use crate::windowstate;

use super::audio::devices::{
    cable_health, default_microphone_id, enumerate_microphones, CableHealth, CablePair,
};
use super::audio::dsp::ModelTier;
use super::audio::listeners::{self, ListenerSnapshot};
use super::audio::live_engine::{LiveConfig, LiveEngine};
use super::audio::DEFAULT_LEAD_SAMPLES;
use super::desktop::{registry, Notifier};

#[cfg(feature = "speakers")]
use crate::appstate::OutputDevice;
#[cfg(feature = "speakers")]
use crate::config::SpeakersConfig;
#[cfg(feature = "speakers")]
use super::audio::speaker_devices::SpeakerDevices;
#[cfg(feature = "speakers")]
use super::audio::speakers::{SpeakerPoller, SpeakerRouteSpec, SpeakerSettings};

const SLOW_POLL_INTERVAL: Duration = Duration::from_millis(1500);
const TICK_INTERVAL: Duration = Duration::from_millis(50);

/// Options controlling [`WindowsRuntime::start`].
#[derive(Clone, Debug)]
pub struct RuntimeOptions {
    pub headless: bool,
    pub tray_host: TrayHost,
    pub probe_audio: bool,
    pub persist: bool,
    pub files_cache_dir: Option<PathBuf>,
}

impl Default for RuntimeOptions {
    fn default() -> Self {
        Self {
            headless: false,
            tray_host: TrayHost::Disabled,
            probe_audio: true,
            persist: true,
            files_cache_dir: None,
        }
    }
}

/// Handle returned to `windows_main` / UI host to coordinate clean shutdown.
pub struct RuntimeHandle {
    stop: Arc<AtomicBool>,
    quit_requested: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl RuntimeHandle {
    /// Clone the atomic shutdown flag signalled by `Action::Quit`.
    pub fn quit_signal(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.quit_requested)
    }

    /// True once the runtime has processed a clean quit (`Action::Quit` or
    /// `FilesQuit(true)` or saved-all-and-quit completion).
    pub fn quit_requested(&self) -> bool {
        self.quit_requested.load(Ordering::Acquire)
    }

    /// Signal the runtime worker to shut down and join it.
    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for RuntimeHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub struct WindowsRuntime;

impl WindowsRuntime {
    /// Build a fast initial [`AppState`] before opening the window so the first
    /// frame renders immediately with persisted settings and desktop theme.
    pub fn initial_state(cfg: &Config, ui: &UiState, opts: &RuntimeOptions) -> AppState {
        let look = registry::system_look();
        let profile = cfg.active_profile(cfg.mic.as_deref(), None);
        let shortcuts = ShortcutsState::default();
        let seen = HashMap::new();
        let slots = HashMap::new();
        let facts = snapshot::Facts {
            cfg,
            headless: opts.headless,
            flatpak: false,
            mode: RunMode::Suppress,
            unmute_to: RunMode::Suppress,
            phase: (
                if cfg.enabled {
                    Phase::Starting
                } else {
                    Phase::Off
                },
                None,
            ),
            generation: 0,
            tier: None,
            configured_light: matches!(Model::from_id(&profile.model), Model::Light),
            error: None,
            flapping: false,
            recovered: 0,
            meter: None,
            use_began_ms: None,
            profile: &profile,
            active_mic: cfg.mic.as_deref(),
            fallback: false,
            mics: &[],
            seen: &seen,
            slots: &slots,
            system_default: None,
            rerouted: false,
            mic_stuck: false,
            mic_silent: false,
            mic_clipping: false,
            using: &[],
            direct: &[],
            can_set_default: false,
            default_released: None,
            shortcuts: &shortcuts,
            tray: opts.tray_host,
            pipewire_reachable: true,
            live_capture: None,
            ui,
            desktop: look,
        };
        snapshot::build(&facts)
    }

    /// Start the Windows supervisor background thread and return its shutdown handle.
    pub fn start(
        cfg: Config,
        ui: UiState,
        backend: InProcessBackend,
        opts: RuntimeOptions,
    ) -> Result<RuntimeHandle, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let quit_requested = Arc::new(AtomicBool::new(false));
        let stop_w = Arc::clone(&stop);
        let quit_w = Arc::clone(&quit_requested);

        let worker = thread::Builder::new()
            .name("hushmic-win-runtime".into())
            .spawn(move || {
                run_loop(cfg, ui, backend, opts, stop_w, quit_w);
            })
            .map_err(|e| format!("starting Windows runtime thread failed: {e}"))?;

        Ok(RuntimeHandle {
            stop,
            quit_requested,
            worker: Some(worker),
        })
    }
}

struct State {
    cfg: Config,
    ui: UiState,
    opts: RuntimeOptions,
    mode: RunMode,
    unmute_to: RunMode,
    lifecycle: Lifecycle,
    generation: u64,
    why: Start,
    engine: Option<LiveEngine>,
    last_error: Option<String>,
    retry_at: Option<Instant>,
    mics: Vec<AudioSource>,
    seen: HashMap<String, String>,
    slots: HashMap<String, usize>,
    default_mic: Option<String>,
    cable: Option<CablePair>,
    cable_error: Option<String>,
    using: Vec<AppRef>,
    mic_clipping: bool,
    ui_focused: bool,
    #[allow(dead_code)]
    ui_shows: Option<NotifyProblem>,
    look: Look,
    jobs: Jobs,
    notifier: Notifier,
    last_slow_poll: Instant,
    audio_dirty: bool,
    #[cfg(feature = "speakers")]
    speakers: SpeakerPoller,
    #[cfg(feature = "speakers")]
    speaker_outputs: Vec<OutputDevice>,
    #[cfg(feature = "speakers")]
    speaker_default: Option<String>,
    #[cfg(feature = "speakers")]
    speakers_hold: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RouteIdentity {
    microphone: Option<String>,
    cable: Option<CablePair>,
}

fn resolve_microphone(
    cfg: &Config,
    mics: &[AudioSource],
    default_mic: Option<&str>,
) -> Option<String> {
    cfg.mic
        .as_deref()
        .filter(|selected| mics.iter().any(|mic| mic.name == *selected))
        .or_else(|| default_mic.filter(|id| mics.iter().any(|mic| mic.name == *id)))
        .map(str::to_owned)
        .or_else(|| mics.first().map(|mic| mic.name.clone()))
}

impl State {
    fn files_engine_choice(cfg: &Config, ffmpeg: &Option<Ffmpeg>) -> EngineChoice {
        EngineChoice {
            model: cfg.model.clone(),
            inference: match cfg.inference {
                Inference::Auto => DenoiserInference::Auto,
                Inference::Onnx => DenoiserInference::Onnx,
            },
            ffmpeg: ffmpeg.as_ref().map(|f| f.ffmpeg.clone()),
            fake: false,
        }
    }

    fn resolved_mic_id(&self) -> Option<String> {
        resolve_microphone(&self.cfg, &self.mics, self.default_mic.as_deref())
    }

    fn route_identity(&self) -> RouteIdentity {
        RouteIdentity {
            microphone: self.resolved_mic_id(),
            cable: self.cable.clone(),
        }
    }

    fn effective_fallback(&self) -> bool {
        self.cfg
            .mic
            .as_deref()
            .is_some_and(|sel| !self.mics.iter().any(|m| m.name == sel))
    }

    fn active_profile(&self) -> crate::config::ActiveProfile {
        let active_mic = self.resolved_mic_id();
        self.cfg
            .active_profile(active_mic.as_deref(), self.default_mic.as_deref())
    }

    fn save_config(&self) {
        if self.opts.persist {
            let _ = self.cfg.save();
        }
    }

    fn save_ui(&self) {
        if self.opts.persist {
            let _ = windowstate::save(&self.ui);
        }
    }

    fn note_route_change(&mut self, previous_route: &RouteIdentity) {
        let current_route = self.route_identity();
        if *previous_route != current_route {
            if self.engine.is_some() {
                self.audio_dirty = true;
            } else if current_route.microphone.is_some() && current_route.cable.is_some() {
                self.retry_at = None;
            }
        }
    }

    fn poll_slow(&mut self) {
        self.look = registry::system_look();
        if !self.opts.probe_audio {
            return;
        }
        let previous_route = self.route_identity();
        if let Ok(mics) = enumerate_microphones() {
            for (idx, m) in mics.iter().enumerate() {
                self.seen.insert(m.name.clone(), m.description.clone());
                self.slots.insert(m.name.clone(), idx);
            }
            self.mics = mics;
        }
        if let Ok(def) = default_microphone_id() {
            self.default_mic = def;
        }
        match cable_health() {
            CableHealth::Ready(pair) => {
                self.cable = Some(pair);
                self.cable_error = None;
            }
            CableHealth::RegisteredNoPair => {
                self.cable = None;
                self.cable_error =
                    Some("VB-CABLE is registered, but its capture/render endpoints are disabled or missing".into());
            }
            CableHealth::NotInstalled => {
                self.cable = None;
                self.cable_error = Some(
                    "VB-CABLE virtual audio cable is not installed; install VB-CABLE Pack 46 to expose the HushMic virtual microphone".into(),
                );
            }
            CableHealth::Error(e) => {
                self.cable = None;
                self.cable_error = Some(e);
            }
        }
        self.note_route_change(&previous_route);
        if self.cfg.enabled && self.engine.is_some() {
            if let Some(pair) = self.cable.as_ref() {
                let ListenerSnapshot { apps, .. } = listeners::enumerate(&pair.capture_id);
                self.using = apps
                    .into_iter()
                    .map(|a| AppRef {
                        id: format!("{}:{}", a.name, a.process_id),
                        name: Some(a.name),
                    })
                    .collect();
            }
        } else {
            self.using.clear();
        }
        #[cfg(feature = "speakers")]
        if let Ok(spk_devs) = SpeakerDevices::enumerate() {
            self.speaker_outputs = spk_devs.output_devices();
            self.speaker_default = spk_devs.default_physical_render_id.map(|id| id.0);
        }
        self.last_slow_poll = Instant::now();
    }

    fn stop_engine(&mut self) {
        if let Some(mut eng) = self.engine.take() {
            eng.stop();
        }
        meter::reset_live_meter();
        self.mic_clipping = false;
        self.using.clear();
        self.lifecycle.observe(self.generation, Some(false));
    }

    fn sync_engine(&mut self) {
        if !self.opts.probe_audio {
            self.stop_engine();
            return;
        }
        if !self.cfg.enabled {
            self.stop_engine();
            self.last_error = None;
            self.retry_at = None;
            return;
        }
        if self.audio_dirty {
            self.stop_engine();
            self.audio_dirty = false;
        }
        if self.engine.is_some() {
            return;
        }
        if let Some(at) = self.retry_at {
            if Instant::now() < at {
                return;
            }
        }
        let Some(input_id) = self.resolved_mic_id() else {
            self.last_error = Some("no physical microphone input found".into());
            self.retry_at = Some(Instant::now() + Duration::from_secs(2));
            return;
        };
        let Some(pair) = self.cable.clone() else {
            self.last_error = self.cable_error.clone();
            self.retry_at = Some(Instant::now() + Duration::from_secs(2));
            return;
        };

        let profile = self.active_profile();
        let tier = match Model::from_id(&profile.model) {
            Model::Light => ModelTier::Light,
            Model::Quality => ModelTier::Quality,
        };
        let dsp_mode = match self.mode {
            RunMode::Suppress => DspMode::Process,
            RunMode::Bypass => DspMode::Bypass,
            RunMode::Mute => DspMode::Mute,
        };
        let mut live_cfg =
            LiveConfig::with_wasapi_pair(input_id, pair.capture_id, pair.render_id, pair.adapter_id);
        live_cfg.tier = tier;
        live_cfg.strength_db = profile.attn_limit;
        live_cfg.output_gain_db = profile.output_gain_db;
        live_cfg.mode = dsp_mode;
        live_cfg.voice_hold = self.cfg.voice_hold;
        live_cfg.lead_samples = DEFAULT_LEAD_SAMPLES;

        self.generation += 1;
        let why = std::mem::replace(&mut self.why, Start::Settings);
        self.lifecycle.begin(why, Instant::now());
        match LiveEngine::start(live_cfg) {
            Ok(engine) => {
                self.lifecycle.started(self.generation, why, Instant::now());
                self.lifecycle.observe(self.generation, Some(true));
                self.engine = Some(engine);
                self.last_error = None;
                self.retry_at = None;
            }
            Err(err) => {
                self.lifecycle.failed(&err.message, self.generation);
                self.last_error = Some(err.message.clone());
                self.retry_at = Some(Instant::now() + Duration::from_secs(2));
                if self.cfg.notifications && !self.ui_focused {
                    self.notifier.show("HushMic", err.message);
                }
            }
        }
    }

    #[cfg(feature = "speakers")]
    fn sync_speakers(&mut self, backend: &InProcessBackend) {
        if !self.opts.probe_audio {
            return;
        }
        let spk_cfg = self.cfg.speakers.clone().unwrap_or_default();
        let wanted = self.cfg.enabled && spk_cfg.enabled;
        let spec = if wanted {
            let physical = spk_cfg
                .output
                .clone()
                .or_else(|| self.speaker_default.clone());
            match (self.cable.as_ref(), physical) {
                (Some(pair), Some(phys_id)) => Some(SpeakerRouteSpec {
                    cable_render_id: pair.render_id.clone(),
                    cable_capture_id: pair.capture_id.clone(),
                    physical_render_id: phys_id,
                    adapter_id: pair.adapter_id.clone(),
                    settings: SpeakerSettings {
                        enabled: true,
                        muted: false,
                        bypass: self.speakers_hold,
                        strength_db: spk_cfg.attn_limit,
                    },
                }),
                _ => None,
            }
        } else {
            None
        };
        let wake_fn = backend.wake_fn();
        self.speakers.sync_spec(spec, &wake_fn);
    }

    fn snapshot(&self) -> AppState {
        let now = Instant::now();
        let profile = self.active_profile();
        let active_mic = self.resolved_mic_id();
        let running = self.engine.is_some();
        let present = running.then_some(true);
        let phase = self
            .lifecycle
            .phase(self.cfg.enabled, running, self.generation, present, now);
        let tier = if running && phase.0 == Phase::Ready {
            Some(match Model::from_id(&profile.model) {
                Model::Light => EngineTier::Light,
                Model::Quality => EngineTier::Quality,
            })
        } else {
            None
        };
        let shortcuts = ShortcutsState::default();
        let facts = snapshot::Facts {
            cfg: &self.cfg,
            headless: self.opts.headless,
            flatpak: false,
            mode: self.mode,
            unmute_to: self.unmute_to,
            phase,
            generation: self.generation,
            tier,
            configured_light: matches!(Model::from_id(&profile.model), Model::Light),
            error: self.last_error.as_deref(),
            flapping: false,
            recovered: 0,
            meter: running.then_some("windows-live"),
            use_began_ms: None,
            profile: &profile,
            active_mic: active_mic.as_deref(),
            fallback: self.effective_fallback(),
            mics: &self.mics,
            seen: &self.seen,
            slots: &self.slots,
            system_default: self.default_mic.as_deref(),
            rerouted: false,
            mic_stuck: false,
            mic_silent: false,
            mic_clipping: self.mic_clipping,
            using: &self.using,
            direct: &[],
            can_set_default: false,
            default_released: None,
            shortcuts: &shortcuts,
            tray: self.opts.tray_host,
            pipewire_reachable: true,
            live_capture: running.then_some(true),
            ui: &self.ui,
            desktop: self.look,
        };
        let mut s = snapshot::build(&facts);
        s.files = self.jobs.state();
        #[cfg(feature = "speakers")]
        {
            s.speakers = self.speakers.to_speakers_state(
                &self.cfg,
                &self.speaker_outputs,
                self.speaker_default.clone(),
                self.speakers_hold,
            );
        }
        s
    }

    fn apply_action(
        &mut self,
        action: Action,
        backend: &InProcessBackend,
        ffmpeg: &Option<Ffmpeg>,
        stop: &Arc<AtomicBool>,
        quit_requested: &Arc<AtomicBool>,
    ) {
        let owner = self.active_profile().device;
        match action {
            Action::SetMode(m) => {
                match m {
                    crate::appstate::Mode::Off => {
                        self.cfg.enabled = false;
                    }
                    other => {
                        if !self.cfg.enabled {
                            self.why = Start::TurnOn;
                        }
                        self.cfg.enabled = true;
                        let run = match other {
                            crate::appstate::Mode::Bypass => RunMode::Bypass,
                            crate::appstate::Mode::Mute => RunMode::Mute,
                            crate::appstate::Mode::Suppress | crate::appstate::Mode::Off => {
                                RunMode::Suppress
                            }
                        };
                        self.mode = run;
                        if run != RunMode::Mute {
                            self.unmute_to = run;
                        }
                        if let Some(eng) = self.engine.as_ref() {
                            let _ = eng.set_mode(match run {
                                RunMode::Suppress => DspMode::Process,
                                RunMode::Bypass => DspMode::Bypass,
                                RunMode::Mute => DspMode::Mute,
                            });
                        }
                    }
                }
                self.save_config();
            }
            Action::ToggleMute => {
                let target = if self.mode == RunMode::Mute {
                    self.unmute_to
                } else {
                    RunMode::Mute
                };
                let app_mode = match target {
                    RunMode::Bypass => crate::appstate::Mode::Bypass,
                    RunMode::Mute => crate::appstate::Mode::Mute,
                    _ => crate::appstate::Mode::Suppress,
                };
                self.apply_action(Action::SetMode(app_mode), backend, ffmpeg, stop, quit_requested);
            }
            Action::SetUnmuteTo(m) => {
                if self.mode != RunMode::Mute {
                    backend.refuse(action, "unmute target only changes while muted");
                    return;
                }
                self.unmute_to = match m {
                    crate::appstate::Mode::Bypass => RunMode::Bypass,
                    _ => RunMode::Suppress,
                };
            }
            Action::ToggleBypass => {
                let next = if self.mode == RunMode::Bypass {
                    crate::appstate::Mode::Suppress
                } else {
                    crate::appstate::Mode::Bypass
                };
                self.apply_action(Action::SetMode(next), backend, ffmpeg, stop, quit_requested);
            }
            Action::SelectMic(pick) => {
                self.cfg.apply_mic_selection(pick);
                self.save_config();
                self.why = Start::Settings;
                self.audio_dirty = true;
            }
            Action::SetStrength(s) => {
                if let Some(db) = s.attn_limit() {
                    self.cfg.set_attn_for(owner.as_deref(), db);
                    self.save_config();
                    if let Some(eng) = self.engine.as_ref() {
                        eng.set_strength_db(db);
                    }
                }
            }
            Action::SetOutputGain(db) => {
                let normalized = normalize_output_gain_db(db);
                self.cfg
                    .set_output_gain_for(owner.as_deref(), normalized);
                self.save_config();
                if let Some(eng) = self.engine.as_ref() {
                    eng.set_output_gain_db(normalized);
                }
            }
            Action::SetModel(m) => {
                self.cfg.set_model_for(owner.as_deref(), m.id().to_string());
                self.save_config();
                self.jobs.set_engine(Self::files_engine_choice(&self.cfg, ffmpeg));
                self.why = Start::Settings;
                self.audio_dirty = true;
            }
            Action::SetDefaultMic(b) => {
                self.cfg.set_default = b;
                self.save_config();
            }
            Action::SetAutostart(b) => {
                let exe = std::env::current_exe()
                    .ok()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "hushmic.exe".into());
                let cmd = registry::format_run_command(&exe, "--tray");
                if let Err(err) = registry::set_autostart_enabled(b, &cmd) {
                    backend.refuse(action, err);
                    return;
                }
                self.cfg.autostart = b;
                self.save_config();
            }
            Action::SetNotifications(b) => {
                self.cfg.notifications = b;
                self.save_config();
            }
            Action::SetVoiceHold(b) => {
                self.cfg.voice_hold = b;
                self.save_config();
                if let Some(eng) = self.engine.as_ref() {
                    eng.set_voice_hold(b);
                }
            }
            Action::SetAppearance(a) => {
                self.cfg.appearance = a;
                self.save_config();
            }
            Action::SetTray(b) => {
                self.cfg.tray = b;
                self.save_config();
            }
            Action::SetTrayIcon(i) => {
                self.cfg.tray_icon = i;
                self.save_config();
            }
            Action::SetInference(i) => {
                self.cfg.inference = i;
                self.save_config();
                self.jobs.set_engine(Self::files_engine_choice(&self.cfg, ffmpeg));
            }
            Action::ResetProfile(dev) => {
                self.cfg.mic_prefs.remove(&dev);
                self.save_config();
                self.why = Start::Settings;
                self.audio_dirty = true;
            }
            Action::SetupShortcuts => {}
            Action::Refresh => {
                self.poll_slow();
            }
            Action::Retry => {
                self.retry_at = None;
                self.last_error = None;
                self.audio_dirty = true;
            }
            Action::Quit => {
                quit_requested.store(true, Ordering::Release);
                stop.store(true, Ordering::Release);
            }
            Action::UiPage(p) => {
                self.ui.page = p;
                self.save_ui();
            }
            Action::UiFirstRun(step) => {
                self.ui.first_run_step = step;
                self.save_ui();
            }
            Action::UiBeamUsed => {
                self.ui.beam_used = true;
                self.save_ui();
            }
            Action::UiSize(w, h) => {
                self.ui.size = Some([w, h]);
                self.save_ui();
            }
            Action::UiFocused(v) => {
                self.ui_focused = v;
            }
            Action::UiShows(p) => {
                self.ui_shows = p;
            }
            Action::UiFile(file) => {
                self.ui.file = file;
                self.save_ui();
            }
            Action::FilesAdd(p) => {
                let s = p.to_string_lossy().into_owned();
                if let Err(err) = self.jobs.add(&s) {
                    backend.refuse(Action::FilesAdd(p), err);
                }
            }
            Action::FilesRemove(id) => {
                self.jobs.remove(id);
            }
            Action::FilesPlay(id, at) => {
                self.jobs.play(id, at);
            }
            Action::FilesRetry(id) => {
                self.jobs.retry(id);
            }
            Action::FilesStrength(db, target) => match target {
                Some(id) => {
                    self.jobs.set_file_strength(id, db);
                }
                None => {
                    self.cfg.files_strength = Some(db);
                    self.save_config();
                    self.jobs.set_strength(db);
                }
            },
            Action::FilesTrack(id, track) => {
                if let Err(err) = self.jobs.set_track(id, track) {
                    backend.refuse(action, err);
                }
            }
            Action::FilesCleanAnyway => {
                self.jobs.clean_anyway();
            }
            Action::FilesCleanNext(id) => {
                self.jobs.clean_next(id);
            }
            Action::FilesSave(id) => {
                if let Err(err) = self.jobs.save(id, None) {
                    backend.refuse(action, err.to_string());
                }
            }
            Action::FilesSaveTo(id, dir) => {
                if let Err(err) = self.jobs.save(id, Some(dir.clone())) {
                    backend.refuse(Action::FilesSaveTo(id, dir), err.to_string());
                }
            }
            Action::FilesCancelSave(id) => {
                self.jobs.cancel_save(id);
            }
            Action::FilesReplace(id, p) => {
                let s = p.to_string_lossy().into_owned();
                if let Err(err) = self.jobs.replace(id, &s) {
                    backend.refuse(Action::FilesReplace(id, p), err);
                }
            }
            Action::FilesCleanFirst(id) => {
                self.jobs.clean_first(id);
            }
            Action::FilesQuit(yes) => {
                if yes {
                    quit_requested.store(true, Ordering::Release);
                    stop.store(true, Ordering::Release);
                } else {
                    self.jobs.set_ask_quit(false);
                }
            }
            Action::FilesSaveAndQuit => {
                if let Err(err) = self.jobs.save_all_and_quit() {
                    backend.refuse(action, err.to_string());
                }
            }
            Action::FilesCancelQuit => {
                self.jobs.cancel_quit();
            }
            Action::FilesClear => {
                self.jobs.clear();
            }
            Action::FilesUndoClear => {
                self.jobs.undo_clear();
            }
            Action::FilesAskQuit => {
                if self.jobs.at_stake() > 0 {
                    self.jobs.set_ask_quit(true);
                } else {
                    quit_requested.store(true, Ordering::Release);
                    stop.store(true, Ordering::Release);
                }
            }
            Action::FilesFolder(dir) => {
                self.cfg.files_folder = Some(dir.clone());
                self.save_config();
                self.jobs.set_folder(false, Some(dir));
            }
            Action::FilesNextToOriginal => {
                self.cfg.files_folder = None;
                self.save_config();
                self.jobs.set_folder(false, None);
            }
            Action::Answer(yes) => {
                if yes {
                    quit_requested.store(true, Ordering::Release);
                    stop.store(true, Ordering::Release);
                }
            }
            #[cfg(feature = "speakers")]
            Action::SpeakersOn(on) => {
                self.cfg
                    .speakers
                    .get_or_insert_with(SpeakersConfig::default)
                    .enabled = on;
                self.save_config();
            }
            #[cfg(feature = "speakers")]
            Action::SpeakersOutput(out) => {
                self.cfg
                    .speakers
                    .get_or_insert_with(SpeakersConfig::default)
                    .output = out;
                self.save_config();
            }
            #[cfg(feature = "speakers")]
            Action::SpeakersStrength(s) => {
                if let Some(db) = s.attn_limit() {
                    self.cfg
                        .speakers
                        .get_or_insert_with(SpeakersConfig::default)
                        .attn_limit = db;
                    self.save_config();
                }
            }
            #[cfg(feature = "speakers")]
            Action::SpeakersHold(on) => {
                self.speakers_hold = on;
            }
            #[cfg(feature = "speakers")]
            Action::SpeakersRetry => {
                self.speakers.force_restart();
            }
        }
    }
}

struct MtaComGuard(bool);

impl MtaComGuard {
    fn init() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self(hr.is_ok())
    }
}

impl Drop for MtaComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

fn run_loop(
    cfg: Config,
    ui: UiState,
    backend: InProcessBackend,
    opts: RuntimeOptions,
    stop: Arc<AtomicBool>,
    quit_requested: Arc<AtomicBool>,
) {
    let _com = MtaComGuard::init();
    let ffmpeg = if opts.probe_audio {
        Ffmpeg::find()
    } else {
        None
    };
    let cache_root = opts
        .files_cache_dir
        .clone()
        .unwrap_or_else(|| Config::path().with_file_name("files-cache"));
    sweep_stale(&cache_root);

    let (job_tx, job_rx) = mpsc::channel::<JobEvent>();
    let spawner = Box::new(Processes::this_binary(move |ev| {
        let _ = job_tx.send(ev);
    }));
    let mut jobs = Jobs::new(
        cache_root,
        State::files_engine_choice(&cfg, &ffmpeg),
        spawner,
    );
    jobs.set_folder(false, cfg.files_folder.clone());
    if let Some(db) = cfg.files_strength {
        jobs.set_strength(db);
    }

    let look = registry::system_look();
    let mode = RunMode::Suppress;

    let mut st = State {
        cfg,
        ui,
        opts,
        mode,
        unmute_to: RunMode::Suppress,
        lifecycle: Lifecycle::default(),
        generation: 0,
        why: Start::Launch,
        engine: None,
        last_error: None,
        retry_at: None,
        mics: Vec::new(),
        seen: HashMap::new(),
        slots: HashMap::new(),
        default_mic: None,
        cable: None,
        cable_error: None,
        using: Vec::new(),
        mic_clipping: false,
        ui_focused: false,
        ui_shows: None,
        look,
        jobs,
        notifier: Notifier::new(),
        last_slow_poll: Instant::now() - SLOW_POLL_INTERVAL,
        audio_dirty: false,
        #[cfg(feature = "speakers")]
        speakers: SpeakerPoller::default(),
        #[cfg(feature = "speakers")]
        speaker_outputs: Vec::new(),
        #[cfg(feature = "speakers")]
        speaker_default: None,
        #[cfg(feature = "speakers")]
        speakers_hold: false,
    };

    st.poll_slow();
    st.sync_engine();
    #[cfg(feature = "speakers")]
    st.sync_speakers(&backend);

    let mut last_snapshot = st.snapshot();
    backend.publish(last_snapshot.clone());

    while !stop.load(Ordering::Acquire) {
        if let Some(first) = backend.recv_timeout(TICK_INTERVAL) {
            st.apply_action(first, &backend, &ffmpeg, &stop, &quit_requested);
            while let Some(more) = backend.try_recv() {
                st.apply_action(more, &backend, &ffmpeg, &stop, &quit_requested);
            }
        }
        if stop.load(Ordering::Acquire) {
            break;
        }

        while let Ok(ev) = job_rx.try_recv() {
            st.jobs.heard(ev);
        }
        st.jobs.tick();
        if st.jobs.quit_ready() {
            quit_requested.store(true, Ordering::Release);
            break;
        }

        if let Some(eng) = st.engine.as_ref() {
            let tel = eng.poll_telemetry();
            st.mic_clipping = tel.clipping;
            if tel.failed {
                let err = "WASAPI live audio route failed; attempting recovery".to_string();
                st.stop_engine();
                st.lifecycle.failed(&err, st.generation);
                st.last_error = Some(err);
                st.retry_at = Some(Instant::now() + Duration::from_secs(1));
                st.why = Start::Recovery;
                st.last_slow_poll = Instant::now() - SLOW_POLL_INTERVAL;
            }
        }

        if st.last_slow_poll.elapsed() >= SLOW_POLL_INTERVAL {
            st.poll_slow();
        }
        st.sync_engine();

        #[cfg(feature = "speakers")]
        {
            st.sync_speakers(&backend);
            st.speakers.poll();
        }

        let snap = st.snapshot();
        if snap != last_snapshot {
            last_snapshot = snap.clone();
            backend.publish(snap);
        }
    }

    // Quit may not produce a new snapshot. Wake the window or the tray pump.
    if quit_requested.load(Ordering::Acquire) {
        backend.wake();
    }
    st.stop_engine();
    #[cfg(feature = "speakers")]
    {
        st.speakers.sync_spec(None, &|| {});
    }
    st.jobs.shutdown();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::appstate::{Page, Strength};
    use crate::window::link::Link;

    fn mic(name: &str) -> AudioSource {
        AudioSource {
            name: name.into(),
            description: name.into(),
        }
    }

    fn route(
        cfg: &Config,
        names: &[&str],
        default_mic: Option<&str>,
        cable: Option<CablePair>,
    ) -> RouteIdentity {
        let mics: Vec<_> = names.iter().map(|name| mic(name)).collect();
        RouteIdentity {
            microphone: resolve_microphone(cfg, &mics, default_mic),
            cable,
        }
    }

    #[test]
    fn route_identity_tracks_followed_windows_default_changes() {
        let cfg = Config::default();
        let before = route(&cfg, &["mic-a", "mic-b"], Some("mic-a"), None);
        let after = route(&cfg, &["mic-a", "mic-b"], Some("mic-b"), None);
        assert_ne!(before, after);
        assert_eq!(before.microphone.as_deref(), Some("mic-a"));
        assert_eq!(after.microphone.as_deref(), Some("mic-b"));
    }

    #[test]
    fn route_identity_tracks_fallback_and_restored_preferred_microphone() {
        let mut cfg = Config::default();
        cfg.mic = Some("preferred".into());
        let fallback = route(&cfg, &["fallback"], Some("fallback"), None);
        let restored = route(&cfg, &["preferred", "fallback"], Some("fallback"), None);
        assert_ne!(fallback, restored);
        assert_eq!(fallback.microphone.as_deref(), Some("fallback"));
        assert_eq!(restored.microphone.as_deref(), Some("preferred"));
        assert_eq!(restored, route(&cfg, &["preferred", "fallback"], Some("preferred"), None));
        assert_eq!(fallback, route(&cfg, &["fallback"], Some("disconnected"), None));
    }

    #[test]
    fn route_identity_tracks_cable_endpoint_changes_on_same_adapter() {
        let cfg = Config::default();
        let before = route(
            &cfg,
            &["mic"],
            Some("mic"),
            Some(CablePair {
                capture_id: "capture-1".into(),
                render_id: "render-1".into(),
                adapter_id: "adapter".into(),
            }),
        );
        let after = route(
            &cfg,
            &["mic"],
            Some("mic"),
            Some(CablePair {
                capture_id: "capture-2".into(),
                render_id: "render-2".into(),
                adapter_id: "adapter".into(),
            }),
        );
        assert_ne!(before, after);
    }

    fn test_state(mics: &[&str], default_mic: Option<&str>, cable: Option<CablePair>) -> State {
        let cfg = Config::default();
        let ui = UiState::default();
        let opts = RuntimeOptions {
            probe_audio: false,
            persist: false,
            ..RuntimeOptions::default()
        };
        let (tx, _rx) = mpsc::channel();
        let spawner = Box::new(Processes::this_binary(move |ev| {
            let _ = tx.send(ev);
        }));
        let jobs = Jobs::new(
            std::env::temp_dir(),
            State::files_engine_choice(&cfg, &None),
            spawner,
        );
        State {
            cfg,
            ui,
            opts,
            mode: RunMode::Suppress,
            unmute_to: RunMode::Suppress,
            lifecycle: Lifecycle::default(),
            generation: 0,
            why: Start::Launch,
            engine: None,
            last_error: None,
            retry_at: None,
            mics: mics.iter().map(|name| mic(name)).collect(),
            seen: HashMap::new(),
            slots: HashMap::new(),
            default_mic: default_mic.map(str::to_owned),
            cable,
            cable_error: None,
            using: Vec::new(),
            mic_clipping: false,
            ui_focused: false,
            ui_shows: None,
            look: registry::system_look(),
            jobs,
            notifier: Notifier::new(),
            last_slow_poll: Instant::now(),
            audio_dirty: false,
            #[cfg(feature = "speakers")]
            speakers: SpeakerPoller::default(),
            #[cfg(feature = "speakers")]
            speaker_outputs: Vec::new(),
            #[cfg(feature = "speakers")]
            speaker_default: None,
            #[cfg(feature = "speakers")]
            speakers_hold: false,
        }
    }

    #[test]
    fn route_change_clears_retry_backoff_only_when_a_usable_route_exists() {
        let pair = CablePair {
            capture_id: "cap".into(),
            render_id: "ren".into(),
            adapter_id: "adp".into(),
        };
        let mut st = test_state(&["mic-a", "mic-b"], Some("mic-a"), Some(pair.clone()));
        let backoff = Instant::now() + Duration::from_secs(5);
        st.retry_at = Some(backoff);

        let prev = st.route_identity();
        st.mics = vec![mic("mic-b")];
        st.default_mic = Some("mic-b".into());
        st.note_route_change(&prev);
        assert!(st.retry_at.is_none());

        // Switching to no available microphone must keep retry backoff intact.
        st.retry_at = Some(backoff);
        let prev = st.route_identity();
        st.mics.clear();
        st.default_mic = None;
        st.note_route_change(&prev);
        assert_eq!(st.retry_at, Some(backoff));

        // Unchanged route must also keep backoff intact.
        let prev = st.route_identity();
        st.note_route_change(&prev);
        assert_eq!(st.retry_at, Some(backoff));
    }

    #[test]
    fn runtime_applies_gain_strength_mode_and_quit() {
        let mut cfg = Config::default();
        cfg.enabled = false;
        let ui = UiState::default();
        let cache = std::env::temp_dir().join(format!("hushmic-rt-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cache);
        let opts = RuntimeOptions {
            headless: false,
            tray_host: TrayHost::Disabled,
            probe_audio: false,
            persist: false,
            files_cache_dir: Some(cache.clone()),
        };
        let initial = WindowsRuntime::initial_state(&cfg, &ui, &opts);
        let (wakes, events) = std::sync::mpsc::channel();
        let (link, backend) = Link::in_process(initial, move || {
            let _ = wakes.send(());
        });
        let mut handle = WindowsRuntime::start(cfg, ui, backend, opts).unwrap();

        link.send(Action::SetOutputGain(12.0));
        link.send(Action::SetStrength(Strength::Strong));
        link.send(Action::UiPage(Page::Settings));

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(s) = link.state() {
                if (s.sound.current.output_gain_db - 12.0).abs() < 0.01
                    && s.sound.current.strength == Strength::Strong
                    && s.ui.page == Page::Settings
                {
                    break;
                }
            }
            assert!(Instant::now() < deadline, "runtime did not publish updated snapshot");
            thread::sleep(Duration::from_millis(10));
        }

        // Closing the last window must not disconnect the background runtime.
        let tray_link = link.clone();
        drop(link);
        while events.try_recv().is_ok() {}
        tray_link.send(Action::FilesAskQuit);
        let deadline = Instant::now() + Duration::from_secs(3);
        while !handle.quit_requested() {
            assert!(Instant::now() < deadline, "runtime did not honor Quit action");
            thread::sleep(Duration::from_millis(10));
        }
        handle.shutdown();
        assert!(events.try_recv().is_ok(), "tray pump must wake on quit");
        let _ = std::fs::remove_dir_all(&cache);
    }
}
