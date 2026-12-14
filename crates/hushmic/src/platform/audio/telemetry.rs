//! Live filtering runs independently of the optional Mic Check recording.

use hushmic_denoiser::{HOP, LATENCY_SAMPLES};

use std::sync::{
    atomic::{fence, AtomicBool, AtomicU64, Ordering},
    Arc, Mutex, OnceLock,
};

// The UI owns the ten-second rolling take. This ring bridges its 25 ms
// polling interval and occasional scheduling delays while the page is open.
const TRANSFER_SAMPLES: usize = 48_000 * 2;
const SNAPSHOT_ATTEMPTS: usize = 2;

#[derive(Default)]
struct LiveTapInner {
    active: AtomicBool,
    slot: Mutex<Option<Recording>>,
}

/// One per engine. No audio storage is attached until a visible page listens.
#[derive(Clone, Default)]
pub struct LiveTap(Arc<LiveTapInner>);

struct Recording {
    writer: SampleTapWriter,
    delay: Box<[f32]>,
    position: usize,
    skip: usize,
}

pub(crate) struct Subscription {
    source: LiveTap,
    pub(crate) samples: SampleTap,
}

impl LiveTap {
    #[cfg(test)]
    pub(crate) fn recording(&self) -> bool {
        self.0.slot.lock().unwrap().is_some()
    }

    pub(crate) fn subscribe(&self) -> Subscription {
        let (writer, samples) = SampleTap::new(TRANSFER_SAMPLES);
        let recording = Recording {
            writer,
            delay: vec![0.0; LATENCY_SAMPLES].into_boxed_slice(),
            position: 0,
            // Discard the in-flight hop and output from before the page opened.
            skip: LATENCY_SAMPLES + HOP,
        };
        let previous = {
            let mut slot = self.0.slot.lock().unwrap_or_else(|e| e.into_inner());
            self.0.active.store(true, Ordering::Release);
            slot.replace(recording)
        };
        drop(previous);
        Subscription {
            source: self.clone(),
            samples,
        }
    }

    pub(crate) fn reset(&self, generation: u64) {
        if !self.0.active.load(Ordering::Relaxed) {
            return;
        }
        if let Ok(mut slot) = self.0.slot.try_lock() {
            if let Some(rec) = slot.as_mut() {
                rec.writer.reset(generation);
                rec.delay.fill(0.0);
                rec.position = 0;
                rec.skip = LATENCY_SAMPLES;
            }
        }
    }

    /// Never block or allocate on the DSP thread. Only subscription changes
    /// take this lock; reading the sample ring does not.
    pub(crate) fn push_hop(&self, raw: &[f32; HOP], clean: &[f32; HOP]) {
        if !self.0.active.load(Ordering::Relaxed) {
            return;
        }
        let Ok(mut slot) = self.0.slot.try_lock() else {
            return;
        };
        let Some(rec) = slot.as_mut() else { return };
        for (&input, &output) in raw.iter().zip(clean) {
            let aligned = std::mem::replace(&mut rec.delay[rec.position], input);
            rec.position = (rec.position + 1) % LATENCY_SAMPLES;
            if rec.skip > 0 {
                rec.skip -= 1;
            } else {
                rec.writer.push_pair(aligned, output);
            }
        }
    }
}

impl Subscription {
    pub(crate) fn belongs_to(&self, source: &LiveTap) -> bool {
        Arc::ptr_eq(&self.source.0, &source.0)
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let removed = {
            let mut slot = self
                .source
                .0
                .slot
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            // A newly opened page may already have replaced this subscription.
            if slot
                .as_ref()
                .is_some_and(|rec| Arc::ptr_eq(&rec.writer.shared, &self.samples.0))
            {
                self.source.0.active.store(false, Ordering::Release);
                slot.take()
            } else {
                None
            }
        };
        drop(removed);
    }
}

struct Shared {
    pairs: Box<[AtomicU64]>,
    sequence: Box<[AtomicU64]>,
    next_sample: AtomicU64,
    generation: AtomicU64,
    generation_start: AtomicU64,
}

/// Reader handle. Cloning is cheap; snapshots are bounded by ring capacity.
#[derive(Clone)]
pub struct SampleTap(Arc<Shared>);

/// Single writer moved into the DSP worker.
pub struct SampleTapWriter {
    shared: Arc<Shared>,
    next_sample: u64,
}

#[derive(Clone, Debug, Default)]
pub struct SampleSnapshot {
    pub raw: Vec<f32>,
    pub clean: Vec<f32>,
    pub start_sample: u64,
    pub generation: u64,
    pub next_sample: u64,
}

