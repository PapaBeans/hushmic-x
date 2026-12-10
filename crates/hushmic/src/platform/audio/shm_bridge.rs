//! Lock-free cross-process shared-memory PCM bridge (`HushMicPcmBridgeV1`).

use std::{
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use hushmic_core::output_gain::{OutputGain, RenderGain};
use ringbuf::{traits::Consumer, HeapCons};
use windows::{
    core::PCWSTR,
    Win32::{
        Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE},
        System::{
            Memory::{
                CreateFileMappingW, MapViewOfFile, UnmapViewOfFile, FILE_MAP_ALL_ACCESS,
                MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE,
            },
            Threading::{CreateEventW, SetEvent},
        },
    },
};

use super::{
    latency_trace::{TraceKind, TraceSender},
    mmcss::MmcssGuard,
    AudioFrame,
};

pub const MAGIC: u32 = 0x484D_5042; // "HMPB"
pub const VERSION: u32 = 1;
pub const CAPACITY_FRAMES: usize = 4096;

#[repr(C, align(64))]
pub struct BridgeLayout {
    pub magic: u32,
    pub version: u32,
    pub sample_rate: u32,
    pub channels: u32,
    pub capacity_frames: u32,
    _pad0: [u32; 11],

    pub write_pos: AtomicU64,
    _pad1: [u64; 7],

    pub read_pos: AtomicU64,
    _pad2: [u64; 7],

    pub epoch: AtomicU64,
    pub overruns: AtomicU64,
    pub underruns: AtomicU64,
    _pad3: [u64; 5],

    pub samples: [f32; CAPACITY_FRAMES],
}

pub struct ShmBridge {
    mapping: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    event: HANDLE,
}

unsafe impl Send for ShmBridge {}
unsafe impl Sync for ShmBridge {}

impl ShmBridge {
    pub fn open_or_create(name: &str) -> Result<Self, String> {
        let map_name: Vec<u16> = format!("Local\\HushMic.PcmBridge.{name}")
            .encode_utf16()
            .chain([0])
            .collect();
        let evt_name: Vec<u16> = format!("Local\\HushMic.PcmBridge.{name}.Evt")
            .encode_utf16()
            .chain([0])
            .collect();
        let size = std::mem::size_of::<BridgeLayout>();
        let mapping = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                None,
                PAGE_READWRITE,
                (size as u64 >> 32) as u32,
                size as u32,
                PCWSTR(map_name.as_ptr()),
            )
        }
        .map_err(|e| format!("CreateFileMappingW({name}): {e}"))?;

        let view = unsafe { MapViewOfFile(mapping, FILE_MAP_ALL_ACCESS, 0, 0, size) };
        if view.Value.is_null() {
            let _ = unsafe { CloseHandle(mapping) };
            return Err(format!("MapViewOfFile({name}) returned null"));
        }
        let event = match unsafe { CreateEventW(None, false, false, PCWSTR(evt_name.as_ptr())) } {
            Ok(h) => h,
            Err(e) => {
                let _ = unsafe { UnmapViewOfFile(view) };
                let _ = unsafe { CloseHandle(mapping) };
                return Err(format!("CreateEventW({name}): {e}"));
            }
        };

        let layout = unsafe { &mut *view.Value.cast::<BridgeLayout>() };
        if layout.magic != MAGIC || layout.version != VERSION {
            layout.sample_rate = hushmic_denoiser::SAMPLE_RATE;
            layout.channels = 1;
            layout.capacity_frames = CAPACITY_FRAMES as u32;
            layout.write_pos.store(0, Ordering::Relaxed);
            layout.read_pos.store(0, Ordering::Relaxed);
            layout.epoch.store(0, Ordering::Relaxed);
            layout.overruns.store(0, Ordering::Relaxed);
            layout.underruns.store(0, Ordering::Relaxed);
            layout.samples.fill(0.0);
            layout.version = VERSION;
            std::sync::atomic::fence(Ordering::Release);
            layout.magic = MAGIC;
        }
        Ok(Self {
            mapping,
            view,
            event,
        })
    }

    #[inline]
    fn layout(&self) -> &BridgeLayout {
        unsafe { &*self.view.Value.cast::<BridgeLayout>() }
    }

    /// Push mono 48 kHz samples into the lock-free shared-memory ring.
    pub fn push_frames(&self, frames: &[f32], epoch: u64) {
        let layout = self.layout();
        let prev_epoch = layout.epoch.load(Ordering::Relaxed);
        let mut w = layout.write_pos.load(Ordering::Relaxed);
        let r = layout.read_pos.load(Ordering::Acquire);
        if prev_epoch != epoch {
            layout.epoch.store(epoch, Ordering::Release);
            let _ = r;
        }
        let cap = CAPACITY_FRAMES as u64;
        let used = w.saturating_sub(r);
        let free = cap.saturating_sub(used) as usize;
        if frames.len() > free {
            layout.overruns.fetch_add(1, Ordering::Relaxed);
        }
        let samples_ptr = layout.samples.as_ptr().cast_mut();
        for &s in frames {
            let idx = (w as usize) & (CAPACITY_FRAMES - 1);
            unsafe { samples_ptr.add(idx).write(s) };
            w = w.wrapping_add(1);
        }
        layout.write_pos.store(w, Ordering::Release);
        let _ = unsafe { SetEvent(self.event) };
    }

    #[allow(dead_code)]
    pub fn occupied_frames(&self) -> usize {
        let layout = self.layout();
        let w = layout.write_pos.load(Ordering::Acquire);
        let r = layout.read_pos.load(Ordering::Acquire);
        w.saturating_sub(r).min(CAPACITY_FRAMES as u64) as usize
    }

    /// Pop up to `out.len()` frames. Returns `(read_count, current_epoch)`.
    #[allow(dead_code)]
    pub fn pop_frames(&self, out: &mut [f32]) -> (usize, u64) {
        let layout = self.layout();
        let w = layout.write_pos.load(Ordering::Acquire);
        let mut r = layout.read_pos.load(Ordering::Relaxed);
        let epoch = layout.epoch.load(Ordering::Acquire);
        let avail = w.saturating_sub(r);
        if avail > CAPACITY_FRAMES as u64 {
            r = w - CAPACITY_FRAMES as u64;
            layout.overruns.fetch_add(1, Ordering::Relaxed);
        }
        let take = (w.saturating_sub(r) as usize).min(out.len());
        for dst in out.iter_mut().take(take) {
            let idx = (r as usize) & (CAPACITY_FRAMES - 1);
            *dst = layout.samples[idx];
            r = r.wrapping_add(1);
        }
        layout.read_pos.store(r, Ordering::Release);
        (take, epoch)
    }

    pub fn reset_positions(&self, epoch: u64) {
        let layout = self.layout();
        let w = layout.write_pos.load(Ordering::Acquire);
        layout.read_pos.store(w, Ordering::Release);
        layout.epoch.store(epoch, Ordering::Release);
    }
}

