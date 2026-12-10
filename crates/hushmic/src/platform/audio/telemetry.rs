//! Bounded, lock-free sample history shared by the DSP worker and UI (MicCheck tap).

use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex, OnceLock,
};

pub const LIVE_HISTORY_SAMPLES: usize = 48_000 * 10;
const SNAPSHOT_ATTEMPTS: usize = 2;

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

    pub fn writer(&self) -> SampleTapWriter {
        SampleTapWriter {
            shared: self.0.clone(),
            next_sample: self.0.next_sample.load(Ordering::Acquire),
        }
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

fn live_tap_slot() -> &'static Mutex<Option<SampleTap>> {
    static SLOT: OnceLock<Mutex<Option<SampleTap>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

/// Register (or clear) the active process-wide live [`SampleTap`] for MicCheck.
pub fn set_live_tap(tap: Option<SampleTap>) {
    *live_tap_slot().lock().unwrap_or_else(|e| e.into_inner()) = tap;
}

/// Return the currently registered live [`SampleTap`], if the live engine is running.
pub fn live_tap() -> Option<SampleTap> {
    live_tap_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}
