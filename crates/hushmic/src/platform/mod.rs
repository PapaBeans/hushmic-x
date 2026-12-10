//! Windows-specific platform integration seams.

#[cfg(target_os = "windows")]
pub mod audio;
#[cfg(target_os = "windows")]
pub mod desktop;
#[cfg(target_os = "windows")]
pub mod runtime;

use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::Command;

/// Resolved asset paths on Windows (models and ONNX Runtime DLL).
#[derive(Clone, Debug)]
pub struct Paths {
    pub model_dir: PathBuf,
    pub dylib: PathBuf,
}

impl Paths {
    pub fn resolve() -> Self {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(PathBuf::from));
        let model_dir = std::env::var_os("HUSHMIC_MODEL_DIR")
            .or_else(|| std::env::var_os("HUSHMIC_MODELS"))
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .or_else(|| {
                exe_dir
                    .as_ref()
                    .map(|d| d.join("assets").join("models"))
                    .filter(|p| p.is_dir())
            })
            .or_else(|| {
                let p = PathBuf::from("assets").join("models");
                p.is_dir().then_some(p)
            })
            .unwrap_or_else(|| {
                exe_dir
                    .as_ref()
                    .map(|d| d.join("assets").join("models"))
                    .unwrap_or_else(|| PathBuf::from("assets/models"))
            });
        let dylib = std::env::var_os("HUSHMIC_ONNXRUNTIME_LIB")
            .map(PathBuf::from)
            .filter(|p| p.is_file())
            .or_else(|| {
                exe_dir
                    .as_ref()
                    .map(|d| d.join("assets").join("lib").join("onnxruntime.dll"))
                    .filter(|p| p.is_file())
            })
            .or_else(|| {
                exe_dir
                    .as_ref()
                    .map(|d| d.join("onnxruntime.dll"))
                    .filter(|p| p.is_file())
            })
            .or_else(|| {
                let p = PathBuf::from("assets").join("lib").join("onnxruntime.dll");
                p.is_file().then_some(p)
            })
            .unwrap_or_else(|| {
                exe_dir
                    .as_ref()
                    .map(|d| d.join("onnxruntime.dll"))
                    .unwrap_or_else(|| PathBuf::from("onnxruntime.dll"))
            });
        Paths { model_dir, dylib }
    }
}

/// Spawn command pointing at the current executable.
pub fn current_exe_command() -> Command {
    match std::env::current_exe() {
        Ok(exe) => Command::new(exe),
        Err(_) => Command::new("hushmic.exe"),
    }
}

/// Default diagnostics log path on Windows (`%APPDATA%/HushMic/diagnostics.log`).
pub fn log_path() -> PathBuf {
    crate::config::Config::path().with_file_name("diagnostics.log")
}

/// Return a formatted `--doctor` report and whether the environment is healthy.
pub fn doctor_report() -> (String, bool) {
    let paths = Paths::resolve();
    let mut problems = 0usize;
    let model_ok = paths.model_dir.is_dir();
    if !model_ok {
        problems += 1;
    }
    let dylib_ok = paths.dylib.is_file();
    if !dylib_ok {
        problems += 1;
    }
    let mut out = format!(
        "hushmic diagnostics\nHushMic {} (Windows x86_64)\nConfig: {}\nModels: {} (exists={model_ok})\nONNX Runtime: {} (exists={dylib_ok})\n",
        env!("CARGO_PKG_VERSION"),
        crate::config::Config::path().display(),
        paths.model_dir.display(),
        paths.dylib.display(),
    );
    #[cfg(target_os = "windows")]
    {
        match audio::devices::cable_health() {
            audio::devices::CableHealth::Ready(pair) => {
                let _ = writeln!(
                    out,
                    "VB-CABLE: ready (capture={}, render={}, adapter={})",
                    pair.capture_id, pair.render_id, pair.adapter_id
                );
            }
            audio::devices::CableHealth::RegisteredNoPair => {
                problems += 1;
                let _ = writeln!(out, "VB-CABLE: registered, usable endpoint pair missing");
            }
            audio::devices::CableHealth::NotInstalled => {
                problems += 1;
                let _ = writeln!(out, "VB-CABLE: not installed");
            }
            audio::devices::CableHealth::Error(e) => {
                problems += 1;
                let _ = writeln!(out, "VB-CABLE: error ({e})");
            }
        }
        match audio::devices::enumerate_microphones() {
            Ok(mics) => {
                let _ = writeln!(out, "Microphones ({}):", mics.len());
                for m in &mics {
                    let _ = writeln!(out, "  {} — {}", m.description, m.name);
                }
            }
            Err(e) => {
                problems += 1;
                let _ = writeln!(out, "Microphones: error ({e})");
            }
        }
    }
    if problems == 0 {
        let _ = writeln!(out, "no problems found");
    } else {
        let _ = writeln!(out, "{problems} problem(s) found");
    }
    (out, problems == 0)
}

/// Return a diagnostics summary for `--doctor` / "Copy diagnostics".
pub fn diagnostics_report() -> String {
    doctor_report().0
}
