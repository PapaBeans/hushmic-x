[CmdletBinding()]
param(
    [string] $SourceAssetRoot,
    [string] $RuntimeArchive,
    [string] $StageRoot
)

$ErrorActionPreference = 'Stop'
$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
if (-not $StageRoot) { $StageRoot = Join-Path $PSScriptRoot 'staging\assets' }
$StageRoot = [IO.Path]::GetFullPath($StageRoot)
$null = New-Item -ItemType Directory -Path $StageRoot -Force
$scratch = Join-Path $StageRoot ('.asset-stage-' + [guid]::NewGuid().ToString('N'))
$null = New-Item -ItemType Directory -Path $scratch

$expectedRuntimeArchive = 'C5C81710938E68079FF1A192B04897FAABE4B43830D48F39F27ECD4E16138BFC'
$expectedRuntimeDll = 'FD6DD0A8B1F5562D642ABDCBD36BC54251482D2EBAA3F4F88669BFDAD92E7525'
$expectedModel = '7B3AFBB260A08FE9AF3D16E3BDA992971BE1E7E951D1DEE7C2D235F5C43F5631'
$expectedLightModel = '7F0575A5CEC0BA4FFD8F8BD657E06D007E4CCDD955D76FAAB922B9D3291DC14B'
$runtimeVersion = '1.27.0'
$runtimePackage = "onnxruntime-win-x64-$runtimeVersion.zip"

function Assert-Sha256([string] $Path, [string] $Expected, [string] $Label) {
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) { throw "Missing $Label file: $Path" }
    $actual = (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToUpperInvariant()
    if ($actual -ne $Expected) { throw "$Label SHA-256 mismatch: expected $Expected, got $actual" }
}

