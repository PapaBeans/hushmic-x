//! Stateful sample-rate conversion for the independently clocked WASAPI
//! capture and render endpoints. Construction is off the audio callbacks.

use std::f64::consts::PI;

use hushmic_denoiser::SAMPLE_RATE;
use ringbuf::{traits::Consumer, HeapCons};

use super::AudioFrame;

const TAPS: usize = 32;
const HALF: usize = TAPS / 2;
const PHASES: usize = 1024;
const CUTOFF_MARGIN: f64 = 0.94;

/// Converts one capture sample at a time to the denoiser's 48 kHz clock.
///
/// For non-48 kHz input this uses a 32-tap Blackman-windowed sinc. It emits
/// only after the right half of the filter is available, so it adds at most
/// 16 input samples of lookahead. The 48 kHz path is bit-exact and has no
/// filter delay. `push` does not allocate; `emit` is called zero or more
/// times for each input sample.
pub struct CaptureResampler {
    input_rate: u32,
    step: f64,
    input_index: i64,
    next_output_position: f64,
    samples: [f32; TAPS],
    coefficients: Vec<[f32; TAPS]>,
}

impl CaptureResampler {
    pub fn new(input_rate: u32) -> Result<Self, String> {
        if input_rate == 0 {
            return Err("capture sample rate must be greater than zero".into());
        }
        let step = input_rate as f64 / SAMPLE_RATE as f64;
        let cutoff = (SAMPLE_RATE as f64 / input_rate as f64).min(1.0) * CUTOFF_MARGIN;
        let coefficients = if input_rate == SAMPLE_RATE {
            Vec::new()
        } else {
            coefficient_table(cutoff)
        };
        Ok(Self {
            input_rate,
            step,
            input_index: -1,
            next_output_position: 0.0,
            samples: [0.0; TAPS],
            coefficients,
        })
    }

    /// Start a new capture generation without retaining samples from the
    /// previous one. The sample-rate ratio and precomputed filter are kept.
    pub fn reset(&mut self) {
        self.input_index = -1;
        self.next_output_position = 0.0;
        self.samples.fill(0.0);
    }

    /// Feed a normalized mono sample; emits zero or more 48 kHz samples.
    pub fn push(&mut self, sample: f32, mut emit: impl FnMut(f32)) {
        if self.input_rate == SAMPLE_RATE {
            emit(sample);
            return;
        }

        self.input_index += 1;
        let index = self.input_index as usize;
        self.samples[index % TAPS] = sample;

        while self.next_output_position + HALF as f64 <= self.input_index as f64 {
            let base = self.next_output_position.floor() as i64;
            let fraction = self.next_output_position - base as f64;
            let phase = ((fraction * PHASES as f64).round() as usize).min(PHASES - 1);
            let coeffs = &self.coefficients[phase];
            let mut value = 0.0f64;
            for (tap, &coefficient) in coeffs.iter().enumerate() {
                let source_index = base + tap as i64 - (HALF as i64 - 1);
                if source_index >= 0 && source_index <= self.input_index {
                    let slot = source_index as usize % TAPS;
                    value += self.samples[slot] as f64 * coefficient as f64;
                }
            }
            emit(value as f32);
            self.next_output_position += self.step;
        }
    }
}

fn coefficient_table(cutoff: f64) -> Vec<[f32; TAPS]> {
    (0..PHASES)
        .map(|phase| {
            let fraction = phase as f64 / PHASES as f64;
            let mut row = [0.0f32; TAPS];
            let mut sum = 0.0f64;
            for (tap, coefficient) in row.iter_mut().enumerate() {
                let offset = tap as f64 - (HALF as f64 - 1.0) - fraction;
                let x = cutoff * offset;
                let sinc = if x.abs() < 1e-12 {
                    1.0
                } else {
                    (PI * x).sin() / (PI * x)
                };
                let window = 0.42 - 0.5 * (2.0 * PI * tap as f64 / (TAPS - 1) as f64).cos()
                    + 0.08 * (4.0 * PI * tap as f64 / (TAPS - 1) as f64).cos();
                let value = cutoff * sinc * window;
                *coefficient = value as f32;
                sum += value;
            }
            if sum != 0.0 {
                for coefficient in &mut row {
                    *coefficient = (*coefficient as f64 / sum) as f32;
                }
            }
            row
        })
        .collect()
}

