//! Live Windows low-latency WASAPI denoiser pipeline orchestrator.

use std::{
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    thread::JoinHandle,
};

use cpal::{traits::DeviceTrait, StreamConfig};
use hushmic_core::output_gain::OutputGain;
use hushmic_denoiser::{Mode, HOP};
use ringbuf::{traits::Split, HeapRb};

use super::{
    cable::{cable_for_endpoint, validate_pair, validate_source, EndpointRecord, Flow},
    cable_use::CableUse,
    capture::{self, CaptureControl},
    devices::{find_capture_device, find_render_device},
    dsp::{self, DspControls, ModelTier},
    latency_trace::LatencyTrace,
    shm_bridge,
    telemetry::{SampleTap, LIVE_HISTORY_SAMPLES},
    wasapi_render, AudioFrame, RouteError, DEFAULT_LEAD_SAMPLES,
};

/// Output sink target for a live Windows denoiser pipeline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RenderTarget {
    /// Verified VB-CABLE render/capture pair via low-latency `IAudioClient3`.
    WasapiDevice {
        capture_id: String,
        render_id: String,
        adapter_id: String,
    },
    /// Lock-free shared-memory PCM bridge (`HushMicPcmBridgeV1`).
    ShmBridge { name: String },
}

/// Configuration used to start a live Windows audio session.
#[derive(Clone)]
pub struct LiveConfig {
    pub input_id: String,
    pub tier: ModelTier,
    pub strength_db: f32,
    pub output_gain_db: f32,
    pub mode: Mode,
    pub voice_hold: bool,
    pub lead_samples: usize,
    pub target: RenderTarget,
    pub latency_trace: Option<Arc<LatencyTrace>>,
}

impl LiveConfig {
    pub fn with_wasapi_pair(
        input_id: String,
        capture_id: String,
        render_id: String,
        adapter_id: String,
    ) -> Self {
        Self {
            input_id,
            tier: ModelTier::Quality,
            strength_db: 100.0,
            output_gain_db: 0.0,
            mode: Mode::Process,
            voice_hold: false,
            lead_samples: DEFAULT_LEAD_SAMPLES,
            target: RenderTarget::WasapiDevice {
                capture_id,
                render_id,
                adapter_id,
            },
            latency_trace: None,
        }
    }
}

/// Live health and peak telemetry polled from the active route.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LiveTelemetry {
    pub output_peak: f32,
    pub clipping: bool,
    pub failed: bool,
    pub permission_denied: bool,
}

/// Active Windows low-latency WASAPI -> DPDFNet -> WASAPI/SHM pipeline.
pub struct LiveEngine {
    _cable_use: Option<CableUse>,
    phase: Arc<AtomicU64>,
    capture_after: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    permission_denied: Arc<AtomicBool>,
    controls: Arc<DspControls>,
    output_gain: Arc<OutputGain>,
    tap: SampleTap,
    capture_thread: Option<JoinHandle<()>>,
    dsp_thread: Option<JoinHandle<()>>,
    render_thread: Option<JoinHandle<()>>,
}

