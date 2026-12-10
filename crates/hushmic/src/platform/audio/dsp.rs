//! Bounded, off-callback 48 kHz mono denoiser worker with live meter publishing.

use std::{
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    thread,
    time::Duration,
};

use hushmic_core::{
    output_gain::OutputGain,
    types::{EngineMode, MeterColumn},
};
use hushmic_denoiser::{Denoiser, Mode, HOP, LATENCY_SAMPLES};
use ringbuf::{
    traits::{Consumer, Observer, Producer},
    HeapCons, HeapProd,
};

use super::{
    latency_trace::{TraceKind, TraceSender},
    mmcss::MmcssGuard,
    telemetry::SampleTapWriter,
    AudioFrame,
};

const COLUMN_HOPS: u64 = 5;

/// Model quality tier selected for a live Windows audio route.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ModelTier {
    #[default]
    Quality,
    Light,
}

impl ModelTier {
    pub fn id(self) -> &'static str {
        match self {
            ModelTier::Quality => "dpdfnet8_48khz_hr",
            ModelTier::Light => "dpdfnet2_48khz_hr",
        }
    }
}

/// Controls read by the DSP worker at hop boundaries. Updating them never takes
/// a lock and does not restart the audio route.
pub struct DspControls {
    packed: AtomicU64,
}

impl DspControls {
    const MODE_MASK: u64 = 0b11;
    const VOICE_HOLD: u64 = 1 << 2;
    const STRENGTH_SHIFT: u32 = 32;

    pub fn new() -> Self {
        Self {
            packed: AtomicU64::new((100.0f32.to_bits() as u64) << Self::STRENGTH_SHIFT),
        }
    }

    pub fn set_mode(&self, mode: Mode) {
        let value = match mode {
            Mode::Process => 0,
            Mode::Bypass => 1,
            Mode::Mute => 2,
            _ => 0,
        };
        self.update(|v| (v & !Self::MODE_MASK) | value);
    }

    /// Set the suppression cap in dB (`0` = latency-matched bypass, `100` = maximum).
    pub fn set_strength_db(&self, db: f32) {
        let clamped = if db.is_finite() {
            db.clamp(0.0, 100.0)
        } else {
            100.0
        };
        self.update(|v| (v & 0xffff_ffff) | ((clamped.to_bits() as u64) << Self::STRENGTH_SHIFT));
    }

    pub fn set_voice_hold(&self, enabled: bool) {
        self.update(|v| {
            if enabled {
                v | Self::VOICE_HOLD
            } else {
                v & !Self::VOICE_HOLD
            }
        });
    }

    fn update(&self, f: impl Fn(u64) -> u64) {
        let mut current = self.packed.load(Ordering::Relaxed);
        loop {
            let next = f(current);
            match self.packed.compare_exchange_weak(
                current,
                next,
                Ordering::Release,
                Ordering::Relaxed,
            ) {
                Ok(_) => return,
                Err(actual) => current = actual,
            }
        }
    }

    pub fn read(&self) -> (Mode, f32, bool) {
        let value = self.packed.load(Ordering::Acquire);
        let mode = match value & Self::MODE_MASK {
            1 => Mode::Bypass,
            2 => Mode::Mute,
            _ => Mode::Process,
        };
        let strength = f32::from_bits((value >> Self::STRENGTH_SHIFT) as u32);
        (mode, strength, value & Self::VOICE_HOLD != 0)
    }
}

impl Default for DspControls {
    fn default() -> Self {
        Self::new()
    }
}

/// Load a DPDFNet model using explicitly resolved runtime & model paths.
pub fn load_model_from_paths(model_path: &Path, runtime_dylib: &Path) -> Result<Denoiser, String> {
    if !runtime_dylib.is_file() {
        return Err(format!(
            "Windows CPU ONNX Runtime DLL is missing: {}",
            runtime_dylib.display()
        ));
    }
    hushmic_denoiser::init_runtime(runtime_dylib)
        .map_err(|e| format!("loading ONNX Runtime from {}: {e}", runtime_dylib.display()))?;
    if !model_path.is_file() {
        return Err(format!(
            "denoiser model is missing: {}",
            model_path.display()
        ));
    }
    Denoiser::from_file(model_path)
        .map_err(|e| format!("loading {}: {e}", model_path.display()))
}

/// Load one of the shipped DPDFNet models from the resolved platform paths.
pub fn load_model(tier: ModelTier) -> Result<Denoiser, String> {
    let paths = crate::platform::Paths::resolve();
    let model = paths.model_dir.join(format!("{}.onnx", tier.id()));
    load_model_from_paths(&model, &paths.dylib)
}

