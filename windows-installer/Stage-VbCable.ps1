[CmdletBinding()]
param(
    [string] $Archive,
    [string] $StageDirectory = (Join-Path $PSScriptRoot 'staging\vendor')
)

$ErrorActionPreference = 'Stop'
$package = 'VBCABLE_Driver_Pack46.zip'
$expectedSha256 = 'BC44E8974191A5A2427D6C979E2DAB08DBB09925F3F435DFA2F0BA3E45B6EB90'
$vendorUrl = "https://download.vb-audio.com/Download_CABLE/$package"
$null = New-Item -ItemType Directory -Path $StageDirectory -Force
$stagePath = (Resolve-Path -LiteralPath $StageDirectory).Path
$stagedArchive = Join-Path $stagePath $package
$scratch = Join-Path $stagePath ('.verify-' + [guid]::NewGuid().ToString('N'))
$null = New-Item -ItemType Directory -Path $scratch

try {
    $candidate = Join-Path $scratch $package
    if ($Archive) {
        Copy-Item -LiteralPath (Resolve-Path -LiteralPath $Archive).Path -Destination $candidate
    } elseif (Test-Path -LiteralPath $stagedArchive -PathType Leaf) {
        Copy-Item -LiteralPath $stagedArchive -Destination $candidate
    } else {
        Invoke-WebRequest -Uri $vendorUrl -OutFile $candidate
    }
    $actualSha256 = (Get-FileHash -LiteralPath $candidate -Algorithm SHA256).Hash
    if ($actualSha256 -ne $expectedSha256) {
        throw "Pack 46 SHA-256 mismatch: expected $expectedSha256, got $actualSha256"
    }

    $verify = Join-Path $scratch 'extracted'
    Expand-Archive -LiteralPath $candidate -DestinationPath $verify
    $vendorSetup = Join-Path $verify 'VBCABLE_Setup_x64.exe'
    $catalogPath = Join-Path $verify 'vbaudio_cable64_win10.cat'
    $infPath = Join-Path $verify 'vbMmeCable64_win10.inf'
    foreach ($path in @($vendorSetup, $catalogPath, $infPath,
            (Join-Path $verify 'vbaudio_cable64_win10.sys'), (Join-Path $verify 'readme.txt'))) {
        if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
            throw "Pack 46 archive is missing $([IO.Path]::GetFileName($path))"
        }
    }
    $setupSignature = Get-AuthenticodeSignature -LiteralPath $vendorSetup
    $catalogSignature = Get-AuthenticodeSignature -LiteralPath $catalogPath
    if ($setupSignature.Status -ne 'Valid' -or $setupSignature.SignerCertificate.Subject -notmatch 'CN=BUREL VINCENT') {
        throw "Unexpected vendor setup signature ($($setupSignature.Status), $($setupSignature.SignerCertificate.Subject))"
    }
    if ($catalogSignature.Status -ne 'Valid' -or $catalogSignature.SignerCertificate.Subject -notmatch 'Microsoft Windows Hardware Compatibility Publisher') {
        throw "Unexpected driver catalog signature ($($catalogSignature.Status), $($catalogSignature.SignerCertificate.Subject))"
    }
    $infText = Get-Content -LiteralPath $infPath -Raw
    if ($infText -notmatch '(?im)^\s*DriverVer\s*=\s*10/31/2026,3\.5\.2\.0\s*$' -or
        $infText -notmatch '(?im)^\s*HardwareId\s*=\s*"VBAudioVACWDM"') {
        throw 'Pack 46 INF identity or version does not match the base VB-CABLE package.'
    }

    if (Test-Path -LiteralPath $stagedArchive -PathType Leaf) {
        $existingHash = (Get-FileHash -LiteralPath $stagedArchive -Algorithm SHA256).Hash
        if ($existingHash -ne $expectedSha256) {
            throw "Existing staged Pack 46 archive is not the pinned package: $stagedArchive"
        }
        Remove-Item -LiteralPath $candidate -Force
    } else {
        Move-Item -LiteralPath $candidate -Destination $stagedArchive
    }
    [pscustomobject]@{
        Archive = $stagedArchive
        SHA256 = $expectedSha256
        InstallerSignature = $setupSignature.SignerCertificate.Subject
        CatalogSignature = $catalogSignature.SignerCertificate.Subject
        DriverVersion = '3.5.2.0'
        HardwareId = 'VBAudioVACWDM'
    }
} finally {
    $cleanup = (Resolve-Path -LiteralPath $scratch -ErrorAction SilentlyContinue).Path
    if ($cleanup -and (Split-Path -LiteralPath $cleanup) -eq $stagePath -and $cleanup -eq $scratch) {
        Remove-Item -LiteralPath $cleanup -Recurse -Force
    }
}
