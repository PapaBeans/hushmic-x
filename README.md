# HushMic-X (Cross-Platform HushMic Fork)

Independent cross-platform fork of [Fovty/HushMic](https://github.com/Fovty/HushMic) ([PapaBeans/hushmic-x](https://github.com/PapaBeans/hushmic-x)) delivering real-time microphone noise suppression, speaker cleaning, and offline recording denoising on both **Windows** and **Linux** from a single unified Rust workspace powered by [DPDFNet](https://github.com/ceva-ip/DPDFNet) on CPU. Audio stays local on your machine.

Download prebuilt installers from [GitHub Releases](https://github.com/PapaBeans/hushmic-x/releases).

## Platform Status (`v1.0.0-beta.2`)

- **Windows (`x86_64`)**: Current pre-release (`v1.0.0-beta.2`, `785` automated tests passing). Runs a low-latency WASAPI (`IAudioClient3` + MMCSS) route with tray-resident background filtering (closing the window keeps filtering running; **Quit HushMic** exits), Output Gain (`0..=24 dB`), Mic Check with bounded 10-second Replay retention, Speakers, Files, embedded multi-size taskbar icons (`16–256 px`), `hushmic status --json`, and a path-remapped Inno Setup `.exe` installer.
- **Linux (`x86_64` / `.deb`)**: Workspace builds, unit tests (`1,198` passed, `2` ignored), and `.deb` packaging were verified in **WSL / Ubuntu 22.04 Docker only** (not yet tested on native Linux desktop PipeWire audio). The `v1.0.0-beta.2` GitHub release ships the Windows installer only; native Linux testing feedback and bug reports are welcome.

## Features

- **Real-time microphone cleaning (Live)**: Attenuates keyboard clatter, fan hum, and background speech with ONNX Runtime (`dpdfnet8_48khz_hr` Quality / `dpdfnet2_48khz_hr` Light) and optional Ceva native AVX2/AVX-VNNI C runtime on Linux.
- **Per-microphone Output Gain (`0..=24 dB`)**: Ramped post-denoiser boost saved per device with live peak clipping feedback.
- **Speakers output cleaning**: Filters incoming playback audio routed through a dedicated virtual sink/cable.
- **Mic Check**: Built-in level probe and 10-second A/B Replay comparing raw and cleaned audio. Leaving Live/setup or minimizing drops the buffered Replay audio while filtering keeps running.
- **Files**: Batch offline audio/video denoising in pure Rust (WAV, FLAC, MP3, AAC, Vorbis, ALAC, Opus with `--features opus`) plus FFmpeg multitrack `Clean` / `Mix` / `Keep` / `Omit` processing.
- **OS Backends**:
  - **Linux**: PipeWire / WirePlumber + `dpdfnet-ladspa` plugin + `hushmic-shm` shared memory + `ksni`/`zbus` desktop integration.
  - **Windows**: Low-latency WASAPI (`IAudioClient3` + MMCSS + `lead=720`), push-based `tray-icon` message loop without a hidden render window, Win32 Registry/Job Objects, WinRT notifications, and opt-in VB-CABLE setup.

## Workspace Layout

| Crate | Purpose |
| --- | --- |
| [`crates/hushmic`](crates/hushmic) | Cross-platform UI, CLI, daemon/runtime orchestration, Live, Speakers, Mic Check, Files, and Settings |
| [`crates/hushmic-core`](crates/hushmic-core) | Shared domain types, ramped Output Gain DSP, child process lifetime management, multitrack media planning |
| [`crates/hushmic-denoiser`](crates/hushmic-denoiser) | DPDFNet ONNX Runtime & native CPU denoiser, STFT/attenuation/voice-hold state machines |
| [`crates/hushmic-shm`](crates/hushmic-shm) | Linux lock-free shared-memory ring/meter/control IPC |
| [`crates/dpdfnet-ladspa`](crates/dpdfnet-ladspa) | Linux LADSPA plugin loaded by PipeWire filter chains |

## Building & Packaging

### Windows (`x86_64-pc-windows-msvc`)

1. Provision pinned models and ONNX Runtime DLL:
   ```powershell
   .\scripts\setup-assets-windows.ps1
   ```
2. Build, test, and package the path-remapped Inno Setup installer (`windows-installer/dist/HushMic-Windows-Setup.exe`):
   ```powershell
   cargo test --locked --release --target x86_64-pc-windows-msvc --workspace --lib --features hushmic/speakers
   cargo test --locked --release --target x86_64-pc-windows-msvc -p hushmic --features speakers --test help_cli --test windows_icon
   .\windows-installer\Build.ps1
   ```
   `Build.ps1` remaps local source and toolchain paths and rejects embedded Windows user profile paths before compiling the installer. See [windows-installer/README.md](windows-installer/README.md) for VB-CABLE Pack 46 staging details and offline builds.

### Linux (`x86_64-unknown-linux-gnu`)

1. Provision Linux models and shared library:
   ```bash
   ./scripts/setup-assets.sh
   ```
2. Build, test, or create a Debian/Ubuntu `.deb` package (`dist/hushmic_amd64.deb`):
   ```bash
   cargo test --workspace --lib --features hushmic/speakers
   ```
   Or build and test inside the reproducible Ubuntu 22.04 Docker container from Windows PowerShell:
   ```powershell
   .\packaging\Build-Deb.ps1
   ```

## Documentation & Localization

- [Usage Guide](docs/usage.md) · [Linux Install Guide](docs/install.md) · [Headless / Service Mode](docs/headless.md) · [Troubleshooting](docs/troubleshooting.md)
- [Windows Usage & Troubleshooting](docs/windows.md) · [Windows Installer Notes](windows-installer/README.md)
- [Translations](TRANSLATING.md)

## License & Attribution

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option. Independent cross-platform fork derived from [Fovty/HushMic](https://github.com/Fovty/HushMic); includes DPDFNet models and C runtime by [Ceva](https://github.com/ceva-ip/DPDFNet) (Apache-2.0).
