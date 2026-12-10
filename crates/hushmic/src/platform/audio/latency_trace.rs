//! Optional lock-free stage-level QPC latency tracing for diagnostics/CLI benchmarks.

use std::{
    fs::File,
    io::{BufWriter, Write},
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use ringbuf::{
    traits::{Consumer, Producer, Split},
    HeapCons, HeapProd, HeapRb,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

const CHANNEL_CAPACITY: usize = 16_384;

#[derive(Clone, Copy, Debug)]
pub enum TraceKind {
    Pump,
    Dsp,
    Render,
}

impl TraceKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pump => "pump",
            Self::Dsp => "dsp",
            Self::Render => "render",
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct TraceEvent {
    kind: TraceKind,
    seq: u64,
    qpc_a_100ns: u64,
    qpc_b_100ns: u64,
    val1: i64,
    val2: i64,
    val3: i64,
    val4: i64,
    val5: i64,
}

#[derive(Clone, Copy)]
pub struct QpcTimer {
    freq: u64,
}

impl QpcTimer {
    pub fn new() -> Result<Self, String> {
        let mut freq = 0i64;
        unsafe { QueryPerformanceFrequency(&mut freq) }
            .map_err(|e| format!("reading QPC frequency for latency trace: {e}"))?;
        if freq <= 0 {
            return Err("invalid non-positive QPC frequency".into());
        }
        Ok(Self { freq: freq as u64 })
    }

    #[inline]
    pub fn now_100ns(&self) -> u64 {
        let mut counter = 0i64;
        let _ = unsafe { QueryPerformanceCounter(&mut counter) };
        ((counter.max(0) as u128) * 10_000_000 / (self.freq as u128)) as u64
    }
}

pub struct TraceSender {
    producer: HeapProd<TraceEvent>,
    timer: QpcTimer,
    dropped: Arc<AtomicBool>,
}

impl TraceSender {
    #[inline]
    pub fn now_100ns(&self) -> u64 {
        self.timer.now_100ns()
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &mut self,
        kind: TraceKind,
        seq: u64,
        qpc_a_100ns: u64,
        qpc_b_100ns: u64,
        val1: i64,
        val2: i64,
        val3: i64,
        val4: i64,
        val5: i64,
    ) {
        let event = TraceEvent {
            kind,
            seq,
            qpc_a_100ns,
            qpc_b_100ns,
            val1,
            val2,
            val3,
            val4,
            val5,
        };
        if self.producer.try_push(event).is_err() {
            self.dropped.store(true, Ordering::Relaxed);
        }
    }
}

pub struct LatencyTrace {
    timer: QpcTimer,
    consumers: Arc<Mutex<Vec<HeapCons<TraceEvent>>>>,
    dropped: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    writer: Option<JoinHandle<()>>,
}

impl LatencyTrace {
    pub fn create(path: &Path) -> Result<Self, String> {
        let timer = QpcTimer::new()?;
        let file = File::create(path)
            .map_err(|e| format!("creating latency trace CSV {}: {e}", path.display()))?;
        let mut writer = BufWriter::with_capacity(64 * 1024, file);
        writeln!(
            writer,
            "kind,seq,qpc_a_100ns,qpc_b_100ns,val1,val2,val3,val4,val5"
        )
        .map_err(|e| format!("writing latency trace header: {e}"))?;

        let consumers: Arc<Mutex<Vec<HeapCons<TraceEvent>>>> = Arc::new(Mutex::new(Vec::new()));
        let dropped = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));

        let thread_consumers = consumers.clone();
        let thread_stop = stop.clone();
        let handle = thread::Builder::new()
            .name("hushmic-trace-writer".into())
            .spawn(move || {
                while !thread_stop.load(Ordering::Acquire) {
                    drain_all(&thread_consumers, &mut writer);
                    thread::sleep(Duration::from_millis(10));
                }
                drain_all(&thread_consumers, &mut writer);
                let _ = writer.flush();
            })
            .map_err(|e| format!("spawning latency trace writer: {e}"))?;

        Ok(Self {
            timer,
            consumers,
            dropped,
            stop,
            writer: Some(handle),
        })
    }

    pub fn sender(&self) -> TraceSender {
        let (producer, consumer) = HeapRb::<TraceEvent>::new(CHANNEL_CAPACITY).split();
        if let Ok(mut guard) = self.consumers.lock() {
            guard.push(consumer);
        }
        TraceSender {
            producer,
            timer: self.timer,
            dropped: self.dropped.clone(),
        }
    }
}

impl Drop for LatencyTrace {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.writer.take() {
            let _ = handle.join();
        }
        if self.dropped.load(Ordering::Relaxed) {
            eprintln!("warning: latency trace ring overflowed; some trace events were dropped");
        }
    }
}

fn drain_all(consumers: &Mutex<Vec<HeapCons<TraceEvent>>>, writer: &mut BufWriter<File>) {
    if let Ok(mut guard) = consumers.lock() {
        for consumer in guard.iter_mut() {
            while let Some(ev) = consumer.try_pop() {
                let _ = writeln!(
                    writer,
                    "{},{},{},{},{},{},{},{},{}",
                    ev.kind.as_str(),
                    ev.seq,
                    ev.qpc_a_100ns,
                    ev.qpc_b_100ns,
                    ev.val1,
                    ev.val2,
                    ev.val3,
                    ev.val4,
                    ev.val5
                );
            }
        }
    }
}