/// Converts the 48 kHz DSP queue to the render endpoint's clock. It also
/// tracks the output timeline independently from queue availability: a late
/// frame is discarded once its output position has already been filled with
/// silence, so an underrun cannot replay stale audio later.
pub struct RenderClock {
    output_rate: u32,
    nominal_step: f64,
    step: f64,
    expected_position: f64,
    next_index: u64,
    samples: [f32; TAPS],
    sample_indices: [i64; TAPS],
    coefficients: Vec<[f32; TAPS]>,
    smoothed_fill: f64,
    trim_ppm: f64,
}

impl RenderClock {
    pub fn new(output_rate: u32, target_fill: usize) -> Result<Self, String> {
        if output_rate == 0 {
            return Err("render sample rate must be greater than zero".into());
        }
        let nominal_step = SAMPLE_RATE as f64 / output_rate as f64;
        let cutoff = (output_rate as f64 / SAMPLE_RATE as f64).min(1.0) * CUTOFF_MARGIN;
        Ok(Self {
            output_rate,
            nominal_step,
            step: nominal_step,
            expected_position: 0.0,
            next_index: 0,
            samples: [0.0; TAPS],
            sample_indices: [-1; TAPS],
            coefficients: if output_rate == SAMPLE_RATE {
                Vec::new()
            } else {
                coefficient_table(cutoff)
            },
            smoothed_fill: target_fill as f64,
            trim_ppm: 0.0,
        })
    }

    pub fn reset(&mut self, target_fill: usize) {
        self.expected_position = 0.0;
        self.next_index = 0;
        self.samples.fill(0.0);
        self.sample_indices.fill(-1);
        self.smoothed_fill = target_fill as f64;
        self.trim_ppm = 0.0;
        self.step = self.nominal_step;
    }

    /// Correct small independent-device clock differences from output-queue
    /// occupancy. Correction is bounded to +/-0.1%.
    pub fn observe_fill(&mut self, available: usize, target_fill: usize) {
        self.smoothed_fill = self.smoothed_fill * 0.9 + available as f64 * 0.1;
        let error = self.smoothed_fill - target_fill as f64;
        self.trim_ppm = (error * 0.5).clamp(-1_000.0, 1_000.0);
        self.step = self.nominal_step * (1.0 + self.trim_ppm / 1_000_000.0);
    }

    pub fn trim_ppm(&self) -> f64 {
        self.trim_ppm
    }

    pub fn lookahead(&self) -> usize {
        if self.output_rate == SAMPLE_RATE {
            0
        } else {
            HALF
        }
    }

    pub fn step(&self) -> f64 {
        self.step
    }

    /// Produce one output-device frame. `None` means this output slot is
    /// intentionally silent (startup or an underrun).
    pub fn next_sample(&mut self, input: &mut HeapCons<AudioFrame>, phase: u64) -> Option<f32> {
        if phase & 1 != 0 {
            return None;
        }

        let base = self.expected_position.floor() as i64;
        let fraction = self.expected_position - base as f64;
        let max_needed = if self.output_rate == SAMPLE_RATE {
            base + i64::from(fraction > 1e-12)
        } else {
            base + HALF as i64
        };
        while self.next_index as i64 <= max_needed {
            let Some(frame) = pop_current_phase(input, phase) else {
                self.expected_position += self.step;
                return None;
            };
            let index = self.next_index as i64;
            let slot = index as usize % TAPS;
            self.samples[slot] = frame.sample;
            self.sample_indices[slot] = index;
            self.next_index = self.next_index.wrapping_add(1);
        }

        let value = if self.output_rate == SAMPLE_RATE {
            let left = self.sample_at(base)? as f64;
            if fraction <= 1e-12 {
                left
            } else {
                let right = self.sample_at(base + 1)? as f64;
                left + (right - left) * fraction
            }
        } else {
            let phase_idx = ((fraction * PHASES as f64).round() as usize).min(PHASES - 1);
            let coeffs = &self.coefficients[phase_idx];
            let mut sum = 0.0f64;
            for (tap, &coefficient) in coeffs.iter().enumerate() {
                let source_index = base + tap as i64 - (HALF as i64 - 1);
                if source_index >= 0 {
                    sum += self.sample_at(source_index)? as f64 * coefficient as f64;
                }
            }
            sum
        };
        self.expected_position += self.step;
        Some(value as f32)
    }