impl LiveEngine {
    pub fn start(cfg: LiveConfig) -> Result<Self, RouteError> {
        let input_dev = find_capture_device(&cfg.input_id).map_err(RouteError::message)?;
        let in_id = input_dev
            .id()
            .map_err(|e| RouteError::message(format!("reading capture ID: {e}")))?;
        validate_source(&EndpointRecord {
            id: in_id.to_string(),
            flow: Flow::Capture,
            cable: cable_for_endpoint(&in_id.1).map_err(RouteError::message)?,
        })
        .map_err(RouteError::message)?;
        let in_supported = input_dev
            .default_input_config()
            .map_err(|e| RouteError::message(format!("opening capture format: {e}")))?;
        let in_config: StreamConfig = in_supported.clone().into();
        if in_config.sample_rate == 0 || in_config.channels == 0 {
            return Err(RouteError::message(
                "capture endpoint reported invalid sample rate or channel count",
            ));
        }

        let (cable_use, render_native_id) = match &cfg.target {
            RenderTarget::WasapiDevice {
                capture_id,
                render_id,
                adapter_id,
            } => {
                if in_id.to_string() == *render_id {
                    return Err(RouteError::message(
                        "capture and render endpoint IDs must be distinct",
                    ));
                }
                let cap_dev = find_capture_device(capture_id).map_err(RouteError::message)?;
                let ren_dev = find_render_device(render_id).map_err(RouteError::message)?;
                let cap_native = cap_dev
                    .id()
                    .map_err(|e| RouteError::message(format!("reading cable capture ID: {e}")))?
                    .1;
                let ren_native = ren_dev
                    .id()
                    .map_err(|e| RouteError::message(format!("reading cable render ID: {e}")))?
                    .1;
                let rec_cap = EndpointRecord {
                    id: capture_id.clone(),
                    flow: Flow::Capture,
                    cable: cable_for_endpoint(&cap_native).map_err(RouteError::message)?,
                };
                let rec_ren = EndpointRecord {
                    id: render_id.clone(),
                    flow: Flow::Render,
                    cable: cable_for_endpoint(&ren_native).map_err(RouteError::message)?,
                };
                validate_pair(&rec_cap, &rec_ren).map_err(RouteError::message)?;
                if rec_cap.cable.as_ref().map(|c| c.adapter_id.as_str()) != Some(adapter_id.as_str())
                {
                    return Err(RouteError::message(
                        "the selected virtual cable changed before route startup",
                    ));
                }
                let _ = ren_dev
                    .default_output_config()
                    .map_err(|e| RouteError::message(format!("opening render format: {e}")))?;
                let lease = CableUse::acquire(adapter_id).map_err(RouteError::message)?;
                (Some(lease), Some(ren_native))
            }
            RenderTarget::ShmBridge { .. } => (None, None),
        };

        let engine = dsp::load_model(cfg.tier).map_err(RouteError::message)?;
        let controls = Arc::new(DspControls::new());
        controls.set_mode(cfg.mode);
        controls.set_strength_db(cfg.strength_db);
        controls.set_voice_hold(cfg.voice_hold);
        let output_gain = Arc::new(OutputGain::new(cfg.output_gain_db));

        let phase = Arc::new(AtomicU64::new(u64::from(cfg.mode == Mode::Mute)));
        let capture_after = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let failed = Arc::new(AtomicBool::new(false));
        let permission_denied = Arc::new(AtomicBool::new(false));

        let capacity = (48_000usize / 4).max(4096);
        let (cap_prod, cap_cons) = HeapRb::<AudioFrame>::new(capacity).split();
        let (dsp_prod, dsp_cons) = HeapRb::<AudioFrame>::new(capacity).split();
        let (tap_writer, tap) = SampleTap::new(LIVE_HISTORY_SAMPLES);

        crate::meter::reset_live_meter();

        let lead = cfg.lead_samples.max((HOP * 3) / 2);
        let render_trace = cfg.latency_trace.as_ref().map(|t| t.sender());
        let render_thread = match (&cfg.target, render_native_id) {
            (RenderTarget::WasapiDevice { .. }, Some(native_id)) => Some(
                wasapi_render::start(
                    native_id,
                    dsp_cons,
                    phase.clone(),
                    stop.clone(),
                    failed.clone(),
                    lead,
                    true,
                    output_gain.clone(),
                    render_trace,
                )
                .map_err(RouteError::message)?,
            ),
            (RenderTarget::ShmBridge { name }, None) => Some(
                shm_bridge::start_bridge_sink(
                    name.clone(),
                    dsp_cons,
                    phase.clone(),
                    stop.clone(),
                    failed.clone(),
                    output_gain.clone(),
                    render_trace,
                )
                .map_err(RouteError::message)?,
            ),
            _ => unreachable!(),
        };

        let wake_sink = render_thread.as_ref().map(|t| t.thread().clone());
        let dsp_trace = cfg.latency_trace.as_ref().map(|t| t.sender());
        let dsp_thread = {
            let phase = phase.clone();
            let stop = stop.clone();
            let failed = failed.clone();
            let controls = controls.clone();
            let gain = Some(output_gain.clone());
            std::thread::Builder::new()
                .name("hushmic-dsp".into())
                .spawn(move || {
                    if let Err(err) = dsp::run_with_options(
                        engine,
                        cap_cons,
                        dsp_prod,
                        phase,
                        stop,
                        failed.clone(),
                        controls,
                        gain,
                        Some(tap_writer),
                        dsp_trace,
                        wake_sink,
                    ) {
                        failed.store(true, Ordering::Release);
                        eprintln!("[hushmic] dsp worker stopped: {err}");
                    }
                })
                .map_err(|e| RouteError::message(format!("starting DSP worker: {e}")))?
        };

        let wake_dsp = Some(dsp_thread.thread().clone());
        let capture_res = capture::start(
            in_id.1,
            in_config,
            in_supported.sample_format(),
            cap_prod,
            CaptureControl {
                phase: phase.clone(),
                capture_after: capture_after.clone(),
                stop: stop.clone(),
                failed: failed.clone(),
                permission_denied: permission_denied.clone(),
            },
            wake_dsp,
        );

        let capture_thread = match capture_res {
            Ok(t) => t,
            Err(err) => {
                stop.store(true, Ordering::Release);
                dsp_thread.thread().unpark();
                if let Some(rt) = &render_thread {
                    rt.thread().unpark();
                }
                let _ = dsp_thread.join();
                if let Some(rt) = render_thread {
                    let _ = rt.join();
                }
                return Err(err);
            }
        };

        super::telemetry::set_live_tap(Some(tap.clone()));
        Ok(Self {
            _cable_use: cable_use,
            phase,
            capture_after,
            stop,
            failed,
            permission_denied,
            controls,
            output_gain,
            tap,
            capture_thread: Some(capture_thread),
            dsp_thread: Some(dsp_thread),
            render_thread,
        })
    }

