[CmdletBinding()]
param(
    [string] $Archive,
    [string] $RuntimeArchive,
    [string] $SourceAssetRoot,
    [string] $Iscc,
    [switch] $SkipRustBuild
)

$ErrorActionPreference = 'Stop'
$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$setupScript = Join-Path $PSScriptRoot 'HushMic.iss'

if (-not $Iscc) {
    $workspaceIscc = Join-Path $repoRoot '.windows-port-local\inno-compiler\ISCC.exe'
    if (Test-Path -LiteralPath $workspaceIscc -PathType Leaf) {
        $Iscc = $workspaceIscc
    } else {
        $onPath = Get-Command ISCC.exe -ErrorAction SilentlyContinue
        if ($onPath) { $Iscc = $onPath.Source }
    }
}
if (-not $Iscc -or -not (Test-Path -LiteralPath $Iscc -PathType Leaf)) {
    throw 'Inno Setup 7 compiler not found. Pass -Iscc <path-to-ISCC.exe>.'
}
$compiler = (Resolve-Path -LiteralPath $Iscc).Path

$targetDir = Join-Path $repoRoot 'target'
$cargoHome = $null
$rustupHome = $null

if (-not $SkipRustBuild) {
    $localToolchain = Join-Path $repoRoot '.windows-port-local\Enter-Toolchain.ps1'
    if (Test-Path -LiteralPath $localToolchain -PathType Leaf) {
        . $localToolchain
    }
    # Rust embeds absolute dependency paths in panic messages even after stripping.
    # Keep the repository's static CRT default unless the caller supplies flags.
    $savedFlags = $env:CARGO_ENCODED_RUSTFLAGS
    $flags = if ($savedFlags) {
        $savedFlags -split [char]31
    } elseif (-not [string]::IsNullOrWhiteSpace($env:RUSTFLAGS)) {
        $env:RUSTFLAGS.Trim() -split '\s+' | Where-Object { $_ }
    } elseif (-not [string]::IsNullOrWhiteSpace($env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS)) {
        $env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS.Trim() -split '\s+' | Where-Object { $_ }
    } else {
        '-C', 'target-feature=+crt-static'
    }
    $cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $HOME '.cargo' }
    $rustupHome = if ($env:RUSTUP_HOME) { $env:RUSTUP_HOME } else { Join-Path $HOME '.rustup' }
    Push-Location $repoRoot
    try {
        $env:CARGO_ENCODED_RUSTFLAGS = (@($flags) + @(
            "--remap-path-prefix=$repoRoot=/hushmic"
            "--remap-path-prefix=$cargoHome=/cargo"
            "--remap-path-prefix=$rustupHome=/rustup"
        )) -join [char]31
        & cargo build --locked --release --target x86_64-pc-windows-msvc --target-dir $targetDir -p hushmic --features speakers
        if ($LASTEXITCODE -ne 0) { throw "Cargo build failed with exit code $LASTEXITCODE" }
    } finally {
        $env:CARGO_ENCODED_RUSTFLAGS = $savedFlags
        Pop-Location
    }
}

$guiExe = Join-Path $targetDir 'x86_64-pc-windows-msvc\release\hushmic.exe'
if (-not (Test-Path -LiteralPath $guiExe -PathType Leaf)) {
    throw "Release executable not found: $guiExe"
}

# Also check externally built executables supplied through -SkipRustBuild.
# Stripping NUL bytes makes ASCII paths in UTF-16 resources visible too.
$image = [Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes($guiExe)).Replace("`0", '')
$forbiddenRoots = @($repoRoot, $env:USERPROFILE, $env:CARGO_HOME, $env:RUSTUP_HOME, $cargoHome, $rustupHome) |
    Where-Object { -not [string]::IsNullOrWhiteSpace($_) } |
    Sort-Object -Unique
if ($image -match '(?i)[a-z]:[\\/]Users[\\/]' -or
    ($forbiddenRoots | Where-Object { $image.IndexOf($_, [StringComparison]::OrdinalIgnoreCase) -ge 0 })) {
    throw 'Release executable contains local build paths. Rebuild with path remapping before packaging.'
}
$image = $null

$stageArgs = @{}
if ($Archive) {
    $stageArgs.Archive = if ([IO.Path]::IsPathRooted($Archive)) { $Archive } else { Join-Path $repoRoot $Archive }
}
$stageArgs.StageDirectory = Join-Path $PSScriptRoot 'staging\release-vendor'
$staged = & (Join-Path $PSScriptRoot 'Stage-VbCable.ps1') @stageArgs
if (-not $staged -or $staged.SHA256 -ne 'BC44E8974191A5A2427D6C979E2DAB08DBB09925F3F435DFA2F0BA3E45B6EB90') {
    throw 'Vendor staging did not return the verified Pack 46 archive.'
}

$assetStageArgs = @{}
if ($RuntimeArchive) {
    $assetStageArgs.RuntimeArchive = if ([IO.Path]::IsPathRooted($RuntimeArchive)) { $RuntimeArchive } else { Join-Path $repoRoot $RuntimeArchive }
}
if ($SourceAssetRoot) {
    $assetStageArgs.SourceAssetRoot = if ([IO.Path]::IsPathRooted($SourceAssetRoot)) { $SourceAssetRoot } else { Join-Path $repoRoot $SourceAssetRoot }
}
$assets = & (Join-Path $PSScriptRoot 'Stage-DenoiserAssets.ps1') @assetStageArgs
if (-not $assets -or
    $assets.RuntimeSHA256 -ne 'FD6DD0A8B1F5562D642ABDCBD36BC54251482D2EBAA3F4F88669BFDAD92E7525' -or
    $assets.ModelSHA256 -ne '7B3AFBB260A08FE9AF3D16E3BDA992971BE1E7E951D1DEE7C2D235F5C43F5631' -or
    $assets.LightModelSHA256 -ne '7F0575A5CEC0BA4FFD8F8BD657E06D007E4CCDD955D76FAAB922B9D3291DC14B') {
    throw 'Denoiser asset staging did not return the expected pinned runtime and model.'
}

Push-Location $PSScriptRoot
try {
    & $compiler $setupScript
    if ($LASTEXITCODE -ne 0) { throw "Inno Setup compilation failed with exit code $LASTEXITCODE" }
} finally {
    Pop-Location
}

$installer = Join-Path $PSScriptRoot 'dist\HushMic-Windows-Setup.exe'
if (-not (Test-Path -LiteralPath $installer -PathType Leaf)) {
    throw "Inno Setup did not produce the expected installer: $installer"
}

[pscustomobject]@{
    Installer = $installer
    InstallerSHA256 = (Get-FileHash -LiteralPath $installer -Algorithm SHA256).Hash
    DesktopExecutable = $guiExe
    RuntimeDLL = $assets.RuntimePath
    RuntimeSHA256 = $assets.RuntimeSHA256
    DPDFNetModel = $assets.ModelPath
    DPDFNetModelSHA256 = $assets.ModelSHA256
    DPDFNetLightModel = $assets.LightModelPath
    DPDFNetLightModelSHA256 = $assets.LightModelSHA256
    DenoiserLicenses = $assets.LicensesPath
    VendorArchive = $staged.Archive
    VendorSHA256 = $staged.SHA256
    Compiler = $compiler
} | Format-List