    fn sample_at(&self, index: i64) -> Option<f32> {
        if index < 0 {
            return Some(0.0);
        }
        let slot = index as usize % TAPS;
        (self.sample_indices[slot] == index).then_some(self.samples[slot])
    }
}

fn pop_current_phase(input: &mut HeapCons<AudioFrame>, phase: u64) -> Option<AudioFrame> {
    while let Some(frame) = input.try_pop() {
        if frame.phase == phase {
            return Some(frame);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use ringbuf::traits::Producer;

    #[test]
    fn rate_48khz_path_is_bit_exact_and_reset_has_no_old_audio() {
        let mut resampler = CaptureResampler::new(48_000).unwrap();
        let input = [0.0, 0.125, -0.5, 0.999];
        let mut output = Vec::new();
        for sample in input {
            resampler.push(sample, |value| output.push(value));
        }
        assert_eq!(output, input);
        resampler.reset();
        output.clear();
        for _ in 0..input.len() {
            resampler.push(0.0, |value| output.push(value));
        }
        assert!(output.iter().all(|&value| value == 0.0));
    }

    #[test]
    fn rate_44100hz_input_produces_48000hz_output_with_bounded_filter_delay() {
        let mut resampler = CaptureResampler::new(44_100).unwrap();
        let mut count = 0usize;
        for _ in 0..44_100 {
            resampler.push(0.1, |_| count += 1);
        }
        assert!((47_982..=48_001).contains(&count), "output count: {count}");
    }

    #[test]
    fn downsampling_rejects_frequencies_above_the_output_nyquist() {
        let mut resampler = CaptureResampler::new(96_000).unwrap();
        let mut output = Vec::new();
        for index in 0..96_000 {
            let sample = (2.0 * PI * 30_000.0 * index as f64 / 96_000.0).sin() as f32;
            resampler.push(sample, |value| output.push(value));
        }
        let tail = &output[128..];
        let rms =
            (tail.iter().map(|v| (*v as f64).powi(2)).sum::<f64>() / tail.len() as f64).sqrt();
        assert!(rms < 0.01, "out-of-band alias RMS is {rms}");
    }

    #[test]
    fn zero_capture_rate_is_rejected() {
        assert!(CaptureResampler::new(0).is_err());
    }

    #[test]
    fn render_rate_correction_follows_queue_occupancy() {
        let mut clock = RenderClock::new(44_100, 960).unwrap();
        let nominal = clock.step();
        clock.observe_fill(1_440, 960);
        assert!(clock.trim_ppm() > 0.0);
        assert!(clock.step() > nominal);
        clock.observe_fill(480, 960);
        assert!(clock.trim_ppm() < 0.0);
        assert!(clock.step() < nominal);
    }

    #[test]
    fn live_trim_interpolates_fractional_positions_but_exact_rate_stays_identical() {
        use ringbuf::{traits::Split, HeapRb};

        let (mut source, mut sink) = HeapRb::<AudioFrame>::new(64).split();
        for index in 0..32 {
            source
                .try_push(AudioFrame {
                    sample: index as f32,
                    phase: 0,
                })
                .unwrap();
        }
        let mut clock = RenderClock::new(48_000, 8).unwrap();
        assert_eq!(clock.next_sample(&mut sink, 0), Some(0.0));
        clock.observe_fill(9, 8);
        assert!(clock.step() > 1.0);
        let expected = clock.step();
        let actual = clock.next_sample(&mut sink, 0).unwrap();
        assert!(
            (actual - expected as f32).abs() < 1e-5,
            "got {actual}, expected {expected}"
        );
    }

    #[test]
    fn render_trim_converges_to_zero_when_queue_returns_to_target() {
        let mut clock = RenderClock::new(48_000, 480).unwrap();
        for _ in 0..40 {
            clock.observe_fill(700, 480);
        }
        assert!(clock.trim_ppm() > 0.0);
        for _ in 0..80 {
            clock.observe_fill(480, 480);
        }
        assert!(
            clock.trim_ppm().abs() < 1.0,
            "trim={} ppm",
            clock.trim_ppm()
        );
    }

    #[test]
    fn independent_clock_drift_keeps_the_queue_bounded_in_both_directions() {
        use ringbuf::{
            traits::{Observer, Split},
            HeapRb,
        };

        const QUANTUM: usize = 480;
        const TARGET: usize = 3 * QUANTUM;
        const SCALE: i64 = 1_000_000;
        let frame = AudioFrame {
            sample: 0.25,
            phase: 0,
        };

        for drift_ppm in [-150, 150] {
            let (mut source, mut sink) = HeapRb::new(4_800).split();
            for _ in 0..TARGET - QUANTUM {
                source.try_push(frame).unwrap();
            }
            let mut clock = RenderClock::new(48_000, TARGET).unwrap();
            let capture_per_quantum = QUANTUM as i64 * (SCALE + drift_ppm);
            let mut previous = 0;
            for callback in 1..=12_000 {
                let capture_frames = callback * capture_per_quantum / SCALE;
                for _ in previous..capture_frames {
                    source.try_push(frame).unwrap();
                }
                previous = capture_frames;

                let fill = sink.occupied_len();
                assert!(
                    (QUANTUM..=2 * TARGET).contains(&fill),
                    "unexpected fill {fill}"
                );
                clock.observe_fill(fill, TARGET);
                for _ in 0..QUANTUM {
                    assert_eq!(clock.next_sample(&mut sink, 0), Some(0.25));
                }
            }
            assert!((clock.trim_ppm() - drift_ppm as f64).abs() < 15.0);
        }
    }

    #[test]
    fn render_underrun_discards_late_frames_instead_of_replaying_them() {
        use ringbuf::{traits::Split, HeapRb};

        let phase = 0;
        let (mut source, mut sink) = HeapRb::<AudioFrame>::new(64).split();
        let mut clock = RenderClock::new(48_000, 16).unwrap();
        for index in 0..5 {
            source
                .try_push(AudioFrame {
                    sample: index as f32,
                    phase,
                })
                .unwrap();
        }
        for expected in 0..5 {
            assert_eq!(clock.next_sample(&mut sink, phase), Some(expected as f32));
        }
        for _ in 0..5 {
            assert_eq!(clock.next_sample(&mut sink, phase), None);
        }
        for index in 5..20 {
            source
                .try_push(AudioFrame {
                    sample: index as f32,
                    phase,
                })
                .unwrap();
        }
        assert_eq!(clock.next_sample(&mut sink, phase), Some(10.0));
        assert_eq!(clock.next_sample(&mut sink, phase), Some(11.0));
    }

    #[test]
    fn render_resamples_48khz_to_44100_without_clock_drift() {
        use ringbuf::{traits::Split, HeapRb};

        let (mut source, mut sink) = HeapRb::<AudioFrame>::new(60_000).split();
        for index in 0..48_000 {
            source
                .try_push(AudioFrame {
                    sample: (2.0 * PI * 1_000.0 * index as f64 / 48_000.0).sin() as f32,
                    phase: 0,
                })
                .unwrap();
        }
        let mut clock = RenderClock::new(44_100, 0).unwrap();
        let mut output = Vec::with_capacity(44_100);
        while let Some(sample) = clock.next_sample(&mut sink, 0) {
            output.push(sample);
        }
        assert!(
            output.len() >= 44_080 && output.len() <= 44_101,
            "output count: {}",
            output.len()
        );
        assert!(output.iter().all(|sample| sample.is_finite()));
    }
}
