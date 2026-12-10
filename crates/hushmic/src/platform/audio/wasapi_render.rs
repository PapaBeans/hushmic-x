//! Native shared-mode event-driven WASAPI render engine using
//! `IAudioClient3::InitializeSharedAudioStream` when the endpoint supports a
//! tighter engine period than its default.

use std::{
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc,
    },
    thread::{self, JoinHandle},
};

use hushmic_core::output_gain::{OutputGain, RenderGain};
use ringbuf::{
    traits::{Consumer, Observer},
    HeapCons,
};
use windows::{
    core::{Interface, PCWSTR},
    Win32::{
        Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
        Media::{
            Audio::{
                IAudioClient, IAudioClient3, IAudioRenderClient, IMMDeviceEnumerator,
                MMDeviceEnumerator, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                WAVEFORMATEX, WAVEFORMATEXTENSIBLE, WAVE_FORMAT_PCM,
            },
            KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE},
            Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT},
        },
        System::{
            Com::{
                CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
                COINIT_MULTITHREADED,
            },
            Threading::{CreateEventW, WaitForSingleObject},
        },
    },
};

use super::{
    clock::RenderClock,
    latency_trace::{TraceKind, TraceSender},
    mmcss::MmcssGuard,
    AudioFrame,
};

struct ComGuard;
impl Drop for ComGuard {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

struct Event(HANDLE);
impl Drop for Event {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

struct WaveMem(*mut WAVEFORMATEX);
impl Drop for WaveMem {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CoTaskMemFree(Some(self.0.cast())) };
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RenderFormat {
    F32,
    I16,
    I32,
}

#[derive(Clone, Copy, Debug)]
struct RenderMix {
    sample_rate: u32,
    channels: usize,
    format: RenderFormat,
}

fn parse_render_mix(wave: *const WAVEFORMATEX) -> Result<RenderMix, String> {
    if wave.is_null() {
        return Err("WASAPI returned null render mix format".into());
    }
    let wf = unsafe { *wave };
    let tag = u32::from(wf.wFormatTag);
    let bits = wf.wBitsPerSample;
    let cb_size = wf.cbSize;
    let sample_rate = wf.nSamplesPerSec;
    let channels = usize::from(wf.nChannels);
    if sample_rate == 0 || channels == 0 {
        return Err("render endpoint reported zero sample rate or channel count".into());
    }
    let format = if tag == WAVE_FORMAT_EXTENSIBLE && cb_size >= 22 {
        let ext = unsafe { *wave.cast::<WAVEFORMATEXTENSIBLE>() };
        let subtype = ext.SubFormat;
        let valid_bits = unsafe { ext.Samples.wValidBitsPerSample };
        if subtype == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT && bits == 32 && valid_bits == 32 {
            RenderFormat::F32
        } else if subtype == KSDATAFORMAT_SUBTYPE_PCM && bits == 16 && (1..=16).contains(&valid_bits)
        {
            RenderFormat::I16
        } else if subtype == KSDATAFORMAT_SUBTYPE_PCM && bits == 32 {
            RenderFormat::I32
        } else {
            return Err(format!(
                "unsupported extensible render format: bits={bits} valid={valid_bits}"
            ));
        }
    } else if tag == WAVE_FORMAT_IEEE_FLOAT && bits == 32 {
        RenderFormat::F32
    } else if tag == WAVE_FORMAT_PCM && bits == 16 {
        RenderFormat::I16
    } else if tag == WAVE_FORMAT_PCM && bits == 32 {
        RenderFormat::I32
    } else {
        return Err(format!(
            "unsupported render wave format: tag={tag} bits={bits}"
        ));
    };
    Ok(RenderMix {
        sample_rate,
        channels,
        format,
    })
}

/// Select the lowest valid `IAudioClient3` shared-mode period strictly smaller
/// than `default_frames`, aligned up to a multiple of `fundamental_frames`.
pub fn select_low_latency_period(
    default_frames: u32,
    fundamental_frames: u32,
    min_frames: u32,
    max_frames: u32,
) -> Option<u32> {
    if min_frames == 0 || default_frames == 0 || min_frames >= default_frames {
        return None;
    }
    let fund = fundamental_frames.max(1);
    let aligned = min_frames.div_ceil(fund).saturating_mul(fund);
    if aligned == 0 || aligned >= default_frames || (max_frames > 0 && aligned > max_frames) {
        return None;
    }
    Some(aligned)
}

#[allow(clippy::too_many_arguments)]
pub fn start(
    native_id: String,
    consumer: HeapCons<AudioFrame>,
    phase: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    lead: usize,
    drift_feedback: bool,
    gain: Arc<OutputGain>,
    trace: Option<TraceSender>,
) -> Result<JoinHandle<()>, String> {
    let (ready_tx, ready_rx) = mpsc::sync_channel(0);
    let handle = thread::Builder::new()
        .name("hushmic-render-ll".into())
        .spawn(move || {
            let res = run(
                &native_id,
                consumer,
                &phase,
                &stop,
                &failed,
                lead,
                drift_feedback,
                &gain,
                trace,
                &ready_tx,
            );
            if let Err(err) = res {
                failed.store(true, Ordering::Release);
                eprintln!("[hushmic] low-latency WASAPI render error: {err}");
                let _ = ready_tx.send(Err(err));
            }
        })
        .map_err(|e| format!("starting low-latency WASAPI render thread: {e}"))?;
    match ready_rx.recv() {
        Ok(Ok(())) => Ok(handle),
        res => {
            let _ = handle.join();
            match res {
                Ok(Err(e)) => Err(e),
                _ => Err("low-latency WASAPI render thread exited during initialization".into()),
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run(
    native_id: &str,
    mut consumer: HeapCons<AudioFrame>,
    phase: &Arc<AtomicU64>,
    stop: &Arc<AtomicBool>,
    failed: &Arc<AtomicBool>,
    lead: usize,
    drift_feedback: bool,
    gain: &Arc<OutputGain>,
    mut trace: Option<TraceSender>,
    ready_tx: &mpsc::SyncSender<Result<(), String>>,
) -> Result<(), String> {
    let _mmcss = MmcssGuard::pro_audio();
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
        .ok()
        .map_err(|e| format!("initializing render COM: {e}"))?;
    let _com = ComGuard;

    let clean_id = native_id.strip_prefix("wasapi:").unwrap_or(native_id);
    let wide_id: Vec<u16> = clean_id.encode_utf16().chain([0]).collect();

    let (client, render_client, event, mix, _period_frames, buffer_frames) = unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| format!("opening render enumerator: {e}"))?;
        let endpoint = enumerator
            .GetDevice(PCWSTR(wide_id.as_ptr()))
            .map_err(|e| format!("opening pinned render endpoint: {e}"))?;
        let client: IAudioClient = endpoint
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| format!("activating pinned render endpoint: {e}"))?;
        let wave = WaveMem(
            client
                .GetMixFormat()
                .map_err(|e| format!("getting render mix format: {e}"))?,
        );
        let mix = parse_render_mix(wave.0)?;
        let event = Event(
            CreateEventW(None, false, false, PCWSTR::null())
                .map_err(|e| format!("creating render event: {e}"))?,
        );

        let mut negotiated_period = 0u32;
        let mut initialized_ll = false;
        if let Ok(client3) = client.cast::<IAudioClient3>() {
            let (mut def_f, mut fund_f, mut min_f, mut max_f) = (0u32, 0u32, 0u32, 0u32);
            if client3
                .GetSharedModeEnginePeriod(wave.0, &mut def_f, &mut fund_f, &mut min_f, &mut max_f)
                .is_ok()
            {
                if let Some(target) = select_low_latency_period(def_f, fund_f, min_f, max_f) {
                    if client3
                        .InitializeSharedAudioStream(
                            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                            target,
                            wave.0,
                            None,
                        )
                        .is_ok()
                    {
                        negotiated_period = target;
                        initialized_ll = true;
                    }
                }
            }
        }
        if !initialized_ll {
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                    0,
                    0,
                    wave.0,
                    None,
                )
                .map_err(|e| format!("initializing render stream: {e}"))?;
        }
        client
            .SetEventHandle(event.0)
            .map_err(|e| format!("setting render event handle: {e}"))?;
        let buffer_frames = client
            .GetBufferSize()
            .map_err(|e| format!("querying render buffer size: {e}"))?;
        let render_client: IAudioRenderClient = client
            .GetService()
            .map_err(|e| format!("opening IAudioRenderClient: {e}"))?;
        (
            client,
            render_client,
            event,
            mix,
            negotiated_period,
            buffer_frames,
        )
    };

    unsafe {
        let ptr = render_client
            .GetBuffer(buffer_frames)
            .map_err(|e| format!("pre-filling render buffer: {e}"))?;
        write_silence(ptr, buffer_frames as usize, mix);
        render_client
            .ReleaseBuffer(buffer_frames, 0)
            .map_err(|e| format!("releasing initial render buffer: {e}"))?;
    }

    let mut last_phase = phase.load(Ordering::Acquire);
    let mut primed = false;
    let mut cb_seq = 0u64;
    let mut render_clock = RenderClock::new(mix.sample_rate, lead)?;
    let mut render_gain = RenderGain::new(gain, mix.sample_rate);

    unsafe { client.Start() }.map_err(|e| format!("starting low-latency render stream: {e}"))?;
    if ready_tx.send(Ok(())).is_err() {
        let _ = unsafe { client.Stop() };
        return Ok(());
    }

    let result = (|| -> Result<(), String> {
        while !stop.load(Ordering::Acquire) && !failed.load(Ordering::Acquire) {
            match unsafe { WaitForSingleObject(event.0, 20) } {
                WAIT_OBJECT_0 | WAIT_TIMEOUT => {}
                _ => return Err("WaitForSingleObject failed on render stream".into()),
            }
            if stop.load(Ordering::Acquire) || failed.load(Ordering::Acquire) {
                break;
            }
            let padding = unsafe { client.GetCurrentPadding() }
                .map_err(|e| format!("GetCurrentPadding failed: {e}"))?;
            let avail = buffer_frames.saturating_sub(padding) as usize;
            if avail == 0 {
                continue;
            }

            let cb_start_qpc = trace.as_ref().map_or(0, TraceSender::now_100ns);
            let output_phase = phase.load(Ordering::Acquire);
            let stream_failed = failed.load(Ordering::Acquire);
            if output_phase != last_phase {
                consumer.clear();
                primed = false;
                last_phase = output_phase;
                render_clock.reset(lead);
            }

            let mut available = consumer.occupied_len();
            let source_quantum = (avail as f64 * render_clock.step()).ceil() as usize;
            let initial_fill = lead + source_quantum + render_clock.lookahead();
            if initial_fill > consumer.capacity().get() {
                failed.store(true, Ordering::Release);
                return Err("render lead exceeds ring capacity".into());
            }

            if !primed && !stream_failed && output_phase & 1 == 0 && available >= initial_fill {
                primed = true;
                if available > initial_fill + source_quantum {
                    let drop_n = available - initial_fill;
                    let mut dropped = 0usize;
                    while dropped < drop_n && consumer.try_pop().is_some() {
                        dropped += 1;
                    }
                    available = consumer.occupied_len();
                }
            }

            if drift_feedback && primed && output_phase & 1 == 0 && !stream_failed {
                render_clock.observe_fill(available, initial_fill.max(hushmic_denoiser::HOP));
            }
            if let Some(sender) = trace.as_mut() {
                sender.record(
                    TraceKind::Render,
                    cb_seq,
                    cb_start_qpc,
                    0,
                    avail as i64,
                    initial_fill as i64,
                    available as i64,
                    i64::from(primed),
                    (render_clock.trim_ppm() * 1000.0).round() as i64,
                );
                cb_seq += 1;
            }

            let audible = primed && output_phase & 1 == 0 && !stream_failed;
            render_gain.begin_buffer(gain);
            let dst = unsafe { render_client.GetBuffer(avail as u32) }
                .map_err(|e| format!("render GetBuffer failed: {e}"))?;
            write_frames(
                dst,
                avail,
                mix,
                audible,
                &mut render_clock,
                &mut consumer,
                output_phase,
                &mut render_gain,
            );
            render_gain.end_buffer(gain);
            unsafe { render_client.ReleaseBuffer(avail as u32, 0) }
                .map_err(|e| format!("render ReleaseBuffer failed: {e}"))?;
        }
        Ok(())
    })();

    let _ = unsafe { client.Stop() };
    result
}

unsafe fn write_silence(dst: *mut u8, frames: usize, mix: RenderMix) {
    let total = frames * mix.channels;
    match mix.format {
        RenderFormat::F32 => std::slice::from_raw_parts_mut(dst.cast::<f32>(), total).fill(0.0),
        RenderFormat::I16 => std::slice::from_raw_parts_mut(dst.cast::<i16>(), total).fill(0),
        RenderFormat::I32 => std::slice::from_raw_parts_mut(dst.cast::<i32>(), total).fill(0),
    }
}

#[allow(clippy::too_many_arguments)]
fn write_frames(
    dst: *mut u8,
    frames: usize,
    mix: RenderMix,
    audible: bool,
    render_clock: &mut RenderClock,
    consumer: &mut HeapCons<AudioFrame>,
    output_phase: u64,
    render_gain: &mut RenderGain,
) {
    let ch = mix.channels;
    match mix.format {
        RenderFormat::F32 => {
            let out = unsafe { std::slice::from_raw_parts_mut(dst.cast::<f32>(), frames * ch) };
            for frame in out.chunks_exact_mut(ch) {
                let s = if audible {
                    render_clock
                        .next_sample(consumer, output_phase)
                        .unwrap_or(0.0)
                } else {
                    0.0
                };
                frame.fill(render_gain.apply(s).clamp(-1.0, 1.0));
            }
        }
        RenderFormat::I16 => {
            let out = unsafe { std::slice::from_raw_parts_mut(dst.cast::<i16>(), frames * ch) };
            for frame in out.chunks_exact_mut(ch) {
                let s = if audible {
                    render_clock
                        .next_sample(consumer, output_phase)
                        .unwrap_or(0.0)
                } else {
                    0.0
                };
                frame.fill((render_gain.apply(s).clamp(-1.0, 1.0) * 32_767.0) as i16);
            }
        }
        RenderFormat::I32 => {
            let out = unsafe { std::slice::from_raw_parts_mut(dst.cast::<i32>(), frames * ch) };
            for frame in out.chunks_exact_mut(ch) {
                let s = if audible {
                    render_clock
                        .next_sample(consumer, output_phase)
                        .unwrap_or(0.0)
                } else {
                    0.0
                };
                frame.fill((render_gain.apply(s).clamp(-1.0, 1.0) as f64 * 2_147_483_647.0) as i32);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn low_latency_period_selection_aligns_and_respects_bounds() {
        assert_eq!(select_low_latency_period(480, 1, 128, 480), Some(128));
        assert_eq!(select_low_latency_period(480, 480, 480, 480), None);
        assert_eq!(select_low_latency_period(480, 64, 100, 480), Some(128));
        assert_eq!(select_low_latency_period(480, 240, 250, 480), None);
    }
}
