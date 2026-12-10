//! Shared-mode WASAPI input with packet timestamps and validation flags.

use std::{
    ptr,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use cpal::{SampleFormat, StreamConfig};
use ringbuf::{traits::Producer, HeapProd};
use windows::{
    core::{Error, Interface, PCWSTR},
    Win32::{
        Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
        Media::{
            Audio::{
                IAudioCaptureClient, IAudioClient, IAudioClient3, IMMDeviceEnumerator,
                MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY,
                AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR,
                AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, WAVEFORMATEX,
                WAVEFORMATEXTENSIBLE, WAVE_FORMAT_PCM,
            },
            KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE},
            Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT},
        },
        System::{
            Com::{
                CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
                COINIT_MULTITHREADED,
            },
            Performance::{QueryPerformanceCounter, QueryPerformanceFrequency},
            Threading::{CreateEventW, WaitForSingleObject},
        },
    },
};

use super::{
    clock::CaptureResampler, mmcss::MmcssGuard, wasapi_render::select_low_latency_period,
    AudioFrame, RouteError,
};

pub struct CaptureControl {
    pub phase: Arc<AtomicU64>,
    pub capture_after: Arc<AtomicU64>,
    pub stop: Arc<AtomicBool>,
    pub failed: Arc<AtomicBool>,
    pub permission_denied: Arc<AtomicBool>,
}

pub struct QpcClock(u64);

impl QpcClock {
    pub fn new() -> Result<Self, Error> {
        let mut frequency = 0;
        unsafe { QueryPerformanceFrequency(&mut frequency)? };
        Ok(Self(frequency as u64))
    }

    pub fn now_100ns(&self) -> Result<u64, Error> {
        let mut counter = 0;
        unsafe { QueryPerformanceCounter(&mut counter)? };
        Ok((counter as u128 * 10_000_000 / self.0 as u128) as u64)
    }
}

struct Com;