    pub fn set_mode(&self, mode: Mode) -> Result<(), String> {
        self.controls.set_mode(mode);
        if mode == Mode::Mute {
            super::set_muted(&self.phase, true);
            Ok(())
        } else {
            super::unmute(&self.phase, &self.capture_after)
        }
    }

    pub fn set_strength_db(&self, db: f32) {
        self.controls.set_strength_db(db);
    }

    pub fn set_output_gain_db(&self, db: f32) {
        self.output_gain.set_db(db);
    }

    pub fn set_voice_hold(&self, enabled: bool) {
        self.controls.set_voice_hold(enabled);
    }

    pub fn poll_telemetry(&self) -> LiveTelemetry {
        let meter = self.output_gain.take_meter();
        LiveTelemetry {
            output_peak: meter.peak,
            clipping: meter.clipped,
            failed: self.failed.load(Ordering::Acquire),
            permission_denied: self.permission_denied.load(Ordering::Acquire),
        }
    }

    pub fn sample_tap(&self) -> &SampleTap {
        &self.tap
    }

    pub fn stop(&mut self) {
        super::telemetry::set_live_tap(None);
        self.stop.store(true, Ordering::Release);
        if let Some(t) = &self.dsp_thread {
            t.thread().unpark();
        }
        if let Some(t) = &self.render_thread {
            t.thread().unpark();
        }
        for handle in [
            self.capture_thread.take(),
            self.dsp_thread.take(),
            self.render_thread.take(),
        ]
        .into_iter()
        .flatten()
        {
            let _ = handle.join();
        }
    }
}

impl Drop for LiveEngine {
    fn drop(&mut self) {
        self.stop();
    }
}