impl Drop for ShmBridge {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.event) };
        let _ = unsafe { UnmapViewOfFile(self.view) };
        let _ = unsafe { CloseHandle(self.mapping) };
    }
}

pub fn start_bridge_sink(
    name: String,
    mut consumer: HeapCons<AudioFrame>,
    phase: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    gain: Arc<OutputGain>,
    mut trace: Option<TraceSender>,
) -> Result<JoinHandle<()>, String> {
    let bridge = ShmBridge::open_or_create(&name)?;
    let handle = thread::Builder::new()
        .name("hushmic-shm-sink".into())
        .spawn(move || {
            let _mmcss = MmcssGuard::pro_audio();
            let mut last_phase = phase.load(Ordering::Acquire);
            bridge.reset_positions(last_phase);
            let mut render_gain = RenderGain::new(&gain, hushmic_denoiser::SAMPLE_RATE);
            let mut buf = Vec::with_capacity(1024);
            let mut seq = 0u64;

            while !stop.load(Ordering::Acquire) && !failed.load(Ordering::Acquire) {
                let current_phase = phase.load(Ordering::Acquire);
                if current_phase != last_phase {
                    consumer.clear();
                    bridge.reset_positions(current_phase);
                    last_phase = current_phase;
                }
                if current_phase & 1 != 0 {
                    consumer.clear();
                    thread::park_timeout(Duration::from_millis(5));
                    continue;
                }
                buf.clear();
                while let Some(frame) = consumer.try_pop() {
                    if frame.phase == current_phase {
                        buf.push(frame.sample);
                        if buf.len() >= 1024 {
                            break;
                        }
                    }
                }
                if buf.is_empty() {
                    thread::park_timeout(Duration::from_millis(2));
                    continue;
                }
                let qpc = trace.as_ref().map_or(0, TraceSender::now_100ns);
                render_gain.begin_buffer(&gain);
                for s in &mut buf {
                    *s = render_gain.apply(*s).clamp(-1.0, 1.0);
                }
                render_gain.end_buffer(&gain);
                bridge.push_frames(&buf, current_phase);
                if let Some(sender) = trace.as_mut() {
                    sender.record(
                        TraceKind::Render,
                        seq,
                        qpc,
                        0,
                        buf.len() as i64,
                        0,
                        bridge.occupied_frames() as i64,
                        1,
                        0,
                    );
                    seq += 1;
                }
            }
        })
        .map_err(|e| format!("starting shm bridge sink thread: {e}"))?;
    Ok(handle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bridge_round_trips_and_wraps_cleanly() {
        let name = format!("unit-test-{}", std::process::id());
        let writer = ShmBridge::open_or_create(&name).unwrap();
        let reader = ShmBridge::open_or_create(&name).unwrap();
        writer.reset_positions(2);

        let chunk1: Vec<f32> = (0..3000).map(|i| i as f32 * 0.0001).collect();
        writer.push_frames(&chunk1, 2);
        let mut out1 = vec![0.0f32; 3000];
        let (n1, ep1) = reader.pop_frames(&mut out1);
        assert_eq!(n1, 3000);
        assert_eq!(ep1, 2);
        assert_eq!(out1, chunk1);

        let chunk2: Vec<f32> = (0..2500).map(|i| -0.5 + i as f32 * 0.0002).collect();
        writer.push_frames(&chunk2, 4);
        let mut out2 = vec![0.0f32; 2500];
        let (n2, ep2) = reader.pop_frames(&mut out2);
        assert_eq!(n2, 2500);
        assert_eq!(ep2, 4);
        assert_eq!(out2, chunk2);
    }
}