impl Drop for Com {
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

struct MixFormat(*mut WAVEFORMATEX);

impl Drop for MixFormat {
    fn drop(&mut self) {
        unsafe { CoTaskMemFree(Some(self.0.cast())) };
    }
}

fn audio_error(action: &str, error: Error) -> RouteError {
    let message = format!("{action}: {error}");
    match error.code().0 as u32 {
        0x8007_0005 | 0x8007_04ec => RouteError::permission(message),
        _ => message.into(),
    }
}

pub fn start(
    native_id: String,
    config: StreamConfig,
    format: SampleFormat,
    producer: HeapProd<AudioFrame>,
    control: CaptureControl,
    wake_processor: Option<thread::Thread>,
) -> Result<JoinHandle<()>, RouteError> {
    let (ready, initialized) = mpsc::sync_channel(0);
    let thread = thread::Builder::new()
        .name("hushmic-capture".into())
        .spawn(move || {
            let result = run(
                &native_id,
                &config,
                format,
                producer,
                &control,
                wake_processor,
                &ready,
            );
            if let Err(error) = result {
                if error.permission_denied {
                    control.permission_denied.store(true, Ordering::Release);
                }
                control.failed.store(true, Ordering::Release);
                eprintln!("[hushmic] capture stream error: {error}");
                let _ = ready.send(Err(error));
            }
        })
        .map_err(|e| RouteError::message(format!("starting WASAPI capture thread: {e}")))?;
    match initialized.recv() {
        Ok(Ok(())) => Ok(thread),
        result => {
            let _ = thread.join();
            match result {
                Ok(Err(error)) => Err(error),
                _ => Err("WASAPI capture thread exited during initialization"
                    .to_owned()
                    .into()),
            }
        }
    }
}

fn run(
    id: &str,
    config: &StreamConfig,
    format: SampleFormat,
    mut producer: HeapProd<AudioFrame>,
    control: &CaptureControl,
    wake_processor: Option<thread::Thread>,
    ready: &mpsc::SyncSender<Result<(), RouteError>>,
) -> Result<(), RouteError> {
    let _mmcss = MmcssGuard::pro_audio();
    let clock = QpcClock::new().map_err(|e| audio_error("opening the capture clock", e))?;
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED)
            .ok()
            .map_err(|e| audio_error("initializing the capture thread", e))?;
    }
    let _com = Com;
    let clean = id.strip_prefix("wasapi:").unwrap_or(id);
    let id: Vec<u16> = clean.encode_utf16().chain([0]).collect();
    let (client, capture, event) = unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| audio_error("opening the audio endpoint enumerator", e))?;
        let endpoint = enumerator
            .GetDevice(PCWSTR(id.as_ptr()))
            .map_err(|e| audio_error("opening the pinned microphone", e))?;
        let client: IAudioClient = endpoint
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| audio_error("activating the pinned microphone", e))?;
        let wave = MixFormat(
            client
                .GetMixFormat()
                .map_err(|e| audio_error("getting the microphone mix format", e))?,
        );
        check_mix_format(&wave, config, format)?;
        let event = Event(
            CreateEventW(None, false, false, PCWSTR::null())
                .map_err(|e| audio_error("opening a capture event", e))?,
        );
        let mut initialized_ll = false;
        if let Ok(client3) = client.cast::<IAudioClient3>() {
            let (mut def_f, mut fund_f, mut min_f, mut max_f) = (0u32, 0u32, 0u32, 0u32);
            if client3
                .GetSharedModeEnginePeriod(wave.0, &mut def_f, &mut fund_f, &mut min_f, &mut max_f)
                .is_ok()
            {
                if let Some(target) = select_low_latency_period(def_f, fund_f, min_f, max_f) {
                    initialized_ll = client3
                        .InitializeSharedAudioStream(
                            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                            target,
                            wave.0,
                            None,
                        )
                        .is_ok();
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
                .map_err(|e| audio_error("initializing the pinned microphone", e))?;
        }
        client
            .SetEventHandle(event.0)
            .map_err(|e| audio_error("setting the WASAPI capture event", e))?;
        let capture: IAudioCaptureClient = client
            .GetService()
            .map_err(|e| audio_error("opening the WASAPI capture service", e))?;
        (client, capture, event)
    };
    let bytes_per_sample = format.sample_size();
    let stride = bytes_per_sample * usize::from(config.channels);
    let mut resampler = CaptureResampler::new(config.sample_rate).map_err(RouteError::message)?;
    unsafe { client.Start() }.map_err(|e| audio_error("starting the pinned microphone", e))?;
    if ready.send(Ok(())).is_err() {
        let _ = unsafe { client.Stop() };
        return Ok(());
    }

    let result = (|| {
        let mut epoch = None;
        let mut packets_seen = false;
        let mut untrusted_packets = 0u32;
        let mut last_packet = Instant::now();
        while !control.stop.load(Ordering::Acquire) && !control.failed.load(Ordering::Acquire) {
            match unsafe { WaitForSingleObject(event.0, 20) } {
                WAIT_OBJECT_0 | WAIT_TIMEOUT => {}
                _ => {
                    return Err(audio_error(
                        "waiting for microphone data",
                        Error::from_thread(),
                    ))
                }
            }
            while !control.stop.load(Ordering::Acquire)
                && unsafe { capture.GetNextPacketSize() }
                    .map_err(|e| audio_error("querying the capture queue", e))?
                    > 0
            {
                let (mut bytes, mut frames, mut flags, mut captured_at) =
                    (ptr::null_mut(), 0, 0, 0);
                unsafe {
                    capture.GetBuffer(
                        &mut bytes,
                        &mut frames,
                        &mut flags,
                        None,
                        Some(&mut captured_at),
                    )
                }
                .map_err(|e| audio_error("reading the microphone packet", e))?;
                if frames == 0 {
                    break;
                }
                let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
                if bytes.is_null() && !silent {
                    unsafe { capture.ReleaseBuffer(frames) }
                        .map_err(|e| audio_error("releasing the invalid microphone packet", e))?;
                    return Err("WASAPI returned a missing non-silent microphone buffer"
                        .to_owned()
                        .into());
                }
                last_packet = Instant::now();

                let phase = control.phase.load(Ordering::Acquire);
                if epoch != Some(phase) {
                    epoch = Some(phase);
                    resampler.reset();
                    untrusted_packets = 0;
                }
                let cutoff = control.capture_after.load(Ordering::Acquire);
                let decision =
                    packet_decision(phase, cutoff, captured_at, flags, || clock.now_100ns().ok());
                let discontinuity =
                    packets_seen && flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0;
                packets_seen = true;
                let mut overflow = false;
                if decision == PacketDecision::Fresh && !discontinuity {
                    untrusted_packets = 0;
                    let mut emit = |sample| {
                        overflow |= producer.try_push(AudioFrame { sample, phase }).is_err();
                    };
                    if silent {
                        for _ in 0..frames {
                            resampler.push(0.0, &mut emit);
                        }
                    } else {
                        let data =
                            unsafe { std::slice::from_raw_parts(bytes, frames as usize * stride) };
                        for frame in data.chunks_exact(stride) {
                            resampler.push(mono(frame, bytes_per_sample, format), &mut emit);
                        }
                    }
                    if let Some(worker) = &wake_processor {
                        worker.unpark();
                    }
                } else if decision == PacketDecision::Untrusted {
                    untrusted_packets = untrusted_packets.saturating_add(1);
                    if untrusted_packets == 50 {
                        eprintln!("[hushmic] waiting for reliable microphone timestamps after unmute");
                    }
                }
                unsafe { capture.ReleaseBuffer(frames) }
                    .map_err(|e| audio_error("releasing the microphone packet", e))?;
                if discontinuity && decision == PacketDecision::Fresh {
                    return Err("microphone capture lost frames; reopening the pinned route"
                        .to_owned()
                        .into());
                }
                if overflow {
                    return Err(
                        "microphone capture queue overflow; reopening the pinned route"
                            .to_owned()
                            .into(),
                    );
                }
            }
            if last_packet.elapsed() >= Duration::from_secs(2) {
                return Err(
                    "microphone stopped delivering packets; reopening the pinned route"
                        .to_owned()
                        .into(),
                );
            }
        }
        Ok(())
    })();
    let _ = unsafe { client.Stop() };
    result
}

