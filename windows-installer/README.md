# Windows opt-in cable packaging

Use `Build.ps1` for releases. It remaps local source and dependency paths in
Rust diagnostics before packaging. The installer build rejects Windows user
profile paths in the application binary, including when using `-SkipRustBuild`.

This directory packages the Windows Live window and audio CLI as a preview installer. The
build downloads official Pack 46 and pinned inference assets, or accepts local
copies for an offline rebuild. Pack 46 is pinned by SHA-256
`BC44E8974191A5A2427D6C979E2DAB08DBB09925F3F435DFA2F0BA3E45B6EB90`. The
staging script checks that hash, verifies the VB-Audio setup signature and
Microsoft driver catalog signature independently, and checks the package's
base device identity and version. It never runs the vendor installer.

The installer bundles the DPDFNet-8 Quality and DPDFNet-2 Light models and
ONNX Runtime CPU x64 1.27.0. Quality is the default. The build verifies the
runtime release archive, DLL, and both models before compilation. License
texts and third-party notices are copied unmodified from the official runtime
package and Ceva's Apache-2.0 source package into `{app}\licenses`.

The installer detects whether the Microsoft Visual C++ 2015-2022 x64 runtime
is registered and informs the user if it is missing. It does not install or
update that system-wide dependency. The user can install Microsoft's official
[x64 redistributable](https://aka.ms/vs/17/release/vc_redist.x64.exe) before
launching HushMic. Setup always creates Inno's detailed log in the current
user's temp directory. The VC++ state and lifecycle preflight outcomes also
append to `%TEMP%\HushMic-setup.log`, including silent runs. Inno's detailed
uninstall log is enabled for removal through Apps and Features; direct
uninstaller runs can request one with `/LOG`.

The verified ZIP is staged under the ignored `staging/release-vendor`
directory. It remains intact;
do not repackage, patch, rename files inside, or alter the signed vendor
payload. The official [VB-Audio licensing page](https://vb-audio.com/Services/licensing.htm)
permits distributing base VB-CABLE as-is with an application and embedding it
in its installer, provided users can identify VB-Audio and have an opportunity
to donate or purchase a license. The wizard and `VBCABLE-NOTICE.txt` preserve
that notice. The ZIP’s readme says integration requires the author’s agreement
and links to the licensing page. Before publishing the bundle, confirm that
VB-Audio’s public grant covers the intended distribution. The grant is for the
base cable.

HushMic application installation is per-user. A default-off checkbox is
explicit opt-in to install the cable using the visible vendor UI and UAC.
Before replacing files or uninstalling, setup checks for running HushMic
processes. Choose **Quit HushMic** from the tray menu (or close any audio CLI
console) and retry. An uncertain process check also refuses
to continue; silent runs record the refusal and the retry instructions in
`%TEMP%\HushMic-setup.log`. The process check only queries the process list and
is read-only.
`hushmic.exe cable-status` returns 0 for a usable verified pair, 1
for reliable absence, 2 for detection failure, and 3 when the base adapter is
registered but incomplete, disabled, or awaiting restart. Only exit 1 proceeds
to a second immediate check and vendor launch. After the vendor closes, 0
means ready, 1 means it was cancelled or did not install, 2 means uncertain,
and 3 means a restart or device enablement is pending. Check Windows audio
defaults after the vendor install or restart. HushMic uninstall removes its
files and shortcuts. The cable stays available to other apps.

Build from PowerShell with Rust's x64 MSVC target (the repository's
`.windows-port-local/Enter-Toolchain.ps1` is used automatically when present;
`crates/hushmic/build.rs` generates the embedded `.res` directly without
requiring `rc.exe`) and Inno Setup 7.1.1. `Build.ps1` builds the x64 desktop and CLI executables,
stages and verifies Pack 46, and compiles `HushMic-Windows-Setup.exe`.

```powershell
.\windows-installer\Build.ps1 -Iscc 'C:\Path\To\ISCC.exe'
```

Omit `-Archive` for a clean build that downloads from VB-Audio's official
Pack 46 URL and checks the same SHA-256. Pass `-Iscc <path>` for another Inno
compiler; otherwise the script uses the workspace-local compiler at
`.windows-port-local/inno-compiler/ISCC.exe` or `ISCC.exe` on `PATH`. The
compiler binary is ignored workspace tooling, not installed system-wide by
this package script. The release artifact is written to
`windows-installer/dist/HushMic-Windows-Setup.exe`.

Open **HushMic** from the Start menu. On **Live**, choose your microphone,
check the VB-CABLE status, and select **Start**. Select **CABLE Output** as
the microphone in your calling or recording app. Use **Mute** to silence the
route and **Stop** to close it.

In **Settings → Microphone settings**, use **Output gain** to adjust the
microphone level sent to VB-CABLE. The range is 0 to +24 dB. The setting
starts at 0 dB and saves separately for each microphone. Lower it if
the clipping warning appears during loud speech.

**Speakers** filters app playback through a verified VB-Audio cable pair and
plays it on your selected physical output. Select the virtual endpoint shown
on the Speakers page in the sending app. Concurrent Live and Speakers
routing requires a separate VB-Audio cable pair for Speakers.

**Files** cleans recordings and video. FFmpeg and FFprobe on PATH enable
multitrack Clean, Mix, Keep, or Omit, original-format export, and playback
of formats beyond WAV. The installer supports direct WAV output.
Use **Settings** to change appearance, startup, model, strength, and keyboard
shortcuts. At sign-in, HushMic starts in the system tray. Choose **Show
HushMic** in the tray menu and minimize the window to keep its taskbar button.
Closing the window returns HushMic to the tray while filtering continues.
Choose **Quit HushMic** in that menu to exit the app and stop capture. Replay
keeps up to ten seconds of microphone audio in memory while **Live** or the
setup microphone test is open, and releases it when leaving the screen or
minimizing the window.

Run `hushmic.exe --doctor` and `hushmic.exe cable-status` to inspect endpoints
and VB-CABLE status, or verify driver installation, receiving-app routing, and
uninstall on a clean Windows environment.
