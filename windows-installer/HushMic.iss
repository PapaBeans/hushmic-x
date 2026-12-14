#define AppName "HushMic"
#define AppVersion "1.0.0-beta.2"
#define DesktopExe "hushmic.exe"
#define VendorZip "VBCABLE_Driver_Pack46.zip"

[Setup]
AppId={{B84B0F94-7026-4D18-A7FE-19B5F906E580}
AppName={#AppName}
AppVersion={#AppVersion}
AppPublisher=HushMic
DefaultDirName={localappdata}\Programs\HushMic
DefaultGroupName=HushMic
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64os
ArchitecturesInstallIn64BitMode=x64os
OutputDir=dist
OutputBaseFilename=HushMic-Windows-Setup
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
ArchiveExtraction=full
InfoAfterFile=VBCABLE-NOTICE.txt
UninstallDisplayName=HushMic
Uninstallable=yes
RestartIfNeededByRun=no
CloseApplications=no
SetupLogging=yes
UninstallLogging=yes

[Files]
Source: "..\target\x86_64-pc-windows-msvc\release\{#DesktopExe}"; DestDir: "{app}"; Flags: ignoreversion
Source: "VBCABLE-NOTICE.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "USAGE.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "DEPENDENCIES.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "staging\assets\lib\onnxruntime.dll"; DestDir: "{app}\assets\lib"; Flags: ignoreversion
Source: "staging\assets\models\dpdfnet8_48khz_hr.onnx"; DestDir: "{app}\assets\models"; Flags: ignoreversion
Source: "staging\assets\models\dpdfnet2_48khz_hr.onnx"; DestDir: "{app}\assets\models"; Flags: ignoreversion
Source: "..\LICENSE-MIT"; DestDir: "{app}\licenses"; DestName: "HushMic-LICENSE-MIT.txt"; Flags: ignoreversion
Source: "..\LICENSE-APACHE"; DestDir: "{app}\licenses"; DestName: "HushMic-LICENSE-APACHE.txt"; Flags: ignoreversion
Source: "..\crates\hushmic\licenses\OFL-Geist.txt"; DestDir: "{app}\licenses"; Flags: ignoreversion
Source: "staging\assets\licenses\DPDFNet-LICENSE.txt"; DestDir: "{app}\licenses"; Flags: ignoreversion
Source: "staging\assets\licenses\ONNXRuntime-LICENSE.txt"; DestDir: "{app}\licenses"; Flags: ignoreversion
Source: "staging\assets\licenses\ONNXRuntime-ThirdPartyNotices.txt"; DestDir: "{app}\licenses"; Flags: ignoreversion
Source: "staging\assets\licenses\ASSET-NOTICES.txt"; DestDir: "{app}\licenses"; Flags: ignoreversion
Source: "staging\release-vendor\{#VendorZip}"; Flags: dontcopy

[Icons]
Name: "{autoprograms}\HushMic\HushMic"; Filename: "{app}\{#DesktopExe}"; WorkingDir: "{app}"; AppUserModelID: "org.hushmic.HushMic"
Name: "{autoprograms}\HushMic\HushMic Setup Guide"; Filename: "{app}\{#DesktopExe}"; Parameters: "--setup"; WorkingDir: "{app}"; AppUserModelID: "org.hushmic.HushMic"
Name: "{autoprograms}\HushMic\CLI usage"; Filename: "{app}\USAGE.txt"

[Run]
Filename: "{app}\{#DesktopExe}"; Parameters: "--setup"; Description: "Open the HushMic setup guide"; Flags: postinstall skipifsilent nowait

[Code]
var
  CableOptInPage: TInputOptionWizardPage;

function CableStatus: Integer;
var
  ExitCode: Integer;
  AppPath: String;
begin
  AppPath := ExpandConstant('{app}\{#DesktopExe}');
  if not Exec(AppPath, 'cable-status', ExpandConstant('{app}'), SW_HIDE,
      ewWaitUntilTerminated, ExitCode) then
    ExitCode := 2;
  Result := ExitCode;
end;

function HasVcRuntime: Boolean;
var
  Installed: Cardinal;
begin
  Result := RegQueryDWordValue(HKLM64,
    'SOFTWARE\Microsoft\VisualStudio\14.0\VC\Runtimes\x64', 'Installed', Installed) and
    (Installed = 1);
end;

procedure RecordDiagnostic(const Message: String);
var
  LogDirectory: String;
  Entry: AnsiString;
begin
  Log(Message);
  LogDirectory := GetEnv('TEMP');
  if LogDirectory = '' then
    LogDirectory := ExpandConstant('{tmp}');
  if (Length(LogDirectory) > 0) and
      (LogDirectory[Length(LogDirectory)] <> '\') then
    LogDirectory := LogDirectory + '\';
  Entry := Message + #13#10;
  if not SaveStringToFile(LogDirectory + 'HushMic-setup.log', Entry, True) then
    Log('Could not append HushMic diagnostic log: ' + LogDirectory + 'HushMic-setup.log');
end;

function InitializeSetup: Boolean;
begin
  Result := True;
  if HasVcRuntime then
    RecordDiagnostic('VC++ prerequisite: Microsoft Visual C++ 2015-2022 x64 runtime detected.')
  else
    RecordDiagnostic('VC++ prerequisite missing: install Microsoft Visual C++ 2015-2022 x64 runtime from https://aka.ms/vs/17/release/vc_redist.x64.exe before launching HushMic.');
end;

function HushMicProcessStatus: Integer;
var
  PowerShellPath: String;
  PowerShellArgs: String;
  ExitCode: Integer;
begin
  { Any process with the app image name blocks replacement/removal. This is
    deliberately conservative: it avoids deleting files while a route may
    still hold WASAPI streams, even if Windows cannot reveal its full path. }
  Result := 2;
  PowerShellPath := ExpandConstant('{sys}\WindowsPowerShell\v1.0\powershell.exe');
  PowerShellArgs := '-NoProfile -NonInteractive -Command "try { ' +
    '$p = Get-Process -ErrorAction Stop | Where-Object { $_.ProcessName -eq ''hushmic'' }; ' +
    'if ($p) { exit 1 }; exit 0 } catch { exit 2 }"';
  if not Exec(PowerShellPath, PowerShellArgs, '', SW_HIDE,
      ewWaitUntilTerminated, ExitCode) then begin
    RecordDiagnostic('Could not start PowerShell for HushMic process preflight; refusing to continue.');
    Exit;
  end;
  if (ExitCode < 0) or (ExitCode > 2) then begin
    RecordDiagnostic('Unexpected process preflight exit code: ' + IntToStr(ExitCode) + '; refusing to continue.');
    Exit;
  end;
  Result := ExitCode;
  RecordDiagnostic('HushMic process preflight result: ' + IntToStr(Result));
end;

function LifecycleRefusal(const IsUninstall: Boolean; const Status: Integer): String;
begin
  if Status = 1 then
    Result := 'HushMic is running. Stop the audio route, choose Quit HushMic from the system tray icon menu, close any HushMic console, then retry.'
  else
    Result := 'HushMic could not verify that the audio route is stopped. Choose Quit HushMic from the system tray icon menu, ' +
      'close any HushMic console, then retry.';
  if IsUninstall then
    Result := Result + ' No files were removed.'
  else
    Result := Result + ' No files were replaced.';
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Status: Integer;
begin
  NeedsRestart := False;
  Status := HushMicProcessStatus;
  if Status <> 0 then begin
    Result := LifecycleRefusal(False, Status);
    RecordDiagnostic('Setup refused: ' + Result);
  end else
    Result := '';
end;

function InitializeUninstall: Boolean;
var
  Status: Integer;
begin
  Status := HushMicProcessStatus;
  Result := Status = 0;
  if not Result then begin
    RecordDiagnostic('Uninstall refused: ' + LifecycleRefusal(True, Status));
    if not UninstallSilent then
      MsgBox(LifecycleRefusal(True, Status), mbError, MB_OK);
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  StartupCommand: String;
begin
  if (CurUninstallStep = usPostUninstall) and
    RegQueryStringValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run',
      'HushMic', StartupCommand) and
    (CompareText(StartupCommand, '"' + ExpandConstant('{app}\{#DesktopExe}') + '" --tray') = 0) then
    RegDeleteValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run', 'HushMic');
end;

function ExtractVendorPackage(const Destination: String): Boolean;
var
  ArchivePath: String;
begin
  Result := False;
  try
    ExtractTemporaryFile('{#VendorZip}');
    ArchivePath := ExpandConstant('{tmp}\{#VendorZip}');
    if CompareText(GetSHA256OfFile(ArchivePath),
        'BC44E8974191A5A2427D6C979E2DAB08DBB09925F3F435DFA2F0BA3E45B6EB90') <> 0 then begin
      Log('Refusing vendor payload: Pack 46 ZIP SHA-256 did not match the pinned value.');
      Exit;
    end;
    ExtractArchive(ArchivePath, Destination, '', True, nil);
  except
    Log('Failed to extract the pinned Pack 46 package: ' + GetExceptionMessage);
    Exit;
  end;
  Result := True;
end;

procedure ExplainStatus(const Status: Integer; const Stage: String);
begin
  case Status of
    1:
      MsgBox('VB-CABLE is not installed. You can run its setup later from VB-Audio.',
        mbInformation, MB_OK);
    2:
      MsgBox('HushMic could not verify the VB-CABLE device state. No further driver action was taken. ' +
        'Restart setup after checking Windows audio devices.', mbError, MB_OK);
    3:
      MsgBox('VB-CABLE is registered but not ready. The driver may be disabled or Windows ' +
        'may need a restart. HushMic will not run setup over an incomplete device.',
        mbInformation, MB_OK);
  else
    MsgBox('VB-CABLE status could not be verified ' + Stage + '. No additional driver ' +
      'action was taken.', mbError, MB_OK);
  end;
end;

procedure InstallOptionalCable;
var
  Status: Integer;
  VendorDir: String;
  VendorSetup: String;
  ShellError: Integer;
  LaunchOk: Boolean;
begin
  if WizardSilent then begin
    Log('Skipping optional VB-CABLE setup: silent installation has no interactive opt-in.');
    Exit;
  end;
  if not CableOptInPage.Values[0] then begin
    Log('Skipping optional VB-CABLE setup: checkbox was not selected.');
    Exit;
  end;

  Status := CableStatus;
  Log('Initial cable-status result: ' + IntToStr(Status));
  if Status = 0 then begin
    MsgBox('A verified VB-CABLE capture/render pair is already available. HushMic left it unchanged.',
      mbInformation, MB_OK);
    Exit;
  end;
  if Status <> 1 then begin
    ExplainStatus(Status, 'before setup');
    Exit;
  end;

  { Repeat the identity check immediately before any elevation prompt. }
  VendorDir := ExpandConstant('{tmp}\VBCABLE_Pack46');
  if not ForceDirectories(VendorDir) or not ExtractVendorPackage(VendorDir) then begin
    MsgBox('HushMic could not unpack the verified VB-CABLE package. No driver was launched.',
      mbError, MB_OK);
    Exit;
  end;
  VendorSetup := VendorDir + '\VBCABLE_Setup_x64.exe';
  if not FileExists(VendorSetup) then begin
    MsgBox('The verified VB-CABLE package did not contain its x64 setup program. No driver was launched.',
      mbError, MB_OK);
    Exit;
  end;

  { Recheck identity after staging and directly before asking for elevation. }
  Status := CableStatus;
  Log('Pre-launch cable-status result: ' + IntToStr(Status));
  if Status = 0 then begin
    Log('Skipping vendor setup: a verified pair appeared during staging.');
    MsgBox('A verified VB-CABLE pair became available. HushMic skipped the vendor setup.',
      mbInformation, MB_OK);
    Exit;
  end;
  if Status <> 1 then begin
    ExplainStatus(Status, 'during the second check');
    Exit;
  end;

  LaunchOk := ShellExec('runas', VendorSetup, '', VendorDir, SW_SHOW,
    ewWaitUntilTerminated, ShellError);
  Log('Vendor setup shell launch result: ' + IntToStr(Ord(LaunchOk)) +
    ', shell/process code: ' + IntToStr(ShellError));
  if not LaunchOk then begin
    if ShellError = 1223 then begin
      MsgBox('Windows elevation was cancelled. HushMic remains installed; VB-CABLE was not changed.',
        mbInformation, MB_OK);
      Exit;
    end;
    MsgBox('HushMic could not start the VB-Audio setup (Windows error ' + IntToStr(ShellError) + ').',
      mbError, MB_OK);
    Exit;
  end;

  Status := CableStatus;
  Log('Post-vendor cable-status result: ' + IntToStr(Status));
  if Status = 0 then begin
    MsgBox('VB-CABLE is ready. VB-Audio says a restart is required to finalize installation. ' +
      'Check Windows playback/recording defaults afterward. HushMic will not restart Windows for you.',
      mbInformation, MB_OK);
  end else if Status = 1 then begin
    Log('Vendor setup closed without a verified VB-CABLE pair (cancelled or installation incomplete).');
    MsgBox('VB-CABLE is not ready. You may have cancelled the vendor setup or it did not install. ' +
      'HushMic remains installed; rerun the optional setup after resolving the issue.',
      mbInformation, MB_OK);
  end else
    ExplainStatus(Status, 'after VB-Audio setup closed');
end;

procedure InitializeWizard;
var
  DependencyNote: String;
begin
  if HasVcRuntime then begin
    DependencyNote := 'Microsoft Visual C++ 2015-2022 x64 runtime was detected.'
  end else begin
    DependencyNote := 'NOTICE: the Microsoft Visual C++ 2015-2022 x64 runtime was not detected. ' +
      'The CPU denoiser needs it to load ONNX Runtime. Install it from ' +
      'https://aka.ms/vs/17/release/vc_redist.x64.exe before launching HushMic. ' +
      'This per-user setup will not make a system-wide runtime change.';
  end;
  CableOptInPage := CreateInputOptionPage(wpSelectDir,
    'Optional VB-CABLE virtual audio driver',
    'Install the base VB-CABLE Pack 46 driver',
    DependencyNote + #13#10#13#10 + 'VB-CABLE is a separate VB-Audio donationware component. ' +
    'Choose this only if you want HushMic to offer its visible vendor setup now. ' +
    'See https://www.vb-cable.com/ and the installed VBCABLE-NOTICE.txt.',
    False, False);
  CableOptInPage.Add('Install base VB-CABLE now (optional; requires Windows elevation)');
  CableOptInPage.Values[0] := False;
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssPostInstall then
    InstallOptionalCable;
end;
