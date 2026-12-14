//! Low-latency native Windows WASAPI + MMCSS + DPDFNet live audio engine.

pub mod cable;
pub mod cable_use;
pub mod capture;
pub mod clock;
pub mod devices;
pub mod dsp;
pub mod latency_trace;
pub mod listeners;
pub mod live_engine;
pub mod mmcss;
pub mod shm_bridge;
#[cfg(feature = "speakers")]
pub mod speaker_devices;
#[cfg(feature = "speakers")]
pub mod speakers;
pub mod telemetry;
pub mod wasapi_render;
mod wasapi_id;

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};

/// Default low-latency render lead in 48 kHz samples (`720` = 15 ms), validated
/// in the sub-115 ms Windows audio benchmark.
pub const DEFAULT_LEAD_SAMPLES: usize = 720;

/// Single 48 kHz mono audio sample tagged with the mute/generation phase epoch.
#[derive(Clone, Copy, Debug)]
pub struct AudioFrame {
    pub sample: f32,
    pub phase: u64,
}

/// Error returned while starting or running a live audio route.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouteError {
    pub message: String,
    pub permission_denied: bool,
}

impl RouteError {
    pub fn message(message: impl Into<String>) -> Self {
        let message = message.into();
        let lower = message.to_ascii_lowercase();
        let permission_denied = lower.contains("0x80070005") || lower.contains("e_accessdenied");
        Self {
            message,
            permission_denied,
        }
    }

    pub fn permission(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            permission_denied: true,
        }
    }
}

impl From<String> for RouteError {
    fn from(value: String) -> Self {
        Self::message(value)
    }
}

impl From<&str> for RouteError {
    fn from(value: &str) -> Self {
        Self::message(value)
    }
}

impl fmt::Display for RouteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RouteError {}

/// Encode mute state into bit 0 of `phase`, bumping the generation counter whenever mute changes.
pub fn set_muted(phase: &AtomicU64, muted: bool) {
    let desired_bit = u64::from(muted);
    let mut old = phase.load(Ordering::Acquire);
    loop {
        if old & 1 == desired_bit {
            return;
        }
        let next = ((old >> 1).wrapping_add(1) << 1) | desired_bit;
        match phase.compare_exchange_weak(old, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return,
            Err(current) => old = current,
        }
    }
}

/// Transition out of mute and record a QPC cutoff timestamp so pre-unmute packets are rejected.
pub fn unmute(phase: &AtomicU64, capture_after: &AtomicU64) -> Result<(), String> {
    if phase.load(Ordering::Acquire) & 1 != 0 {
        let tick = capture::QpcClock::new()
            .and_then(|clock| clock.now_100ns())
            .map_err(|e| format!("reading QPC timestamp for unmute: {e}"))?;
        capture_after.store(tick, Ordering::Release);
        set_muted(phase, false);
    }
    Ok(())
}