#[allow(clippy::too_many_arguments)]
pub fn run_with_options(
    engine: Denoiser,
    input: HeapCons<AudioFrame>,
    output: HeapProd<AudioFrame>,
    phase: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    controls: Arc<DspControls>,
    output_gain: Option<Arc<OutputGain>>,
    telemetry: Option<SampleTapWriter>,
    trace: Option<TraceSender>,
    wake_sink: Option<thread::Thread>,
) -> Result<(), String> {
    run_engine_configured(
        DenoiserProcessor::new(engine),
        input,
        output,
        phase,
        stop,
        failed,
        Some(controls),
        output_gain,
        telemetry,
        trace,
        wake_sink,
    )
}

trait HopProcessor {
    fn reset(&mut self);
    fn apply_controls(&mut self, _controls: &DspControls) {}
    fn process_hop(&mut self, input: &[f32; HOP], output: &mut [f32; HOP]) -> Result<(), String>;
}

struct DenoiserProcessor {
    engine: Denoiser,
    applied: Option<(Mode, u32, bool)>,
}

impl DenoiserProcessor {
    fn new(engine: Denoiser) -> Self {
        Self {
            engine,
            applied: None,
        }
    }
}

impl HopProcessor for DenoiserProcessor {
    fn reset(&mut self) {
        self.engine.reset();
    }

    fn apply_controls(&mut self, controls: &DspControls) {
        let (mode, strength, voice_hold) = controls.read();
        let current = (mode, strength.to_bits(), voice_hold);
        if self.applied != Some(current) {
            self.engine.set_mode(mode);
            self.engine.set_attenuation_limit_db(strength);
            self.engine.set_voice_hold(voice_hold);
            self.applied = Some(current);
        }
    }

    fn process_hop(&mut self, input: &[f32; HOP], output: &mut [f32; HOP]) -> Result<(), String> {
        self.engine
            .process_hop(input, output)
            .map_err(|e| format!("ONNX inference failed: {e}"))
    }
}

struct MeterFold {
    col_index: u64,
    hops: u64,
    in_peak: f32,
    out_peak: f32,
    in_ms_sum: f32,
    out_ms_sum: f32,
    mode: EngineMode,
}

impl Default for MeterFold {
    fn default() -> Self {
        Self {
            col_index: 0,
            hops: 0,
            in_peak: 0.0,
            out_peak: 0.0,
            in_ms_sum: 0.0,
            out_ms_sum: 0.0,
            mode: EngineMode::Filtering,
        }
    }
}

impl MeterFold {
    fn reset_group(&mut self, col_index: u64) {
        self.col_index = col_index;
        self.hops = 0;
        self.in_peak = 0.0;
        self.out_peak = 0.0;
        self.in_ms_sum = 0.0;
        self.out_ms_sum = 0.0;
    }

    fn push(&mut self, hop_seq: u64, raw: &[f32; HOP], out: &[f32; HOP], gain: f32, mode: EngineMode) {
        let col = hop_seq / COLUMN_HOPS;
        if self.hops > 0 && self.col_index != col {
            self.flush(true);
            self.reset_group(col);
        } else if self.hops == 0 {
            self.col_index = col;
        }
        let mut in_pk = 0.0f32;
        let mut in_sq = 0.0f32;
        for &s in raw {
            let v = if s.is_finite() { s } else { 0.0 };
            in_pk = in_pk.max(v.abs());
            in_sq += v * v;
        }
        let mut out_pk = 0.0f32;
        let mut out_sq = 0.0f32;
        for &s in out {
            let v = if s.is_finite() { (s * gain).clamp(-1.0, 1.0) } else { 0.0 };
            out_pk = out_pk.max(v.abs());
            out_sq += v * v;
        }
        let inv = 1.0 / HOP as f32;
        self.in_peak = self.in_peak.max(in_pk);
        self.out_peak = self.out_peak.max(out_pk);
        self.in_ms_sum += in_sq * inv;
        self.out_ms_sum += out_sq * inv;
        self.mode = mode;
        self.hops += 1;
        if self.hops == COLUMN_HOPS {
            self.flush(true);
            self.reset_group(col + 1);
        }
    }

