param(
    [string]$AssetRoot = (Join-Path $PSScriptRoot '..\assets')
)

$ErrorActionPreference = 'Stop'
$Version = '1.27.0'
$RuntimeArchive = "onnxruntime-win-x64-$Version.zip"
$RuntimeUrl = "https://github.com/microsoft/onnxruntime/releases/download/v$Version/$RuntimeArchive"
# SHA-256 of Microsoft's CPU-only Windows x64 release archive.
$RuntimeArchiveSha256 = 'c5c81710938e68079ff1a192b04897faabe4b43830d48f39f27ecd4e16138bfc'
$RuntimeDllSha256 = 'fd6dd0a8b1f5562d642abdcbd36bc54251482d2ebaa3f4f88669bfdad92e7525'
$Models = @{
    'dpdfnet8_48khz_hr' = '7b3afbb260a08fe9af3d16e3bda992971be1e7e951d1dee7c2d235f5c43f5631'
    'dpdfnet2_48khz_hr' = '7f0575a5cec0ba4ffd8f8bd657e06d007e4ccdd955d76faab922b9d3291dc14b'
}
$ModelSource = @{
    'dpdfnet8_48khz_hr' = 'https://huggingface.co/Ceva-IP/DPDFNet/resolve/dd6818d00f50c836fed43a6243ebe49116de5964/onnx/dpdfnet8_48khz_hr.onnx'
    'dpdfnet2_48khz_hr' = 'https://huggingface.co/Ceva-IP/DPDFNet/resolve/c7ac7b249ff5e17fa606794dc4f68ed9a544834f/onnx/dpdfnet2_48khz_hr.onnx'
}
$ModelDir = Join-Path $AssetRoot 'models'
$LibDir = Join-Path $AssetRoot 'lib'
$Scratch = Join-Path $AssetRoot ('.windows-download-' + [guid]::NewGuid().ToString('N'))

if ([Runtime.InteropServices.RuntimeInformation]::OSArchitecture -ne [Runtime.InteropServices.Architecture]::X64) {
    throw 'This phase-1 asset setup supports Windows x64 only.'
}
New-Item -ItemType Directory -Force -Path $ModelDir, $LibDir, $Scratch | Out-Null

function Assert-Sha256([string]$Path, [string]$Expected) {
    $Actual = (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($Actual -ne $Expected) {
        throw "SHA-256 mismatch for $Path; expected $Expected, got $Actual"
    }
}

foreach ($Name in $Models.Keys) {
    $Destination = Join-Path $ModelDir "$Name.onnx"
    if (Test-Path -LiteralPath $Destination) {
        try { Assert-Sha256 $Destination $Models[$Name]; Write-Host "Verified $Destination"; continue }
        catch { Write-Host "Replacing invalid asset: $Destination" }
    }
    $Temporary = Join-Path $Scratch "$Name.onnx.download"
    Invoke-WebRequest -Uri $ModelSource[$Name] -OutFile $Temporary
    Assert-Sha256 $Temporary $Models[$Name]
    Move-Item -LiteralPath $Temporary -Destination $Destination -Force
    Write-Host "Fetched and verified $Destination"
}

$RuntimeDll = Join-Path $LibDir 'onnxruntime.dll'
try {
    Assert-Sha256 $RuntimeDll $RuntimeDllSha256
    Write-Host "Verified $RuntimeDll"
} catch {
    $Archive = Join-Path $Scratch $RuntimeArchive
    Invoke-WebRequest -Uri $RuntimeUrl -OutFile $Archive
    Assert-Sha256 $Archive $RuntimeArchiveSha256
    $ExtractDir = Join-Path $Scratch 'ort'
    Expand-Archive -LiteralPath $Archive -DestinationPath $ExtractDir -Force
    $SourceDll = Get-ChildItem -LiteralPath $ExtractDir -Filter onnxruntime.dll -Recurse -File |
        Where-Object FullName -Match 'win-x64' | Select-Object -First 1
    if (-not $SourceDll) { throw 'The pinned ONNX Runtime archive did not contain the x64 CPU onnxruntime.dll.' }
    $TemporaryDll = Join-Path $Scratch 'onnxruntime.dll'
    Copy-Item -LiteralPath $SourceDll.FullName -Destination $TemporaryDll
    Assert-Sha256 $TemporaryDll $RuntimeDllSha256
    Move-Item -LiteralPath $TemporaryDll -Destination $RuntimeDll -Force
}

Assert-Sha256 $RuntimeDll $RuntimeDllSha256
Write-Host 'Verified phase-1 Windows assets:'
Get-FileHash -LiteralPath (Join-Path $ModelDir 'dpdfnet8_48khz_hr.onnx'), (Join-Path $ModelDir 'dpdfnet2_48khz_hr.onnx'), $RuntimeDll -Algorithm SHA256 |
    Format-Table Path, Hash -AutoSize
Remove-Item -LiteralPath $Scratch -Recurse -Force
