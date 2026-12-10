//! Live, callback-safe gain applied to the mono signal before encoding.

use std::sync::atomic::{AtomicU32, Ordering};

pub const MAX_OUTPUT_GAIN_DB: f32 = 24.0;

const RAMP_SECONDS: f32 = 0.010;

/// Clamp finite gain values to `0.0..=MAX_OUTPUT_GAIN_DB`, resetting non-finite input to unity.
pub fn normalize_output_gain_db(db: f32) -> f32 {
    if db.is_finite() {
        db.clamp(0.0, MAX_OUTPUT_GAIN_DB)
    } else {
        0.0
    }
}

/// Convert a clamped decibel gain to a linear amplitude multiplier.
pub fn db_to_linear(db: f32) -> f32 {
    10.0f32.powf(normalize_output_gain_db(db) / 20.0)
}

/// Lock-free atomic gain control and peak meter shared between the UI/controller and audio thread.
pub struct OutputGain {
    multiplier_bits: AtomicU32,
    peak_bits: AtomicU32,
}

impl OutputGain {
    /// Construct a gain control initialized to `db` dB.
    pub fn new(db: f32) -> Self {
        Self {
            multiplier_bits: AtomicU32::new(db_to_linear(db).to_bits()),
            peak_bits: AtomicU32::new(0.0f32.to_bits()),
        }
    }

    /// Update the target output gain in decibels (`0.0..=MAX_OUTPUT_GAIN_DB`).
    pub fn set_db(&self, db: f32) {
        self.multiplier_bits
            .store(db_to_linear(db).to_bits(), Ordering::Relaxed);
    }

    /// Consume and reset the accumulated peak amplitude since the last meter poll.
    pub fn take_meter(&self) -> OutputMeter {
        // Positive finite float bit patterns sort in the same order as their
        // numeric values. The peak itself therefore carries the clip flag too.
        let peak = f32::from_bits(self.peak_bits.swap(0, Ordering::AcqRel));
        OutputMeter {
            peak,
            clipped: peak > 1.0,
        }
    }

    /// Current linear amplitude multiplier.
    pub fn multiplier(&self) -> f32 {
        f32::from_bits(self.multiplier_bits.load(Ordering::Relaxed))
    }

    /// Record a rendered buffer's peak amplitude atomically.
    pub fn publish_peak(&self, peak: f32) {
        if peak.is_finite() && peak >= 0.0 {
            self.peak_bits.fetch_max(peak.to_bits(), Ordering::Relaxed);
        }
    }
}

/// Output peak telemetry since the previous poll.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OutputMeter {
    pub peak: f32,
    pub clipped: bool,
}

/// Per-render-callback state. It owns no allocations and performs no locking.
pub struct RenderGain {
    current_gain: f32,
    target_gain: f32,
    step: f32,
    remaining: u32,
    ramp_samples: u32,
    peak: f32,
}

impl RenderGain {
    /// Create render-thread gain smoothing state for `rate` Hz playback/processing.
    pub fn new(output: &OutputGain, rate: u32) -> Self {
        let gain = output.multiplier();
        Self {
            current_gain: gain,
            target_gain: gain,
            step: 0.0,
            remaining: 0,
            ramp_samples: ((rate as f32 * RAMP_SECONDS).round() as u32).max(1),
            peak: 0.0,
        }
    }

    /// Snapshot any updated target multiplier and initialize a 10 ms linear ramp if changed.
    pub fn begin_buffer(&mut self, output: &OutputGain) {
        self.peak = 0.0;
        let target = output.multiplier();
        if target.to_bits() != self.target_gain.to_bits() {
            self.target_gain = target;
            self.remaining = self.ramp_samples;
            self.step = (self.target_gain - self.current_gain) / self.remaining as f32;
        }
    }