    fn flush(&self, complete: bool) {
        if self.hops == 0 {
            return;
        }
        let n = self.hops as f32;
        crate::meter::publish_column(MeterColumn {
            index: self.col_index,
            input_peak: self.in_peak,
            output_peak: self.out_peak,
            input_rms: (self.in_ms_sum / n).sqrt(),
            output_rms: (self.out_ms_sum / n).sqrt(),
            mode: self.mode,
            complete,
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn run_engine_configured<E: HopProcessor>(
    mut engine: E,
    mut input: HeapCons<AudioFrame>,
    mut output: HeapProd<AudioFrame>,
    phase: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    controls: Option<Arc<DspControls>>,
    output_gain: Option<Arc<OutputGain>>,
    mut telemetry: Option<SampleTapWriter>,
    mut trace: Option<TraceSender>,
    wake_sink: Option<thread::Thread>,
) -> Result<(), String> {
    let _mmcss = MmcssGuard::pro_audio();
    let mut current_phase = phase.load(Ordering::Acquire);
    let mut hop_in = [0.0f32; HOP];
    let mut hop_out = [0.0f32; HOP];
    let mut fill = 0usize;
    let mut hop_seq = 0u64;
    let mut raw_hop = [0.0f32; HOP];
    let mut raw_delay = vec![0.0f32; LATENCY_SAMPLES];
    let mut raw_delay_at = 0usize;
    let mut meter = MeterFold::default();
    engine.reset();
    if let Some(tap) = telemetry.as_mut() {
        tap.reset(current_phase);
    }

    while !stop.load(Ordering::Acquire) {
        if failed.load(Ordering::Acquire) {
            engine.reset();
            return Err("audio route already failed; denoiser worker stopped".into());
        }

        let observed_phase = phase.load(Ordering::Acquire);
        if observed_phase != current_phase {
            engine.reset();
            current_phase = observed_phase;
            fill = 0;
            raw_delay.fill(0.0);
            raw_delay_at = 0;
            if let Some(tap) = telemetry.as_mut() {
                tap.reset(current_phase);
            }
        }

        if current_phase & 1 != 0 {
            while input.try_pop().is_some() {}
            thread::park_timeout(Duration::from_millis(10));
            continue;
        }

        let Some(frame) = input.try_pop() else {
            thread::park_timeout(Duration::from_millis(10));
            continue;
        };

        let latest_phase = phase.load(Ordering::Acquire);
        if latest_phase != current_phase {
            engine.reset();
            current_phase = latest_phase;
            fill = 0;
            raw_delay.fill(0.0);
            raw_delay_at = 0;
            if let Some(tap) = telemetry.as_mut() {
                tap.reset(current_phase);
            }
            continue;
        }
        if frame.phase != current_phase {
            continue;
        }

        hop_in[fill] = frame.sample;
        raw_hop[fill] = frame.sample;
        fill += 1;
        if fill != HOP {
            continue;
        }

        if phase.load(Ordering::Acquire) != current_phase {
            engine.reset();
            current_phase = phase.load(Ordering::Acquire);
            fill = 0;
            raw_delay.fill(0.0);
            raw_delay_at = 0;
            if let Some(tap) = telemetry.as_mut() {
                tap.reset(current_phase);
            }
            continue;
        }

        if let Some(controls) = controls.as_ref() {
            engine.apply_controls(controls);
        }

        let pop_done_qpc = trace.as_ref().map_or(0, TraceSender::now_100ns);
        let capture_q_after_pop = input.occupied_len() as i64;
        if let Err(error) = engine.process_hop(&hop_in, &mut hop_out) {
            failed.store(true, Ordering::Release);
            engine.reset();
            return Err(error);
        }
        let infer_done_qpc = trace.as_ref().map_or(0, TraceSender::now_100ns);
        fill = 0;

        if phase.load(Ordering::Acquire) != current_phase {
            engine.reset();
            current_phase = phase.load(Ordering::Acquire);
            raw_delay.fill(0.0);
            raw_delay_at = 0;
            if let Some(tap) = telemetry.as_mut() {
                tap.reset(current_phase);
            }
            continue;
        }

        let engine_mode = match controls.as_ref().map(|c| c.read()) {
            _ if current_phase & 1 != 0 => EngineMode::Muted,
            Some((Mode::Mute, _, _)) => EngineMode::Muted,
            Some((Mode::Bypass, _, _)) => EngineMode::Bypass,
            Some((_, db, _)) if db <= 0.0 => EngineMode::Bypass,
            _ => EngineMode::Filtering,
        };
        let gain_mult = output_gain.as_ref().map_or(1.0, |g| g.multiplier());
        meter.push(hop_seq, &raw_hop, &hop_out, gain_mult, engine_mode);

        for (index, &sample) in hop_out.iter().enumerate() {
            let raw = raw_hop[index];
            let aligned_raw = raw_delay[raw_delay_at];
            raw_delay[raw_delay_at] = raw;
            raw_delay_at = (raw_delay_at + 1) % LATENCY_SAMPLES;
            if let Some(tap) = telemetry.as_mut() {
                tap.push_pair(aligned_raw, sample);
            }
            if output
                .try_push(AudioFrame {
                    sample,
                    phase: current_phase,
                })
                .is_err()
            {
                failed.store(true, Ordering::Release);
                engine.reset();
                return Err("denoiser output queue overflow; route failed closed".into());
            }
        }
        if let Some(sender) = trace.as_mut() {
            let infer_us = (infer_done_qpc.saturating_sub(pop_done_qpc) / 10) as i64;
            let output_q_after_push = output.occupied_len() as i64;
            sender.record(
                TraceKind::Dsp,
                hop_seq,
                pop_done_qpc,
                infer_done_qpc,
                infer_us,
                capture_q_after_pop,
                output_q_after_push,
                0,
                0,
            );
        }
        hop_seq += 1;
        if let Some(sink) = &wake_sink {
            sink.unpark();
        }
    }

    meter.flush(false);
    engine.reset();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ringbuf::{
        traits::{Observer, Split},
        HeapRb,
    };
    use std::sync::atomic::AtomicUsize;

    struct EchoProcessor(Arc<AtomicUsize>);

    impl HopProcessor for EchoProcessor {
        fn reset(&mut self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }

        fn process_hop(
            &mut self,
            input: &[f32; HOP],
            output: &mut [f32; HOP],
        ) -> Result<(), String> {
            output.copy_from_slice(input);
            Ok(())
        }
    }

    #[test]
    fn dsp_controls_round_trip_lock_free() {
        let ctl = DspControls::new();
        assert_eq!(ctl.read(), (Mode::Process, 100.0, false));
        ctl.set_mode(Mode::Bypass);
        ctl.set_strength_db(12.0);
        ctl.set_voice_hold(true);
        assert_eq!(ctl.read(), (Mode::Bypass, 12.0, true));
        ctl.set_strength_db(f32::NAN);
        assert_eq!(ctl.read(), (Mode::Bypass, 100.0, true));
    }

    #[test]
    fn mute_and_unmute_edges_flush_partial_hops_and_tag_only_current_audio() {
        let (mut source, input) = HeapRb::<AudioFrame>::new(HOP * 4).split();
        let (output, mut sink) = HeapRb::<AudioFrame>::new(HOP * 4).split();
        let phase = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let failed = Arc::new(AtomicBool::new(false));
        let resets = Arc::new(AtomicUsize::new(0));

        for _ in 0..HOP - 1 {
            source
                .try_push(AudioFrame {
                    sample: 0.75,
                    phase: 0,
                })
                .unwrap();
        }
        let worker_stop = stop.clone();
        let worker_phase = phase.clone();
        let worker_failed = failed.clone();
        let worker_resets = resets.clone();
        let worker = thread::spawn(move || {
            run_engine_configured(
                EchoProcessor(worker_resets),
                input,
                output,
                worker_phase,
                worker_stop,
                worker_failed,
                None,
                None,
                None,
                None,
                None,
            )
        });

        wait_for(|| source.is_empty());
        phase.store(1, Ordering::Release);
        wait_for(|| resets.load(Ordering::Relaxed) >= 2);
        phase.store(2, Ordering::Release);
        wait_for(|| resets.load(Ordering::Relaxed) >= 3);

        for _ in 0..HOP {
            source
                .try_push(AudioFrame {
                    sample: 0.25,
                    phase: 2,
                })
                .unwrap();
        }
        wait_for(|| !sink.is_empty());
        stop.store(true, Ordering::Release);
        worker.join().unwrap().unwrap();
        assert!(!failed.load(Ordering::Acquire));

        let rendered: Vec<_> = sink.pop_iter().collect();
        assert_eq!(rendered.len(), HOP);
        assert!(rendered.iter().all(|frame| frame.phase == 2));
        assert!(rendered
            .iter()
            .all(|frame| (frame.sample - 0.25).abs() < 1e-6));
    }

    fn wait_for(mut condition: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !condition() {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for worker"
            );
            thread::sleep(Duration::from_millis(1));
        }
    }
}
