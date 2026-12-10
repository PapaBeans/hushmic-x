//! Per-hop inference timing probe. Set HUSHMIC_MODEL_PATH, optionally
//! HUSHMIC_BENCH_FLAC for real 48 kHz mono input (otherwise zeroes), and
//! HUSHMIC_BENCH_LOAD_THREADS to add background CPU load.

use hushmic_denoiser::{Denoiser, HOP};
use std::hint::black_box;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Instant;

fn percentile(sorted: &[f64], p: f64) -> f64 {
    sorted[((sorted.len() - 1) as f64 * p).ceil() as usize]
}

fn main() {
    if std::env::var("ORT_DYLIB_PATH").is_err() {
        let runtime = if cfg!(target_os = "windows") {
            "onnxruntime.dll"
        } else if cfg!(target_os = "macos") {
            "libonnxruntime.dylib"
        } else {
            "libonnxruntime.so"
        };
        let bundled = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../assets/lib")
            .join(runtime);
        if bundled.exists() {
            hushmic_denoiser::init_runtime(&bundled).unwrap();
        }
    }
    let model = std::env::var("HUSHMIC_MODEL_PATH").unwrap();
    let mut eng = Denoiser::from_file(&model).unwrap();
    let audio: Vec<f32> = match std::env::var("HUSHMIC_BENCH_FLAC") {
        Ok(path) => {
            let mut reader = claxon::FlacReader::open(path).expect("open HUSHMIC_BENCH_FLAC");
            let info = reader.streaminfo();
            assert_eq!(info.sample_rate, 48_000, "benchmark FLAC must be 48 kHz");
            assert_eq!(info.channels, 1, "benchmark FLAC must be mono");
            assert_eq!(info.bits_per_sample, 16, "benchmark FLAC must be int16");
            reader
                .samples()
                .map(|sample| sample.expect("FLAC sample") as f32 / 32768.0)
                .collect()
        }
        Err(_) => vec![0.0; HOP],
    };
    assert!(!audio.is_empty(), "benchmark audio must not be empty");
    let load_threads = std::env::var("HUSHMIC_BENCH_LOAD_THREADS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    let running = Arc::new(AtomicBool::new(true));
    let workers: Vec<_> = (0..load_threads)
        .map(|_| {
            let running = Arc::clone(&running);
            thread::spawn(move || {
                let mut value = 0.5f64;
                while running.load(Ordering::Relaxed) {
                    value = (value * 1.0000001 + 0.1).fract();
                    black_box(value);
                }
            })
        })
        .collect();
    let mut pos = 0usize;
    let mut input = [0f32; HOP];
    let mut fill_input = |hop: &mut [f32; HOP]| {
        for sample in hop {
            *sample = audio[pos];
            pos = (pos + 1) % audio.len();
        }
    };
    let mut out = [0f32; HOP];
    for _ in 0..50 {
        fill_input(&mut input);
        eng.process_hop(&input, &mut out).unwrap();
    } // warmup
    let mut times = Vec::with_capacity(2000);
    for _ in 0..2000 {
        fill_input(&mut input);
        let t = Instant::now();
        eng.process_hop(&input, &mut out).unwrap();
        times.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    running.store(false, Ordering::Relaxed);
    for worker in workers {
        worker.join().unwrap();
    }
    times.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p50 = percentile(&times, 0.50);
    let p95 = percentile(&times, 0.95);
    let p99 = percentile(&times, 0.99);
    let mean = times.iter().sum::<f64>() / times.len() as f64;
    let over_budget = times.iter().filter(|&&time| time > 10.0).count();
    let audio_name = std::env::var("HUSHMIC_BENCH_FLAC").unwrap_or_else(|_| "sine".into());
    println!(
        "model={} audio={} load_threads={} hops={}",
        model,
        audio_name,
        load_threads,
        times.len()
    );
    println!(
        "mean={mean:.3} ms p50={p50:.3} ms p95={p95:.3} ms p99={p99:.3} ms max={:.3} ms >10ms={over_budget}/{} budget=10 ms RTF_p95={:.3}",
        times[times.len() - 1],
        times.len(),
        p95 / 10.0
    );
}
