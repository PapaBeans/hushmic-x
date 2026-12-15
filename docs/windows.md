# Windows usage and troubleshooting

This is the Windows companion to [Usage](usage.md), [Installation notes](install.md) and [Troubleshooting](troubleshooting.md). Those pages describe the Linux build, which is based on PipeWire. The Windows build uses WASAPI, a VB-Audio virtual cable and an Inno Setup installer, so the device names, routing steps and a few commands are different. The behaviour below was checked against the Windows code paths in `v1.0.0-beta.2`.

All commands in this page are run from PowerShell in the folder that holds `hushmic.exe` (by default `%LOCALAPPDATA%\Programs\HushMic`, unless you chose another folder during setup).

## Install and first launch

Download `HushMic-Windows-Setup.exe` from [GitHub Releases](https://github.com/PapaBeans/hushmic-x/releases) and run it. Installation is per user.

- **Visual C++ runtime.** HushMic needs the Microsoft Visual C++ 2015-2022 Redistributable **x64** to load ONNX Runtime. Setup detects it and shows a notice when it is missing, but does not install or update that system-wide component. If you see the notice, install the official [x64 redistributable](https://aka.ms/vs/17/release/vc_redist.x64.exe) before launching HushMic. The installer also keeps a detailed log and appends its prerequisite checks to `%TEMP%\HushMic-setup.log` (including silent runs).
- **VB-CABLE is optional.** A default-off checkbox in setup lets you install the base VB-CABLE driver using VB-Audio's own setup program and Windows elevation. HushMic verifies the pinned Pack 46 archive and its signatures before staging it, and never runs the vendor installer silently (silent HushMic installer runs skip optional VB-CABLE setup). VB-CABLE is donationware; the notice in `VBCABLE-NOTICE.txt` is preserved. If you skip or cancel it, rerun the HushMic installer later and tick the checkbox. Before upgrading or uninstalling, setup checks for any running `hushmic` process and refuses to replace or remove files if one is found or if the check is uncertain: choose **Quit HushMic** from the system tray menu and close any HushMic console, then retry. Uninstalling HushMic removes its own files, shortcuts and the `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\HushMic` autostart entry (when unchanged), while leaving the shared VB-CABLE driver and your config folder intact.
- **First-launch warning.** These builds are not Authenticode-signed (there is no signing step in the Windows build), so Windows SmartScreen or Microsoft Defender may warn the first time you run the installer or `hushmic.exe`. Only run binaries you obtained from the official Releases page; check the publisher and the file hash before choosing to run them anyway.
- **Setup guide.** Open **HushMic** from the Start menu. The setup guide walks through **Microphone**, **Hear it work** and **Use it in your apps**, finishing with **Done** (there is no dedicated VB-CABLE check step; if VB-CABLE is missing, the stopped notice appears and points to diagnostics). Reopen it from **Setup guide** in the system tray menu, from **HushMic Setup Guide** in the Start menu, or with `hushmic.exe --setup`. Its last step says to pick "HushMic" in your apps; on Windows the device to pick is **CABLE Output**.

When the tray icon is active (the default), closing the window (**X**, **Alt+F4** or **Ctrl+W**) or choosing **Hide to tray** in the tray menu closes the window and hides HushMic to the system tray while live audio filtering (and any active file-cleaning jobs) keep running. **Show HushMic** (or a left click on the tray icon) reopens or focuses the window; minimizing the window keeps its taskbar button while pausing live UI meters. **Turn off HushMic** under **More** (or **Microphone mode › Off** in the tray) stops the audio route while keeping the tray app running. To exit completely and stop capture, choose **Quit HushMic** from the tray menu (or **More › Quit HushMic** / **Ctrl+Q** in the window). If file-cleaning jobs are running or unsaved, **Quit HushMic** reopens the window on **Files** to confirm; in the window, **Quit HushMic** and **Turn off HushMic** also prompt if an app is actively using HushMic. Closing the window only quits HushMic when `tray = false` (or the tray icon could not be created).

## Live: choose a microphone, route to your apps

1. On **Live**, open **Microphone** and choose your physical microphone, or **System default** to follow Windows' default input. The list contains physical WASAPI capture endpoints only: VB-CABLE virtual endpoints are deliberately hidden so HushMic cannot capture its own output and create a feedback loop.
2. If HushMic is off, select **Turn on HushMic**, and make sure noise suppression is enabled. HushMic captures at your microphone's Windows shared-mode mix rate (resampling to 48 kHz when needed) through a low-latency WASAPI shared-mode stream (`IAudioClient3` when the device supports it, with a standard `IAudioClient` fallback on both capture and render) and registers its capture, DSP and render threads with the MMCSS **Pro Audio** task.
3. In Discord, Teams, Zoom, OBS or any other app, select **CABLE Output** as the microphone. HushMic sends the cleaned signal to a verified VB-CABLE pair; HushMic itself does **not** change Windows' default input or output, so you must pick the cable in each app.

HushMic identifies cable endpoints by their Windows PnP hardware ID `VBAudioVACWDM`, not by their friendly name, so renaming them is safe. Only base VB-CABLE from Pack 46 is supported; other VB-Audio cable variants are refused rather than routed through.

Use **Mute** to silence the route, and **More › Turn off HushMic** (or tray **Microphone mode › Off**) to turn it off (**Stop** only stops a 10-second Replay playback). Directly on **Live**, **Output gain** sets the level sent to VB-CABLE: 0 to +24 dB (in 0.5 dB steps), starting at 0 dB and saved separately for each microphone. Speak at your normal and loudest levels while watching the **Output gain** row (and the **What apps hear** lane); if **Clipping** appears next to the dB readout, lower the gain. Changes are applied live with a 10 ms ramp.

## Speakers

**Speakers** filters audio coming from apps before it reaches your headphones. Open **Speakers**, choose your physical speaker or headset under **Play to** (or leave it on **System default**) and turn on **Speaker cleaning**. In the app whose sound you want filtered, select **CABLE Input** (the stock VB-CABLE render endpoint) as the output, even though the shared UI copy refers to "HushMic Speakers".

Live and Speakers each reserve exclusive use of a verified cable adapter, and only base VB-CABLE (`VBAudioVACWDM`) is supported (non-base VB-Audio cable variants are rejected by the driver check). Although the installer notes suggest using a second VB-Audio cable pair, the Speakers page does not expose a virtual cable selector and both routes automatically use the single verified base pair. Whenever HushMic is on and any physical microphone is connected, Live starts automatically (even in **Pass through** or **Mute**) and acquires the cable lock first, while turning HushMic off (**Off** / **Turn off HushMic**) disables Speakers as well. As a result, Speakers cannot run concurrently with Live in `v1.0.0-beta.2`, and on a machine with a physical microphone present it stays blocked (**HushMic Speakers can’t start.**, logged internally as `This virtual cable is already in use by HushMic. Select a separate cable or stop the other route.`). It can only acquire the cable when no physical microphone is available.

The Speakers page warns of roughly 90 ms of extra delay, so it is meant for music, calls and recordings rather than latency-critical monitoring.

## What carries over from the Linux guides

The same shared code drives the window, so the explanations in [usage.md](usage.md) apply unless noted here:

- **Modes** — noise suppression off, the four strengths, **Mute**, **Turn off HushMic** and **Quit HushMic** work as described in [usage.md#modes](usage.md#modes). Mute silences HushMic's virtual microphone only; an app capturing your physical mic directly still hears you.
- **Stay on my voice** (`voice_hold`) is the same setting under Settings › Noise suppression. It applies to the live microphone only, not to Files.
- **Mic Check** and the Live **Replay the last 10 seconds** view share their UI and state/mixer logic with Linux, while Windows uses a WASAPI capture and playback backend (with no PipeWire fallback). Replay taps HushMic's live DSP buffer, so the Live route must be running, and plays back through the Windows default output device rather than VB-CABLE (make sure Windows' default output is not set to **CABLE Input**); the first-run level check uses its own short WASAPI capture. Replay only buffers audio while **Live** or Setup step 2 (**Hear it work**) is open and visible (nothing is buffered in the background); leaving those screens, minimizing the window or closing it to the tray immediately drops and zeroes the buffered 10-second Replay audio while live filtering keeps running. The `hushmic miccheck` terminal command is not available on Windows (see below).
- **Files** works as described in [usage.md#files](usage.md#files). Without FFmpeg, the pure-Rust decoder opens, cleans and plays WAV, AIFF, CAF, FLAC, ALAC, MP3, AAC/M4A, Vorbis and the first audio track of standard MP4/MOV/MKV videos (saving WAV as WAV, other audio formats as FLAC and videos as audio-only FLAC; HE-AAC falls back to its AAC-LC core). Putting `ffmpeg.exe` and `ffprobe.exe` in the **same directory** on `PATH` adds original-format export (including the video picture and subtitles), **Opus** input (Windows release builds do not enable `--features opus`), full-rate HE-AAC and uncommon codecs, and multitrack selection (picking which audio track to clean in the UI while copying the remaining tracks unchanged, or `--track N|all` in `hushmic clean`). Restart HushMic after changing `PATH`.
- **Settings** covers startup, appearance, noise suppression, files, tray and per-microphone profiles (per-mic **Output gain** lives on **Live**, not Settings). Autostart is stored in the registry (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run\HushMic`) and starts `hushmic.exe --tray`. **Use HushMic as the default microphone** is not offered on Windows. **Model engine** (Automatic / ONNX Runtime) is shown under **Settings › Advanced**, but has no effect on Windows: the native C engine is Linux x86-64 only, so both Live and Files always use ONNX Runtime. Toggling **Show tray icon** takes effect on the next launch, and if `tray = false` in config, launching with `--tray` still opens the window. The Shortcuts page shows a "this desktop doesn't let apps register shortcuts" panel: the Win32 hotkey code exists but is not started by this build, so there are no global hotkeys and the suggested `hushmic toggle …` and `hushmic mode …` commands are unavailable on Windows.
- **The tray icon and menu** cover the same states and actions as on Linux, with Windows labels: **Show HushMic**, **Hide to tray** (disabled when the window is already hidden), **Setup guide**, a **Microphone mode** submenu (**Suppress noise**, **Pass through**, **Mute**, **Off**), **Microphone** (**System default**, connected physical microphones and previously seen disconnected microphones as disabled `<name> (unavailable)` slots), **Denoising model** (Quality / Light), **Strength** (Gentle / Medium / Strong / Maximum) and **Quit HushMic**. Active submenu choices are marked with `✓`. `tray = false` hides the icon; the **Tray icon** (Auto / Color / Monochrome) choice is displayed but has no effect on Windows, which always uses the bundled colored icons. See [headless.md](headless.md) for the general explanation of the flags.

The Linux-specific parts of the docs do **not** apply here: PipeWire and WirePlumber, the LADSPA plugin in EasyEffects, PulseAudio, desktop portals, systemd units, and the automatic light-model/passthrough fallback under CPU pressure. On Windows, choose **Light** in Settings yourself if the Quality model costs too much CPU.

## Command line on Windows

Windows has a separate entry point with its own, smaller command set. These commands work:

| command | what it does |
|---------|--------------|
| `hushmic.exe --help`, `-h`, `help` | command list and per-command help |
| `hushmic.exe --version`, `-V`, `version` | version, config path, model dir and ONNX DLL path |
| `hushmic.exe --doctor` | print a diagnostics report; exit 1 if it finds a problem |
| `hushmic.exe status [--json]` | check whether HushMic is running via the single-instance mutex (does not check audio health) |
| `hushmic.exe cable-status` | check the VB-CABLE pair (see below) |
| `hushmic.exe config …` | `config`, `config get/set`, `config path` (offline; `config set autostart true\|false` immediately updates the `Run` registry value) |
| `hushmic.exe devices [--json]`, `devices outputs [--json]` | list physical WASAPI microphones usable as `mic`, or physical render outputs usable as `speakers.output` |
| `hushmic.exe clean FILE… [OPTIONS]` | offline denoising without the window (see [usage.md#from-a-terminal](usage.md#from-a-terminal)) |

Launch flags `--tray` (start in the tray), `--headless` (run without a tray icon or window) and `--setup` (open the setup guide) cannot be combined with other mode flags; a second normal or `--setup` launch wakes the existing window and exits **0**. `hushmic.exe status` prints `hushmic is running (audio health not checked)` (or `{"running":true}`) on stdout and exits **0** when running, or prints `hushmic is not running (start hushmic first)` on stderr (plus `{"running":false}` on stdout with `--json`) and exits **2** when stopped.

`hushmic.exe config path` prints the real config location; on Windows this is usually `%APPDATA%\hushmic\hushmic\config\config.toml`. Do not use the `~/.config/hushmic/config.toml` path from the Linux docs.

The installed `hushmic.exe` is a GUI-subsystem executable, so when you run a command in PowerShell its printed text may not appear in the console. The exit code is still available as `$LASTEXITCODE`; redirect output to a file (`hushmic.exe --doctor > doctor.txt`) or use **Copy diagnostics** in Settings to read the report.

Several commands from the Linux guide are **not usable** on Windows:

- `mode`, `toggle`, `unmute-to`, `quit`, `watch`, `refresh`, `retry`, `miccheck`, `notice`, `profile`, `shortcuts setup` and `speakers` are recognised and validate their arguments first (invalid arguments exit **1**). Because Windows has no CLI control socket, when HushMic **is running** they print `hushmic: '<cmd>' control is unavailable on Windows. Use the window or tray menu.` to stderr and exit **1**; when **stopped** they print `hushmic is not running ('<cmd>' control is unavailable on Windows; use the window or tray menu)` to stderr and exit **2**.
- `service install|uninstall` is Linux/systemd only; on Windows it is an unknown command.
- `open-files` is not supported yet; add recordings from the Files page or use `clean`.
- `--enable-once` is accepted but does not implement the Linux "hold the mic until terminated" behaviour.

Exit codes: `0` success (including `status` while running, or a second normal or `--setup` launch that wakes the existing window); `1` usage error, failed command, `cable-status` `not-installed`, or an unavailable control command while running; `2` `status` or an unavailable control command while stopped, or a `cable-status` detection error; `3` `cable-status` `registered-no-pair`, or a second `--tray`, `--headless` or `--enable-once` launch while already running.

### `cable-status`

`hushmic.exe cable-status` takes no arguments (and is not listed in `--help`, so `cable-status --help` and `help cable-status` exit **1**). It checks WASAPI endpoint enumeration, driver registration and the PnP hardware IDs of a capture/render pair, and prints one word on stdout (or an error on stderr):

| exit code | output | meaning | what to do |
| --- | --- | --- | --- |
| 0 | `ready` | a verified VB-CABLE pair is available | nothing |
| 1 | `not-installed` | the base cable is reliably absent | rerun the installer with the VB-CABLE checkbox, or install VB-CABLE from VB-Audio |
| 2 | *(error text on stderr)* | detection failed / state uncertain | check Windows audio devices, then run the check again |
| 3 | `registered-no-pair` | the adapter is registered but its endpoints are missing, disabled or awaiting restart | enable the devices or restart Windows, then check Windows audio defaults |

After the VB-Audio installer closes, 0 means ready, 1 means cancelled or not installed, 2 means uncertain, and 3 means a restart or device enablement is still pending.

### `--doctor`

`hushmic.exe --doctor` prints to stdout only and does not write a report file. It lists the version, config path, model directory and ONNX DLL path with existence flags, the VB-CABLE health line, and each physical microphone by name and ID, ending with `no problems found` or `N problem(s) found`. It exits 1 if any check fails. The same text is available from **Copy diagnostics** in Settings › About.

The doctor does **not** check the VC++ runtime, driver signatures, latency or Windows audio defaults; check those separately as described below.

## Troubleshooting

### Windows SmartScreen or Defender blocks the first launch

The Windows binaries are not Authenticode-signed, so a fresh download can trigger a SmartScreen or Defender warning. Confirm that the file came from the official [Releases](https://github.com/PapaBeans/hushmic-x/releases) page, check its hash if you can, and only then choose to run it. The installer's prerequisite checks are logged in `%TEMP%\HushMic-setup.log`.

### Setup warned that the VC++ runtime is missing

Install the Microsoft Visual C++ 2015-2022 Redistributable **x64** from <https://aka.ms/vs/17/release/vc_redist.x64.exe>, then launch HushMic again. Setup deliberately does not install system-wide Microsoft components.

### `cable-status` is not 0

Use the table above. Code 1 means the driver is absent; code 3 usually means the VB-Audio setup needs a restart or its endpoints are disabled in **Device Manager**. After any cable install or restart, check Windows' playback and recording device settings again: HushMic does not change Windows defaults for you.

### My app still does not hear HushMic

- Select **CABLE Output** as the microphone in the app, not your physical microphone.
- Make sure the route is not stopped or muted, and that noise suppression is not turned off.
- Run `hushmic.exe cable-status`; an app cannot hear the route if the cable pair is not ready.
- Check the app's own input device setting: some apps remember the device by name and need to be switched again after a reinstall or restart.

### My microphone was unplugged, or I changed the Windows default

Windows has no OS device-removal notifications in HushMic: the runtime re-enumerates microphones and the default input about every 1.5 seconds, follows **System default** when that is selected, and reopens a stream that stops delivering packets for two seconds. An audio route failure triggers an immediate re-poll, retries after 1 second (2 seconds on startup errors), and clears retry backoff as soon as a usable microphone and cable route appear. If a specifically chosen microphone is unplugged, HushMic automatically falls back to Windows' default physical microphone (or the first physical microphone if the default is unavailable or has become a VB-CABLE endpoint) and automatically switches back when your chosen microphone is reconnected.

### Live and Speakers cannot both run

A verified base cable adapter (`VBAudioVACWDM`) can be reserved by only one route at a time, and the Windows build does not let you choose a separate pair for Speakers (nor are non-base VB-Audio cable variants accepted). Whenever HushMic is on and a physical microphone is present, Live acquires the cable automatically, and turning HushMic off stops Speakers as well. Speakers can only acquire the cable when no physical microphone is available.

### Latency and CPU

HushMic runs the DPDFNet models at 48 kHz (resampling capture or render streams whose shared-mode mix rate differs). The denoiser contributes 50 ms (a 10 ms STFT hop plus 40 ms of model context), and the Windows render clock primes 720 samples (15 ms) of lead on top of the device's own buffering. All three audio threads (capture, DSP and render) use MMCSS **Pro Audio** priority. Windows always uses ONNX Runtime on CPU (the native W7A8 C engine is Linux x86-64 only), where the Quality model (`dpdfnet8_48khz_hr`) takes roughly **0.3x real time** on one desktop core; these are informal measurements, not a guarantee. **Light** (`dpdfnet2_48khz_hr`) costs less CPU at some cost in suppression. Unlike Linux, the Windows build has no automatic light-model/passthrough fallback: choose **Light** in Settings if your machine struggles.

### Collecting a diagnostic report

Run `hushmic.exe --doctor` (redirect to a file if you cannot see console output) or use **Copy diagnostics** in Settings › About. Include the output, what you expected and what happened when you [open an issue](https://github.com/PapaBeans/hushmic-x/issues). The report contains no audio. Installer problems are recorded separately in `%TEMP%\HushMic-setup.log`.

## FAQ

**Does HushMic change my Windows default input or output?** No. Select **CABLE Output** in each calling or recording app yourself.

**Do I need VB-CABLE?** Only for Live or Speakers routing. Files works without it, and `--doctor` will report "VB-CABLE: not installed" as a problem; that is expected if you do not use those routes.

**Can I use Speakers and Live together?** Not in `v1.0.0-beta.2`: both routes target the same base `VBAudioVACWDM` cable pair, Live claims it automatically whenever HushMic is on and a physical microphone is connected, and turning HushMic off disables Speakers too.

**How do I leave HushMic running with the window closed?** Close the window (**X**, **Alt+F4** or **Ctrl+W**) or choose **Hide to tray** in the tray menu: live filtering keeps running in the background as long as the tray icon is enabled. Choose **Quit HushMic** to exit completely.

**Why can't I control HushMic from the terminal?** `hushmic.exe status [--json]` checks whether HushMic is running (exiting **0** when running and **2** when stopped), and offline commands like `config`, `devices`, `cable-status`, `--doctor` and `clean` work directly. Live-control commands such as `mode`, `toggle` and `quit` are unavailable because Windows has no CLI control channel; use the window or tray instead.

**Do I need FFmpeg?** Only for extra Files capabilities: pure-Rust decoding already handles WAV, AIFF, CAF, FLAC, ALAC, MP3, AAC/M4A, Vorbis and the first audio track of standard MP4/MOV/MKV videos (saving WAV as WAV and everything else as audio-only FLAC). Put `ffmpeg.exe` and `ffprobe.exe` in the same folder on `PATH` when you want original-format export, video picture/subtitles preserved, Opus input, full-rate HE-AAC or multitrack selection.

**Where are my settings?** `hushmic.exe config path` prints the file. Uninstalling HushMic removes the autostart registry entry (when unchanged) while leaving the VB-CABLE driver and your config folder in place; remove the config folder yourself if you want to forget the settings.
