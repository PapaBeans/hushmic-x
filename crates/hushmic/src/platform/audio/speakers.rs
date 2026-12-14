//! Windows HushMic Speakers supervisor and DSP route (VB-CABLE capture ->
//! 48 kHz mono DPDFNet denoising / stereo dry delay -> physical render endpoint).
//!
//! Includes the P2.6 fix: `SpeakerPoller::poll` drains every queued [`SpeakerStatus`]
//! before checking `is_finished()` and drains once more after joining a finished
//! worker so terminal `Blocked`/`Stopped` events are never dropped.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::{Device, SampleFormat, StreamConfig};
use hushmic_core::types::{attn_sanitized, EngineTier};
use hushmic_denoiser::{Denoiser, Mode, HOP, LATENCY_SAMPLES};
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};

use crate::appstate::{OutputDevice, Phase, SpeakersState, Strength};
use crate::config::Config;

use super::cable_use::CableUse;
use super::clock::{CaptureResampler, RenderClock};
use super::devices::{find_capture_device, find_render_device};
use super::dsp::{load_model, ModelTier};
use super::speaker_devices::{EndpointId, SpeakerDevices};
use super::{AudioFrame, DEFAULT_LEAD_SAMPLES};

const QUEUE_FRAMES: usize = 32_768;

/// User/runtime settings controlling a running Speakers route.
#[derive(Clone, Debug, PartialEq)]
pub struct SpeakerSettings {
    pub enabled: bool,
    pub muted: bool,
    pub bypass: bool,
    pub strength_db: f32,
}

/// Complete pinned specification for a Speakers route (fail-closed if endpoints change).
#[derive(Clone, Debug, PartialEq)]
pub struct SpeakerRouteSpec {
    pub cable_render_id: String,
    pub cable_capture_id: String,
    pub physical_render_id: String,
    pub adapter_id: String,
    pub settings: SpeakerSettings,
}

/// Lifecycle phase emitted by the Speakers supervisor worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Readiness {
    Starting,
    Ready,
    Recovering,
    Blocked,
    Stopped,
}

/// Live status snapshot emitted by the Speakers supervisor worker.
#[derive(Clone, Debug, PartialEq)]
pub struct SpeakerStatus {
    pub readiness: Readiness,
    pub enabled: bool,
    pub muted: bool,
    pub bypass: bool,
    pub strength_db: f32,
    pub capture_id: String,
    pub render_id: String,
    pub message: Option<String>,
}

/// Control messages sent from the runtime to an active [`SpeakerSession`].
#[derive(Clone, Debug, PartialEq)]
pub enum SpeakerCommand {
    Stop,
    SetEnabled(bool),
    SetMuted(bool),
    SetBypass(bool),
    SetStrengthDb(f32),
}

/// Active background supervisor driving one pinned VB-CABLE -> physical speaker route.
pub struct SpeakerSession {
    pub events: mpsc::Receiver<SpeakerStatus>,
    commands: mpsc::Sender<SpeakerCommand>,
    worker: Option<JoinHandle<()>>,
}

impl SpeakerSession {
    /// Start supervising `spec`; invokes `wake()` whenever a new [`SpeakerStatus`] arrives.
    pub fn start(
        spec: SpeakerRouteSpec,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let (event_tx, events) = mpsc::channel();
        let (commands, cmd_rx) = mpsc::channel();
        let wake = Arc::new(wake);
        let worker_wake = Arc::clone(&wake);
        let worker = thread::Builder::new()
            .name("hushmic-speakers".into())
            .spawn(move || {
                let mut emit = |status: SpeakerStatus| {
                    let _ = event_tx.send(status);
                    (worker_wake)();
                };
                if let Err(err) = supervise(&spec, cmd_rx, &mut emit) {
                    emit(SpeakerStatus {
                        readiness: Readiness::Blocked,
                        enabled: false,
                        muted: spec.settings.muted,
                        bypass: spec.settings.bypass,
                        strength_db: attn_sanitized(spec.settings.strength_db),
                        capture_id: spec.cable_capture_id.clone(),
                        render_id: spec.physical_render_id.clone(),
                        message: Some(err),
                    });
                }
            })
            .map_err(|e| format!("starting HushMic Speakers supervisor failed: {e}"))?;

        Ok(Self {
            events,
            commands,
            worker: Some(worker),
        })
    }

    pub fn command(&self, command: SpeakerCommand) -> Result<(), String> {
        self.commands
            .send(command)
            .map_err(|_| "Speakers session is no longer running".to_owned())
    }

    pub fn try_recv(&self) -> Option<SpeakerStatus> {
        self.events.try_recv().ok()
    }

    pub fn is_finished(&self) -> bool {
        self.worker.as_ref().is_none_or(JoinHandle::is_finished)
    }