try {
    if (-not $RuntimeArchive) {
        $cachedArchive = Join-Path $PSScriptRoot "staging\$runtimePackage"
        if (Test-Path -LiteralPath $cachedArchive -PathType Leaf) {
            $RuntimeArchive = $cachedArchive
        } else {
            $RuntimeArchive = Join-Path $scratch $runtimePackage
            Invoke-WebRequest -Uri "https://github.com/microsoft/onnxruntime/releases/download/v$runtimeVersion/$runtimePackage" -OutFile $RuntimeArchive
        }
    }
    Assert-Sha256 $RuntimeArchive $expectedRuntimeArchive 'ONNX Runtime release archive'

    $ortExtract = Join-Path $scratch 'ort'
    Expand-Archive -LiteralPath $RuntimeArchive -DestinationPath $ortExtract
    $runtimeFolder = Join-Path $ortExtract "onnxruntime-win-x64-$runtimeVersion"
    $runtimeDllSource = Join-Path $runtimeFolder 'lib\onnxruntime.dll'
    Assert-Sha256 $runtimeDllSource $expectedRuntimeDll 'ONNX Runtime DLL'
    foreach ($name in @('LICENSE', 'ThirdPartyNotices.txt')) {
        if (-not (Test-Path -LiteralPath (Join-Path $runtimeFolder $name) -PathType Leaf)) {
            throw "Official ONNX Runtime archive is missing $name"
        }
    }

    if (-not $SourceAssetRoot) {
        $candidates = @(
            (Join-Path $repoRoot 'assets'),
            (Join-Path $repoRoot 'hushmic\assets'),
            (Join-Path $repoRoot '.windows-port-local\asset-clean-check')
        )
        foreach ($candidate in $candidates) {
            if ((Test-Path (Join-Path $candidate 'models\dpdfnet8_48khz_hr.onnx')) -and
                (Test-Path (Join-Path $candidate 'models\dpdfnet2_48khz_hr.onnx'))) {
                $SourceAssetRoot = $candidate
                break
            }
        }
    }
    if (-not $SourceAssetRoot) {
        $SourceAssetRoot = Join-Path $scratch 'source-assets'
        $null = New-Item -ItemType Directory -Path (Join-Path $SourceAssetRoot 'lib') -Force
        Copy-Item -LiteralPath $runtimeDllSource -Destination (Join-Path $SourceAssetRoot 'lib\onnxruntime.dll')
        $assetSetup = Join-Path $repoRoot 'hushmic\scripts\setup-assets-windows.ps1'
        & $assetSetup -AssetRoot $SourceAssetRoot
        if ($LASTEXITCODE -and $LASTEXITCODE -ne 0) {
            throw "Upstream Windows asset setup failed with exit code $LASTEXITCODE"
        }
    }
    $SourceAssetRoot = (Resolve-Path -LiteralPath $SourceAssetRoot).Path
    $modelSource = Join-Path $SourceAssetRoot 'models\dpdfnet8_48khz_hr.onnx'
    Assert-Sha256 $modelSource $expectedModel 'DPDFNet-8 ONNX model'
    $lightModelSource = Join-Path $SourceAssetRoot 'models\dpdfnet2_48khz_hr.onnx'
    Assert-Sha256 $lightModelSource $expectedLightModel 'DPDFNet-2 ONNX model'

    $runtimeDestination = Join-Path $StageRoot 'lib\onnxruntime.dll'
    $modelDestination = Join-Path $StageRoot 'models\dpdfnet8_48khz_hr.onnx'
    $lightModelDestination = Join-Path $StageRoot 'models\dpdfnet2_48khz_hr.onnx'
    $null = New-Item -ItemType Directory -Path (Split-Path -Parent $runtimeDestination), (Split-Path -Parent $modelDestination) -Force
    Copy-Item -LiteralPath $runtimeDllSource -Destination $runtimeDestination -Force
    Copy-Item -LiteralPath $modelSource -Destination $modelDestination -Force
    Copy-Item -LiteralPath $lightModelSource -Destination $lightModelDestination -Force
    Assert-Sha256 $runtimeDestination $expectedRuntimeDll 'Staged ONNX Runtime DLL'
    Assert-Sha256 $modelDestination $expectedModel 'Staged DPDFNet-8 ONNX model'
    Assert-Sha256 $lightModelDestination $expectedLightModel 'Staged DPDFNet-2 ONNX model'

    $licenseDestination = Join-Path $StageRoot 'licenses'
    $null = New-Item -ItemType Directory -Path $licenseDestination -Force
    Copy-Item -LiteralPath (Join-Path $runtimeFolder 'LICENSE') -Destination (Join-Path $licenseDestination 'ONNXRuntime-LICENSE.txt') -Force
    Copy-Item -LiteralPath (Join-Path $runtimeFolder 'ThirdPartyNotices.txt') -Destination (Join-Path $licenseDestination 'ONNXRuntime-ThirdPartyNotices.txt') -Force

    $modelLicenseSource = Join-Path $repoRoot 'crates\hushmic-denoiser\native\LICENSE'
    if (-not (Test-Path -LiteralPath $modelLicenseSource -PathType Leaf)) {
        $modelLicenseSource = Join-Path $repoRoot 'hushmic\crates\hushmic-denoiser\native\LICENSE'
    }
    $modelManifest = Join-Path $repoRoot 'crates\hushmic-denoiser\native\models\dpdfnet8_48khz_hr\manifest.json'
    if (-not (Test-Path -LiteralPath $modelManifest -PathType Leaf)) {
        $modelManifest = Join-Path $repoRoot 'hushmic\crates\hushmic-denoiser\native\models\dpdfnet8_48khz_hr\manifest.json'
    }
    if ((Get-Content -LiteralPath $modelManifest -Raw) -notmatch '"license"\s*:\s*"Apache-2.0"') {
        throw 'The pinned DPDFNet-8 model manifest does not declare Apache-2.0.'
    }
    if ((Get-Content -LiteralPath $modelLicenseSource -TotalCount 12 | Out-String) -notmatch 'Apache License\s+Version 2\.0') {
        throw 'The DPDFNet source license file is not Apache License 2.0.'
    }
    Copy-Item -LiteralPath $modelLicenseSource -Destination (Join-Path $licenseDestination 'DPDFNet-LICENSE.txt') -Force

    $noticePath = Join-Path $licenseDestination 'ASSET-NOTICES.txt'
    $noticeText = @"
Bundled inference assets

DPDFNet-8 model: SHA-256 $expectedModel
Source: https://huggingface.co/Ceva-IP/DPDFNet/resolve/dd6818d00f50c836fed43a6243ebe49116de5964/onnx/dpdfnet8_48khz_hr.onnx
License: Apache-2.0. See DPDFNet-LICENSE.txt.

DPDFNet-2 model: SHA-256 $expectedLightModel
Source: https://huggingface.co/Ceva-IP/DPDFNet/resolve/c7ac7b249ff5e17fa606794dc4f68ed9a544834f/onnx/dpdfnet2_48khz_hr.onnx
License: Apache-2.0. See DPDFNet-LICENSE.txt.

ONNX Runtime CPU x64: version $runtimeVersion
Source: https://github.com/microsoft/onnxruntime/releases/tag/v$runtimeVersion
Runtime DLL SHA-256: $expectedRuntimeDll
License: MIT. Third-party notices are in ONNXRuntime-ThirdPartyNotices.txt.
"@
    [IO.File]::WriteAllText($noticePath, $noticeText, [Text.UTF8Encoding]::new($false))

    [pscustomobject]@{
        RuntimePath = $runtimeDestination
        RuntimeSHA256 = $expectedRuntimeDll
        ModelPath = $modelDestination
        ModelSHA256 = $expectedModel
        LightModelPath = $lightModelDestination
        LightModelSHA256 = $expectedLightModel
        RuntimeVersion = $runtimeVersion
        LicensesPath = $licenseDestination
        RuntimeArchiveSHA256 = $expectedRuntimeArchive
    }
} finally {
    Remove-Item -LiteralPath $scratch -Recurse -Force -ErrorAction SilentlyContinue
}