    /// Apply gain and retain the pre-quantization sample for peak metering.
    /// The encoder remains responsible for clamping and integer conversion.
    pub fn apply(&mut self, sample: f32) -> f32 {
        if self.remaining != 0 {
            // Advance before applying so the last ramped sample reaches the
            // target exactly, without an extra discontinuity at the boundary.
            self.current_gain += self.step;
            self.remaining -= 1;
            if self.remaining == 0 {
                self.current_gain = self.target_gain;
            }
        }
        let result = if self.current_gain == 1.0 {
            // Keep unity bit-exact, including signed zero.
            sample
        } else {
            finite_or_zero(sample * self.current_gain)
        };

        if result.is_finite() {
            self.peak = self.peak.max(result.abs());
        }
        result
    }

    /// Publish this buffer's observed peak to `output`.
    pub fn end_buffer(&mut self, output: &OutputGain) {
        output.publish_peak(self.peak);
    }

    /// Convenience helper for hop/block DSP loops: begins buffer, scales `samples` in place,
    /// and publishes the resulting peak to `output`.
    pub fn apply_slice(&mut self, output: &OutputGain, samples: &mut [f32]) {
        self.begin_buffer(output);
        for sample in samples.iter_mut() {
            *sample = self.apply(*sample);
        }
        self.end_buffer(output);
    }
}

fn finite_or_zero(value: f32) -> f32 {
    if value.is_finite() {
        value
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gain_ratio_matches_db_conversion() {
        let control = OutputGain::new(6.0);
        let mut render = RenderGain::new(&control, 48_000);
        render.begin_buffer(&control);
        for _ in 0..480 {
            render.apply(0.0);
        }
        let gained = render.apply(0.25);
        assert!((gained / 0.25 - 1.995_262_3).abs() < 0.0001);
    }

    #[test]
    fn reports_peak_and_clipping_together() {
        let control = OutputGain::new(24.0);
        let mut render = RenderGain::new(&control, 48_000);
        render.begin_buffer(&control);
        render.apply(0.2);
        render.end_buffer(&control);
        let meter = control.take_meter();
        assert!(meter.clipped);
        assert!(meter.peak > 1.0);
        assert_eq!(control.take_meter().peak, 0.0);
    }

    #[test]
    fn live_change_ramps_and_recovers_unity() {
        let control = OutputGain::new(0.0);
        let mut render = RenderGain::new(&control, 1_000);
        control.set_db(24.0);
        render.begin_buffer(&control);
        let first = render.apply(1.0);
        assert!(first > 1.0 && first < db_to_linear(24.0));
        for _ in 1..10 {
            render.apply(1.0);
        }
        assert_eq!(render.apply(1.0), db_to_linear(24.0));

        control.set_db(0.0);
        render.begin_buffer(&control);
        for _ in 0..10 {
            render.apply(1.0);
        }
        let legacy_sample = f32::from_bits(0x3eaaaaab);
        assert_eq!(render.apply(legacy_sample).to_bits(), legacy_sample.to_bits());
    }

    #[test]
    fn unity_preserves_samples_and_boost_sanitizes_nonfinite() {
        let unity = OutputGain::new(f32::NAN);
        let mut render = RenderGain::new(&unity, 48_000);
        render.begin_buffer(&unity);
        let sample = f32::from_bits(0x80000000);
        assert_eq!(render.apply(sample).to_bits(), sample.to_bits());

        let boosted = OutputGain::new(1.0);
        let mut render = RenderGain::new(&boosted, 48_000);
        render.begin_buffer(&boosted);
        assert_eq!(render.apply(f32::INFINITY), 0.0);
    }

    #[test]
    fn gain_limits_and_nonfinite_values_normalize_to_unity() {
        assert_eq!(normalize_output_gain_db(-4.0), 0.0);
        assert_eq!(normalize_output_gain_db(100.0), MAX_OUTPUT_GAIN_DB);
        assert_eq!(normalize_output_gain_db(f32::INFINITY), 0.0);
    }

    #[test]
    fn apply_slice_scales_samples_and_publishes_peak() {
        let control = OutputGain::new(6.0);
        let mut render = RenderGain::new(&control, 1_000);
        let mut buf = [0.6f32; 16];
        render.apply_slice(&control, &mut buf);
        let meter = control.take_meter();
        assert!(meter.clipped);
        assert!(meter.peak > 1.0);
        assert!((buf[15] / 0.6 - 1.995_262_3).abs() < 0.001);
    }
}