    pub fn request_stop(&self) {
        let _ = self.commands.send(SpeakerCommand::Stop);
    }

    /// Join the finished (or stopping) worker and drain every remaining status event.
    pub fn finish_drain(mut self, mut on_status: impl FnMut(SpeakerStatus)) {
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        while let Ok(status) = self.events.try_recv() {
            on_status(status);
        }
    }
}

impl Drop for SpeakerSession {
    fn drop(&mut self) {
        let _ = self.commands.send(SpeakerCommand::Stop);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Poller owning the active [`SpeakerSession`] and latest observed status.
#[derive(Default)]
pub struct SpeakerPoller {
    session: Option<SpeakerSession>,
    route_key: Option<(String, String, String)>,
    pub last_status: Option<SpeakerStatus>,
    generation: u64,
    consecutive_failures: u32,
}

impl SpeakerPoller {
    /// Start or update the Speakers session so it matches `spec`.
    /// Passing `None` stops any running session cleanly.
    pub fn sync_spec(
        &mut self,
        spec: Option<SpeakerRouteSpec>,
        wake: &(impl Fn() + Send + Sync + Clone + 'static),
    ) {
        match spec {
            None => {
                if let Some(session) = self.session.take() {
                    session.request_stop();
                    session.finish_drain(|ev| self.record_status(ev));
                    self.generation += 1;
                }
                self.route_key = None;
                self.last_status = None;
                self.consecutive_failures = 0;
            }
            Some(spec) => {
                let new_key = (
                    spec.cable_render_id.clone(),
                    spec.cable_capture_id.clone(),
                    spec.physical_render_id.clone(),
                );
                let route_changed = self.route_key.as_ref() != Some(&new_key);
                if route_changed || self.session.is_none() {
                    if let Some(old) = self.session.take() {
                        old.request_stop();
                        old.finish_drain(|ev| self.record_status(ev));
                    }
                    self.generation += 1;
                    self.route_key = Some(new_key);
                    match SpeakerSession::start(spec.clone(), wake.clone()) {
                        Ok(session) => {
                            self.session = Some(session);
                        }
                        Err(err) => {
                            self.last_status = Some(SpeakerStatus {
                                readiness: Readiness::Blocked,
                                enabled: false,
                                muted: spec.settings.muted,
                                bypass: spec.settings.bypass,
                                strength_db: spec.settings.strength_db,
                                capture_id: spec.cable_capture_id,
                                render_id: spec.physical_render_id,
                                message: Some(err),
                            });
                            self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                        }
                    }
                } else if let Some(session) = self.session.as_ref() {
                    let _ = session.command(SpeakerCommand::SetEnabled(spec.settings.enabled));
                    let _ = session.command(SpeakerCommand::SetMuted(spec.settings.muted));
                    let _ = session.command(SpeakerCommand::SetBypass(spec.settings.bypass));
                    let _ =
                        session.command(SpeakerCommand::SetStrengthDb(spec.settings.strength_db));
                }
            }
        }
    }

    /// Force-restart the current route (used by UI "Try again").
    pub fn force_restart(&mut self) {
        if let Some(old) = self.session.take() {
            old.request_stop();
            old.finish_drain(|ev| self.record_status(ev));
        }
        self.route_key = None;
        self.consecutive_failures = 0;
    }

    /// P2.6 fix: drain ALL queued status events BEFORE checking `is_finished()`,
    /// and once finished, join and drain once more so terminal `Blocked` / `Stopped`
    /// events emitted just before exit are preserved.
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        let mut pending = Vec::new();
        if let Some(session) = self.session.as_ref() {
            while let Some(status) = session.try_recv() {
                pending.push(status);
            }
        }
        for status in pending {
            self.record_status(status);
            changed = true;
        }
        if self.session.as_ref().is_some_and(SpeakerSession::is_finished) {
            let finished = self.session.take().unwrap();
            let mut drained = Vec::new();
            finished.finish_drain(|ev| drained.push(ev));
            for status in drained {
                self.record_status(status);
                changed = true;
            }
        }
        changed
    }

    fn record_status(&mut self, status: SpeakerStatus) {
        match status.readiness {
            Readiness::Ready => self.consecutive_failures = 0,
            Readiness::Recovering | Readiness::Blocked => {
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
            }
            Readiness::Starting | Readiness::Stopped => {}
        }
        self.last_status = Some(status);
    }

    /// Build the [`SpeakersState`] section of [`AppState`] from current config & status.
    pub fn to_speakers_state(
        &self,
        cfg: &Config,
        outputs: &[OutputDevice],
        system_default: Option<String>,
        hold: bool,
    ) -> SpeakersState {
        let spk = cfg.speakers.clone().unwrap_or_default();
        let enabled = cfg.enabled && spk.enabled;
        let (phase, error, playing_on, held, tier) = if !enabled {
            (Phase::Off, None, None, false, None)
        } else if let Some(status) = self.last_status.as_ref() {
            let phase = match status.readiness {
                Readiness::Starting => Phase::Starting,
                Readiness::Ready => Phase::Ready,
                Readiness::Recovering => Phase::Reconnecting,
                Readiness::Blocked | Readiness::Stopped => Phase::Down,
            };
            let playing = (phase == Phase::Ready).then(|| status.render_id.clone());
            let tier = (phase == Phase::Ready).then_some(EngineTier::Quality);
            (phase, status.message.clone(), playing, status.bypass || hold, tier)
        } else if self.session.is_some() {
            (Phase::Starting, None, None, hold, None)
        } else {
            (Phase::Down, None, None, false, None)
        };

        SpeakersState {
            enabled: spk.enabled,
            phase,
            failing: enabled && self.consecutive_failures >= 3,
            error,
            output: spk.output,
            playing_on,
            system_default,
            outputs: outputs.to_vec(),
            strength: Strength::from_attn(spk.attn_limit),
            attn_limit: spk.attn_limit,
            held,
            is_default: false,
            playing: Vec::new(),
            left: Vec::new(),
            tier,
            generation: self.generation,
        }
    }
}

fn validate_spec(spec: &SpeakerRouteSpec) -> Result<(), String> {
    if spec.adapter_id.is_empty() {
        return Err("VB-CABLE adapter identity is missing".into());
    }
    if spec.cable_render_id == spec.physical_render_id
        || spec.cable_capture_id == spec.physical_render_id
    {
        return Err(
            "Speakers output must be a physical endpoint separate from both VB-CABLE endpoints"
                .into(),
        );
    }
    let capture = EndpointId(spec.cable_capture_id.clone());
    let cable_render = EndpointId(spec.cable_render_id.clone());
    let physical = EndpointId(spec.physical_render_id.clone());
    find_capture_device(&spec.cable_capture_id)?;
    find_render_device(&spec.cable_render_id)?;
    find_render_device(&spec.physical_render_id)?;
    let devices = SpeakerDevices::enumerate()?;
    devices.validate_route(&cable_render, &capture, &physical)?;
    let pair = devices
        .playback_pairs
        .iter()
        .find(|pair| pair.render.id == cable_render && pair.capture == capture)
        .ok_or_else(|| "selected VB-CABLE capture/render pair is no longer available".to_owned())?;
    if pair.adapter_id != spec.adapter_id {
        return Err("selected endpoints are not from the same verified VB-Audio adapter".into());
    }
    Ok(())
}

fn supervise(
    spec: &SpeakerRouteSpec,
    commands: mpsc::Receiver<SpeakerCommand>,
    events: &mut impl FnMut(SpeakerStatus),
) -> Result<(), String> {
    let muted = Arc::new(AtomicBool::new(spec.settings.muted));
    let bypass = Arc::new(AtomicBool::new(spec.settings.bypass));
    let enabled = Arc::new(AtomicBool::new(spec.settings.enabled));
    let strength = Arc::new(AtomicU32::new(
        attn_sanitized(spec.settings.strength_db).to_bits(),
    ));
    let mut active: Option<ActiveRoute> = None;
    let mut announced_ready = false;
    let mut retry_at = Instant::now();

    emit_status(
        events,
        spec,
        Readiness::Starting,
        &enabled,
        &muted,
        &bypass,
        &strength,
        None,
    );

    validate_spec(spec)?;
    let mut adapter_use = if enabled.load(Ordering::Acquire) {
        Some(CableUse::acquire(&spec.adapter_id)?)
    } else {
        None
    };

    loop {
        match commands.recv_timeout(Duration::from_millis(30)) {
            Ok(SpeakerCommand::Stop) => break,
            Ok(SpeakerCommand::SetEnabled(on)) => {
                enabled.store(on, Ordering::Release);
                if !on {
                    active.take();
                    adapter_use.take();
                } else {
                    retry_at = Instant::now();
                    if adapter_use.is_none() {
                        validate_spec(spec)?;
                        adapter_use = Some(CableUse::acquire(&spec.adapter_id)?);
                    }
                }
            }
            Ok(SpeakerCommand::SetMuted(on)) => muted.store(on, Ordering::Release),
            Ok(SpeakerCommand::SetBypass(on)) => bypass.store(on, Ordering::Release),
            Ok(SpeakerCommand::SetStrengthDb(db)) => {
                strength.store(attn_sanitized(db).to_bits(), Ordering::Release);
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }

        if !enabled.load(Ordering::Acquire) {
            if active.take().is_some() || announced_ready {
                emit_status(
                    events,
                    spec,
                    Readiness::Stopped,
                    &enabled,
                    &muted,
                    &bypass,
                    &strength,
                    None,
                );
                announced_ready = false;
            }
            continue;
        }

        if let Some(route) = &active {
            let elapsed_ms = route.opened_at.elapsed().as_millis() as u64;
            let last_packet = route.last_capture_ms.load(Ordering::Acquire);
            if elapsed_ms.saturating_sub(last_packet) >= 2_000 {
                if let Ok(mut slot) = route.error.lock() {
                    *slot = Some(
                        "pinned VB-CABLE capture stopped delivering frames; reopening only the selected endpoints"
                            .into(),
                    );
                }
                route.failed.store(true, Ordering::Release);
            }
            if route.failed.load(Ordering::Acquire) {
                let error = route
                    .error
                    .lock()
                    .ok()
                    .and_then(|mut value| value.take())
                    .unwrap_or_else(|| {
                        "a pinned audio stream failed; output is silent while the route recovers"
                            .into()
                    });
                active.take();
                emit_status(
                    events,
                    spec,
                    Readiness::Recovering,
                    &enabled,
                    &muted,
                    &bypass,
                    &strength,
                    Some(error),
                );
                retry_at = Instant::now() + Duration::from_millis(500);
                announced_ready = false;
            }
        }

        if active.is_none() && Instant::now() >= retry_at {
            match validate_spec(spec)
                .and_then(|()| open_route(spec, muted.clone(), bypass.clone(), strength.clone()))
            {
                Ok(route) => {
                    active = Some(route);
                    announced_ready = true;
                    emit_status(
                        events,
                        spec,
                        Readiness::Ready,
                        &enabled,
                        &muted,
                        &bypass,
                        &strength,
                        None,
                    );
                }
                Err(error) => {
                    let denied = error.to_ascii_lowercase().contains("0x80070005")
                        || error.contains("E_ACCESSDENIED");
                    if denied || terminal_open_error(&error) {
                        emit_status(
                            events,
                            spec,
                            Readiness::Blocked,
                            &enabled,
                            &muted,
                            &bypass,
                            &strength,
                            Some(error),
                        );
                        return Ok(());
                    }
                    emit_status(
                        events,
                        spec,
                        Readiness::Recovering,
                        &enabled,
                        &muted,
                        &bypass,
                        &strength,
                        Some(error),
                    );
                    retry_at = Instant::now() + Duration::from_millis(500);
                    announced_ready = true;
                }
            }
        }
    }

    active.take();
    emit_status(
        events,
        spec,
        Readiness::Stopped,
        &enabled,
        &muted,
        &bypass,
        &strength,
        None,
    );
    Ok(())
}

fn terminal_open_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    [
        "unsupported",
        "is missing:",
        "model is missing",
        "dll is missing",
        "loading onnx runtime",
        "loading dpdfnet",
        "not a verified virtual pair",
        "not a verified physical",
        "not from the same verified",
        "adapter identity is missing",
        "pnp adapter identity",
        "refusing unverified",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

#[allow(clippy::too_many_arguments)]
fn emit_status(
    events: &mut impl FnMut(SpeakerStatus),
    spec: &SpeakerRouteSpec,
    readiness: Readiness,
    enabled: &AtomicBool,
    muted: &AtomicBool,
    bypass: &AtomicBool,
    strength: &AtomicU32,
    message: Option<String>,
) {
    events(SpeakerStatus {
        readiness,
        enabled: enabled.load(Ordering::Acquire),
        muted: muted.load(Ordering::Acquire),
        bypass: bypass.load(Ordering::Acquire),
        strength_db: f32::from_bits(strength.load(Ordering::Acquire)),
        capture_id: spec.cable_capture_id.clone(),
        render_id: spec.physical_render_id.clone(),
        message,
    });
}

struct ActiveRoute {
    failed: Arc<AtomicBool>,
    error: Arc<std::sync::Mutex<Option<String>>>,
    stop: Arc<AtomicBool>,
    capture: Option<cpal::Stream>,
    render: Option<cpal::Stream>,
    worker: Option<JoinHandle<()>>,
    opened_at: Instant,
    last_capture_ms: Arc<AtomicU64>,
}

impl Drop for ActiveRoute {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.as_ref() {
            worker.thread().unpark();
        }
        self.failed.store(true, Ordering::Release);
        drop(self.render.take());
        drop(self.capture.take());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn open_route(
    spec: &SpeakerRouteSpec,
    muted: Arc<AtomicBool>,
    bypass: Arc<AtomicBool>,
    strength: Arc<AtomicU32>,
) -> Result<ActiveRoute, String> {
    let input = find_capture_device(&spec.cable_capture_id)?;
    let output = find_render_device(&spec.physical_render_id)?;
    let input_supported = input
        .default_input_config()
        .map_err(|e| format!("reading pinned VB-CABLE capture format: {e}"))?;
    let output_supported = output
        .default_output_config()
        .map_err(|e| format!("reading pinned physical output format: {e}"))?;
    if input_supported.channels() == 0 || input_supported.channels() > 2 {
        return Err(format!(
            "VB-CABLE capture has {} channels; Speakers requires mono or stereo",
            input_supported.channels()
        ));
    }
    if output_supported.channels() == 0 {
        return Err("physical output reports zero channels".into());
    }
    let input_config: StreamConfig = input_supported.clone().into();
    let output_config: StreamConfig = output_supported.clone().into();
    let cap = QUEUE_FRAMES.max(4 * DEFAULT_LEAD_SAMPLES);
    let (input_tx, input_rx) = HeapRb::<StereoInput>::new(cap).split();
    let (clean_tx, clean_rx) = HeapRb::<AudioFrame>::new(cap).split();
    let (left_tx, left_rx) = HeapRb::<AudioFrame>::new(cap).split();
    let (right_tx, right_rx) = HeapRb::<AudioFrame>::new(cap).split();
    let stop = Arc::new(AtomicBool::new(false));
    let failed = Arc::new(AtomicBool::new(false));
    let error = Arc::new(std::sync::Mutex::new(None));
    let opened_at = Instant::now();
    let capture_epoch = Arc::new(opened_at);
    let last_capture_ms = Arc::new(AtomicU64::new(0));
    let thread_stop = stop.clone();
    let thread_failed = failed.clone();
    let thread_error = error.clone();
    let thread_strength = strength.clone();
    let engine = load_model(ModelTier::Quality)?;
    let worker = thread::Builder::new()
        .name("hushmic-speakers-dsp".into())
        .spawn(move || {
            if let Err(message) = run_worker(
                engine,
                input_rx,
                clean_tx,
                left_tx,
                right_tx,
                thread_stop,
                thread_failed.clone(),
                thread_strength,
            ) {
                if let Ok(mut value) = thread_error.lock() {
                    *value = Some(message);
                }
                thread_failed.store(true, Ordering::Release);
            }
        })
        .map_err(|e| format!("starting Speakers DSP worker: {e}"))?;

    let mut route = ActiveRoute {
        failed,
        error,
        stop,
        capture: None,
        render: None,
        worker: Some(worker),
        opened_at,
        last_capture_ms: last_capture_ms.clone(),
    };
    route.capture = Some(build_capture_dispatch(
        &input,
        &input_config,
        input_supported.sample_format(),
        input_tx,
        route.failed.clone(),
        route.error.clone(),
        route.worker.as_ref().expect("worker set").thread().clone(),
        capture_epoch,
        last_capture_ms,
    )?);
    route.render = Some(build_render_dispatch(
        &output,
        &output_config,
        output_supported.sample_format(),
        clean_rx,
        left_rx,
        right_rx,
        muted,
        bypass,
        route.failed.clone(),
        route.error.clone(),
    )?);
    route
        .render
        .as_ref()
        .expect("render set")
        .play()
        .map_err(|e| format!("starting pinned physical Speakers output: {e}"))?;
    route
        .capture
        .as_ref()
        .expect("capture set")
        .play()
        .map_err(|e| format!("starting pinned VB-CABLE capture: {e}"))?;
    Ok(route)
}

#[derive(Clone, Copy)]
struct StereoInput {
    mono: f32,
    left: f32,
    right: f32,
}

struct StereoDelay {
    left: Vec<f32>,
    right: Vec<f32>,
    next: usize,
}

impl StereoDelay {
    fn new(samples: usize) -> Self {
        Self {
            left: vec![0.0; samples],
            right: vec![0.0; samples],
            next: 0,
        }
    }

    fn push(&mut self, frame: StereoInput) -> (f32, f32) {
        let delayed = (self.left[self.next], self.right[self.next]);
        self.left[self.next] = frame.left;
        self.right[self.next] = frame.right;
        self.next = (self.next + 1) % self.left.len();
        delayed
    }
}

fn select_output(clean_mono: f32, dry: (f32, f32), bypass: bool, muted: bool) -> (f32, f32) {
    if muted {
        (0.0, 0.0)
    } else if bypass {
        dry
    } else {
        (clean_mono, clean_mono)
    }
}

#[allow(clippy::too_many_arguments)]
fn run_worker(
    mut engine: Denoiser,
    mut input: HeapCons<StereoInput>,
    mut clean: HeapProd<AudioFrame>,
    mut left: HeapProd<AudioFrame>,
    mut right: HeapProd<AudioFrame>,
    stop: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    strength: Arc<AtomicU32>,
) -> Result<(), String> {
    engine.set_mode(Mode::Process);
    engine.set_attenuation_limit_db(f32::from_bits(strength.load(Ordering::Acquire)));
    let mut mono_hop = [0.0f32; HOP];
    let mut clean_hop = [0.0f32; HOP];
    let mut dry_l = [0.0f32; HOP];
    let mut dry_r = [0.0f32; HOP];
    let mut dry_delay = StereoDelay::new(LATENCY_SAMPLES);
    let mut fill = 0usize;
    engine.reset();
    while !stop.load(Ordering::Acquire) && !failed.load(Ordering::Acquire) {
        let Some(frame) = input.try_pop() else {
            thread::park_timeout(Duration::from_millis(5));
            continue;
        };
        let (delayed_l, delayed_r) = dry_delay.push(frame);
        mono_hop[fill] = frame.mono;
        dry_l[fill] = delayed_l;
        dry_r[fill] = delayed_r;
        fill += 1;
        if fill == HOP {
            engine.set_attenuation_limit_db(f32::from_bits(strength.load(Ordering::Acquire)));
            engine
                .process_hop(&mono_hop, &mut clean_hop)
                .map_err(|e| format!("DPDFNet inference failed: {e}"))?;
            enqueue_hop(
                &clean_hop, &dry_l, &dry_r, &mut clean, &mut left, &mut right,
            )?;
            fill = 0;
        }
    }
    Ok(())
}

fn enqueue_hop(
    clean_hop: &[f32; HOP],
    dry_left: &[f32; HOP],
    dry_right: &[f32; HOP],
    clean: &mut HeapProd<AudioFrame>,
    left: &mut HeapProd<AudioFrame>,
    right: &mut HeapProd<AudioFrame>,
) -> Result<(), String> {
    for i in 0..HOP {
        let phase = 0;
        if clean
            .try_push(AudioFrame {
                sample: clean_hop[i],
                phase,
            })
            .is_err()
            || left
                .try_push(AudioFrame {
                    sample: dry_left[i],
                    phase,
                })
                .is_err()
            || right
                .try_push(AudioFrame {
                    sample: dry_right[i],
                    phase,
                })
                .is_err()
        {
            return Err("Speakers output queue overflow; route stopped fail-closed".into());
        }
    }
    Ok(())
}

trait InputSample: cpal::SizedSample + Copy {
    fn normalized(self) -> f32;
}
impl InputSample for f32 {
    fn normalized(self) -> f32 {
        if self.is_finite() {
            self.clamp(-1.0, 1.0)
        } else {
            0.0
        }
    }
}
impl InputSample for i16 {
    fn normalized(self) -> f32 {
        self as f32 / 32768.0
    }
}
impl InputSample for u16 {
    fn normalized(self) -> f32 {
        (self as f32 - 32768.0) / 32768.0
    }
}

#[allow(clippy::too_many_arguments)]
fn build_capture<T: InputSample>(
    device: &Device,
    config: &StreamConfig,
    format: SampleFormat,
    mut producer: HeapProd<StereoInput>,
    failed: Arc<AtomicBool>,
    error: Arc<std::sync::Mutex<Option<String>>>,
    worker: thread::Thread,
    capture_epoch: Arc<Instant>,
    last_capture_ms: Arc<AtomicU64>,
) -> Result<cpal::Stream, String> {
    if T::FORMAT != format {
        return Err("WASAPI capture format changed during stream setup".into());
    }
    if !(24_000..=192_000).contains(&config.sample_rate) {
        return Err(format!(
            "unsupported VB-CABLE capture rate {} Hz",
            config.sample_rate
        ));
    }
    let channels = config.channels as usize;
    let mut mono_rs = CaptureResampler::new(config.sample_rate)?;
    let mut left_rs = CaptureResampler::new(config.sample_rate)?;
    let mut right_rs = CaptureResampler::new(config.sample_rate)?;
    let callback_failed = failed.clone();
    let callback_error = error.clone();
    let stream_failed = failed.clone();
    let stream_error = error.clone();
    device
        .build_input_stream(
            config,
            move |data: &[T], _| {
                for frame in data.chunks_exact(channels) {
                    let l = frame[0].normalized();
                    let r = if channels > 1 { frame[1].normalized() } else { l };
                    let mono = 0.5 * (l + r);
                    let mut mono_values = [0.0f32; 3];
                    let mut left_values = [0.0f32; 3];
                    let mut right_values = [0.0f32; 3];
                    let (mut mc, mut lc, mut rc) = (0, 0, 0);
                    mono_rs.push(mono, |v| {
                        if mc < mono_values.len() {
                            mono_values[mc] = v;
                            mc += 1;
                        }
                    });
                    left_rs.push(l, |v| {
                        if lc < left_values.len() {
                            left_values[lc] = v;
                            lc += 1;
                        }
                    });
                    right_rs.push(r, |v| {
                        if rc < right_values.len() {
                            right_values[rc] = v;
                            rc += 1;
                        }
                    });
                    if mc != lc || mc != rc {
                        callback_failed.store(true, Ordering::Release);
                        if let Ok(mut slot) = callback_error.lock() {
                            *slot = Some("capture resamplers lost stereo alignment".into());
                        }
                        return;
                    }
                    for i in 0..mc {
                        if producer
                            .try_push(StereoInput {
                                mono: mono_values[i],
                                left: left_values[i],
                                right: right_values[i],
                            })
                            .is_err()
                        {
                            callback_failed.store(true, Ordering::Release);
                            if let Ok(mut slot) = callback_error.lock() {
                                *slot = Some(
                                    "Speakers capture queue overflow; route stopped fail-closed"
                                        .into(),
                                );
                            }
                            return;
                        }
                    }
                }
                worker.unpark();
                last_capture_ms.store(
                    capture_epoch.elapsed().as_millis() as u64,
                    Ordering::Release,
                );
            },
            move |e| {
                stream_failed.store(true, Ordering::Release);
                if let Ok(mut slot) = stream_error.lock() {
                    *slot = Some(format!("pinned Speakers capture stream failed: {e}"));
                }
            },
            None,
        )
        .map_err(|e| format!("building pinned Speakers capture stream: {e}"))
}

#[allow(clippy::too_many_arguments)]
fn build_capture_dispatch(
    device: &Device,
    config: &StreamConfig,
    format: SampleFormat,
    producer: HeapProd<StereoInput>,
    failed: Arc<AtomicBool>,
    error: Arc<std::sync::Mutex<Option<String>>>,
    worker: thread::Thread,
    capture_epoch: Arc<Instant>,
    last_capture_ms: Arc<AtomicU64>,
) -> Result<cpal::Stream, String> {
    match format {
        SampleFormat::F32 => build_capture::<f32>(
            device,
            config,
            format,
            producer,
            failed,
            error,
            worker,
            capture_epoch,
            last_capture_ms,
        ),
        SampleFormat::I16 => build_capture::<i16>(
            device,
            config,
            format,
            producer,
            failed,
            error,
            worker,
            capture_epoch,
            last_capture_ms,
        ),
        SampleFormat::U16 => build_capture::<u16>(
            device,
            config,
            format,
            producer,
            failed,
            error,
            worker,
            capture_epoch,
            last_capture_ms,
        ),
        other => Err(format!(
            "unsupported pinned Speakers capture format: {other:?}"
        )),
    }
}

trait OutputSample: cpal::SizedSample + Copy {
    fn encode(value: f32) -> Self;
}
impl OutputSample for f32 {
    fn encode(v: f32) -> Self {
        v.clamp(-1.0, 1.0)
    }
}
impl OutputSample for i16 {
    fn encode(v: f32) -> Self {
        (v.clamp(-1.0, 1.0) * 32767.0) as i16
    }
}
impl OutputSample for u16 {
    fn encode(v: f32) -> Self {
        ((v.clamp(-1.0, 1.0) * 32767.0) + 32768.0) as u16
    }
}

#[allow(clippy::too_many_arguments)]
fn build_render<T: OutputSample>(
    device: &Device,
    config: &StreamConfig,
    format: SampleFormat,
    clean: HeapCons<AudioFrame>,
    left: HeapCons<AudioFrame>,
    right: HeapCons<AudioFrame>,
    muted: Arc<AtomicBool>,
    bypass: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    error: Arc<std::sync::Mutex<Option<String>>>,
) -> Result<cpal::Stream, String> {
    if T::FORMAT != format {
        return Err("WASAPI output format changed during stream setup".into());
    }
    let channels = config.channels as usize;
    let rate = config.sample_rate;
    let mut c = clean;
    let mut l = left;
    let mut r = right;
    let mut clean_clock = RenderClock::new(rate, DEFAULT_LEAD_SAMPLES)?;
    let mut left_clock = RenderClock::new(rate, DEFAULT_LEAD_SAMPLES)?;
    let mut right_clock = RenderClock::new(rate, DEFAULT_LEAD_SAMPLES)?;
    let callback_failed = failed.clone();
    let callback_error = error.clone();
    let mut primed = false;
    device
        .build_output_stream(
            config,
            move |data: &mut [T], _| {
                let quantum = data.len() / channels;
                let available = c.occupied_len();
                let lead = DEFAULT_LEAD_SAMPLES
                    + (quantum as f64 * clean_clock.step()).ceil() as usize
                    + clean_clock.lookahead();
                if lead > c.capacity().get() {
                    callback_failed.store(true, Ordering::Release);
                    if let Ok(mut slot) = callback_error.lock() {
                        *slot = Some(
                            "physical Speakers output quantum exceeds its bounded queue".into(),
                        );
                    }
                }
                if !primed && available >= lead {
                    primed = true;
                }
                if primed {
                    clean_clock.observe_fill(available, lead.max(HOP));
                    left_clock.observe_fill(available, lead.max(HOP));
                    right_clock.observe_fill(available, lead.max(HOP));
                }
                for frame in data.chunks_mut(channels) {
                    let should_consume = primed && !callback_failed.load(Ordering::Acquire);
                    let filtered = if should_consume {
                        clean_clock.next_sample(&mut c, 0).unwrap_or(0.0)
                    } else {
                        0.0
                    };
                    let dry_l = if should_consume {
                        left_clock.next_sample(&mut l, 0).unwrap_or(0.0)
                    } else {
                        0.0
                    };
                    let dry_r = if should_consume {
                        right_clock.next_sample(&mut r, 0).unwrap_or(0.0)
                    } else {
                        0.0
                    };
                    let (out_l, out_r) = select_output(
                        filtered,
                        (dry_l, dry_r),
                        bypass.load(Ordering::Acquire),
                        muted.load(Ordering::Acquire),
                    );
                    if channels == 1 {
                        frame[0] = T::encode(0.5 * (out_l + out_r));
                    } else {
                        frame[0] = T::encode(out_l);
                        frame[1] = T::encode(out_r);
                        for extra in frame.iter_mut().skip(2) {
                            *extra = T::encode(0.5 * (out_l + out_r));
                        }
                    }
                }
            },
            move |e| {
                failed.store(true, Ordering::Release);
                if let Ok(mut slot) = error.lock() {
                    *slot = Some(format!("pinned physical Speakers output failed: {e}"));
                }
            },
            None,
        )
        .map_err(|e| format!("building pinned physical Speakers output: {e}"))
}

#[allow(clippy::too_many_arguments)]
fn build_render_dispatch(
    device: &Device,
    config: &StreamConfig,
    format: SampleFormat,
    clean: HeapCons<AudioFrame>,
    left: HeapCons<AudioFrame>,
    right: HeapCons<AudioFrame>,
    muted: Arc<AtomicBool>,
    bypass: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    error: Arc<std::sync::Mutex<Option<String>>>,
) -> Result<cpal::Stream, String> {
    match format {
        SampleFormat::F32 => build_render::<f32>(
            device, config, format, clean, left, right, muted, bypass, failed, error,
        ),
        SampleFormat::I16 => build_render::<i16>(
            device, config, format, clean, left, right, muted, bypass, failed, error,
        ),
        SampleFormat::U16 => build_render::<u16>(
            device, config, format, clean, left, right, muted, bypass, failed, error,
        ),
        other => Err(format!(
            "unsupported pinned physical Speakers output format: {other:?}"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_status_sent_before_worker_exit_is_never_lost() {
        let (tx, events) = mpsc::channel();
        let (commands, _cmd_rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            let _ = tx.send(SpeakerStatus {
                readiness: Readiness::Starting,
                enabled: true,
                muted: false,
                bypass: false,
                strength_db: 24.0,
                capture_id: "wasapi:cap".into(),
                render_id: "wasapi:spk".into(),
                message: None,
            });
            let _ = tx.send(SpeakerStatus {
                readiness: Readiness::Blocked,
                enabled: false,
                muted: false,
                bypass: false,
                strength_db: 24.0,
                capture_id: "wasapi:cap".into(),
                render_id: "wasapi:spk".into(),
                message: Some("Access denied (0x80070005)".into()),
            });
        });
        while !worker.is_finished() {
            thread::sleep(Duration::from_millis(1));
        }

        let mut poller = SpeakerPoller {
            session: Some(SpeakerSession {
                events,
                commands,
                worker: Some(worker),
            }),
            route_key: Some((
                "wasapi:cable-ren".into(),
                "wasapi:cap".into(),
                "wasapi:spk".into(),
            )),
            last_status: None,
            generation: 1,
            consecutive_failures: 0,
        };

        assert!(poller.poll());
        let last = poller
            .last_status
            .as_ref()
            .expect("terminal Blocked status must be retained after worker exit");
        assert_eq!(last.readiness, Readiness::Blocked);
        assert_eq!(
            last.message.as_deref(),
            Some("Access denied (0x80070005)")
        );
        assert!(poller.session.is_none());
    }
}