fn check_mix_format(
    wave: &MixFormat,
    config: &StreamConfig,
    format: SampleFormat,
) -> Result<(), RouteError> {
    if wave.0.is_null() {
        return Err("WASAPI returned no microphone mix format".to_owned().into());
    }
    let wave_header = unsafe { *wave.0 };
    let tag = u32::from(wave_header.wFormatTag);
    let encoding_matches = if tag == WAVE_FORMAT_EXTENSIBLE && wave_header.cbSize >= 22 {
        let extended = unsafe { *wave.0.cast::<WAVEFORMATEXTENSIBLE>() };
        let subtype = extended.SubFormat;
        let valid_bits = unsafe { extended.Samples.wValidBitsPerSample };
        (format == SampleFormat::F32
            && subtype == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
            && valid_bits == 32)
            || (format == SampleFormat::I16
                && subtype == KSDATAFORMAT_SUBTYPE_PCM
                && (1..=16).contains(&valid_bits))
    } else {
        (format == SampleFormat::F32 && tag == WAVE_FORMAT_IEEE_FLOAT)
            || (format == SampleFormat::I16 && tag == WAVE_FORMAT_PCM)
    };
    if !encoding_matches
        || wave_header.nSamplesPerSec != config.sample_rate
        || wave_header.nChannels != config.channels
        || usize::from(wave_header.nBlockAlign)
            != format.sample_size() * usize::from(config.channels)
        || usize::from(wave_header.wBitsPerSample) != format.sample_size() * 8
    {
        return Err("microphone mix format changed or is unsupported; expected packed 32-bit float or 16-bit PCM".to_owned().into());
    }
    Ok(())
}

fn mono(frame: &[u8], bytes_per_sample: usize, format: SampleFormat) -> f32 {
    let channels = frame.chunks_exact(bytes_per_sample);
    let count = channels.len() as f32;
    channels
        .map(|sample| match format {
            SampleFormat::F32 => {
                let value = f32::from_le_bytes(sample.try_into().expect("float32 sample"));
                if value.is_finite() {
                    value.clamp(-1.0, 1.0)
                } else {
                    0.0
                }
            }
            SampleFormat::I16 => {
                f32::from(i16::from_le_bytes(sample.try_into().expect("int16 sample"))) / 32_768.0
            }
            _ => unreachable!("mix format checked before starting"),
        })
        .sum::<f32>()
        / count
}

#[derive(Debug, PartialEq, Eq)]
enum PacketDecision {
    Fresh,
    Drop,
    Untrusted,
}

fn packet_decision(
    phase: u64,
    cutoff: u64,
    captured_at: u64,
    flags: u32,
    qpc_now: impl FnOnce() -> Option<u64>,
) -> PacketDecision {
    if phase & 1 != 0 {
        return PacketDecision::Drop;
    }
    if cutoff == 0 {
        return PacketDecision::Fresh;
    }
    if flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 != 0
        || captured_at == 0
        || qpc_now().is_none_or(|now| now < captured_at)
    {
        return PacketDecision::Untrusted;
    }
    if captured_at < cutoff {
        PacketDecision::Drop
    } else {
        PacketDecision::Fresh
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_late_callback_must_prove_its_entire_packet_follows_unmute() {
        assert_eq!(
            packet_decision(2, 110, 109, 0, || Some(150)),
            PacketDecision::Drop
        );
        assert_eq!(
            packet_decision(2, 110, 110, 0, || Some(150)),
            PacketDecision::Fresh
        );
        assert_eq!(
            packet_decision(1, 110, 120, 0, || Some(150)),
            PacketDecision::Drop
        );
    }

    #[test]
    fn native_timestamp_error_or_missing_clock_fails_closed_after_unmute() {
        let flag = AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32;
        assert_eq!(
            packet_decision(2, 110, 120, flag, || Some(150)),
            PacketDecision::Untrusted
        );
        assert_eq!(
            packet_decision(2, 110, 0, 0, || Some(150)),
            PacketDecision::Untrusted
        );
        assert_eq!(
            packet_decision(2, 110, 120, 0, || None),
            PacketDecision::Untrusted
        );
        assert_eq!(
            packet_decision(2, 110, 151, 0, || Some(150)),
            PacketDecision::Untrusted
        );
    }

    #[test]
    fn stereo_is_downmixed_and_integer_samples_are_normalized() {
        let frame = [0.5_f32.to_le_bytes(), (-0.25_f32).to_le_bytes()].concat();
        assert_eq!(mono(&frame, 4, SampleFormat::F32), 0.125);
        assert_eq!(mono(&i16::MIN.to_le_bytes(), 2, SampleFormat::I16), -1.0);
        let frame = [f32::NAN.to_le_bytes(), 0.5_f32.to_le_bytes()].concat();
        assert_eq!(mono(&frame, 4, SampleFormat::F32), 0.25);
    }
}