impl SampleTap {
    pub fn new(capacity: usize) -> (SampleTapWriter, SampleTap) {
        let capacity = capacity.max(1);
        let shared = Arc::new(Shared {
            pairs: (0..capacity).map(|_| AtomicU64::new(0)).collect(),
            sequence: (0..capacity).map(|_| AtomicU64::new(u64::MAX)).collect(),
            next_sample: AtomicU64::new(0),
            generation: AtomicU64::new(0),
            generation_start: AtomicU64::new(0),
        });
        (
            SampleTapWriter {
                shared: shared.clone(),
                next_sample: 0,
            },
            SampleTap(shared),
        )
    }

    pub fn snapshot(&self) -> SampleSnapshot {
        self.snapshot_since(0)
    }

    pub fn snapshot_since(&self, requested_start: u64) -> SampleSnapshot {
        let shared = &self.0;
        for _ in 0..SNAPSHOT_ATTEMPTS {
            let end = shared.next_sample.load(Ordering::Acquire);
            let generation = shared.generation.load(Ordering::Acquire);
            let generation_start = shared.generation_start.load(Ordering::Acquire);
            let retained_start = end.saturating_sub(shared.pairs.len() as u64);
            let start = requested_start
                .max(retained_start)
                .max(generation_start)
                .min(end);
            let mut raw = Vec::with_capacity((end - start) as usize);
            let mut clean = Vec::with_capacity((end - start) as usize);
            let mut valid = true;
            for sample in start..end {
                let slot = sample as usize % shared.pairs.len();
                if shared.sequence[slot].load(Ordering::Acquire) != sample {
                    valid = false;
                    break;
                }
                let pair = shared.pairs[slot].load(Ordering::Relaxed);
                fence(Ordering::Acquire);
                if shared.sequence[slot].load(Ordering::Acquire) != sample {
                    valid = false;
                    break;
                }
                raw.push(f32::from_bits(pair as u32));
                clean.push(f32::from_bits((pair >> 32) as u32));
            }
            if valid
                && shared.generation.load(Ordering::Acquire) == generation
                && shared.generation_start.load(Ordering::Acquire) == generation_start
            {
                return SampleSnapshot {
                    raw,
                    clean,
                    start_sample: start,
                    generation,
                    next_sample: end,
                };
            }
        }
        let end = shared.next_sample.load(Ordering::Acquire);
        SampleSnapshot {
            raw: Vec::new(),
            clean: Vec::new(),
            start_sample: end,
            generation: shared.generation.load(Ordering::Acquire),
            next_sample: end,
        }
    }
}

impl SampleTapWriter {
    pub fn reset(&mut self, generation: u64) {
        self.shared
            .generation_start
            .store(self.next_sample, Ordering::Release);
        self.shared.generation.store(generation, Ordering::Release);
    }

    pub fn push_pair(&mut self, raw: f32, clean: f32) {
        let sample = self.next_sample;
        let slot = sample as usize % self.shared.pairs.len();
        let pair = raw.to_bits() as u64 | ((clean.to_bits() as u64) << 32);
        self.shared.sequence[slot].store(u64::MAX, Ordering::Release);
        self.shared.pairs[slot].store(pair, Ordering::Relaxed);
        self.shared.sequence[slot].store(sample, Ordering::Release);
        self.next_sample = self.next_sample.saturating_add(1);
        self.shared
            .next_sample
            .store(self.next_sample, Ordering::Release);
    }
}

fn live_tap_slot() -> &'static Mutex<Option<LiveTap>> {
    static SLOT: OnceLock<Mutex<Option<LiveTap>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

/// Register (or clear) the active process-wide live source for MicCheck.
pub fn set_live_tap(tap: Option<LiveTap>) {
    *live_tap_slot().lock().unwrap_or_else(|e| e.into_inner()) = tap;
}

/// Return the current source, if the live engine is running.
pub fn live_tap() -> Option<LiveTap> {
    live_tap_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recording_is_scoped_to_its_page_and_excludes_old_audio() {
        let tap = LiveTap::default();
        for _ in 0..1000 {
            tap.push_hop(&[0.9; HOP], &[0.8; HOP]);
        }
        assert!(!tap.recording());
        let old = tap.subscribe();
        assert!(old.samples.snapshot().raw.is_empty());
        let new = tap.subscribe();
        drop(old);
        assert!(tap.recording());
        for _ in 0..=LATENCY_SAMPLES / HOP {
            tap.push_hop(&[0.25; HOP], &[0.8; HOP]);
        }
        tap.push_hop(&[0.5; HOP], &[0.125; HOP]);
        let captured = new.samples.snapshot();
        assert_eq!(captured.raw, vec![0.25; HOP]);
        assert_eq!(captured.clean, vec![0.125; HOP]);
        drop(new);
        assert!(!tap.recording());
        assert!(tap.subscribe().samples.snapshot().raw.is_empty());
    }
}
