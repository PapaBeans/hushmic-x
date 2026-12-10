[CmdletBinding()]
param(
    [string] $ImageTag = 'hushmic-deb-builder:ubuntu22.04',
    [switch] $SkipTests
)

$ErrorActionPreference = 'Stop'
$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$dockerfile = Join-Path $PSScriptRoot 'Dockerfile.deb'

& docker build -f $dockerfile -t $ImageTag $PSScriptRoot
if ($LASTEXITCODE -ne 0) { throw "docker build failed with exit code $LASTEXITCODE" }

$skipVal = if ($SkipTests) { '1' } else { '0' }
& docker run --rm `
    -e "SKIP_TESTS=$skipVal" `
    -v "${repoRoot}:/workspace" `
    -v "hushmic-linux-cargo-registry:/usr/local/cargo/registry" `
    -v "hushmic-linux-cargo-git:/usr/local/cargo/git" `
    -w /workspace `
    $ImageTag `
    bash /workspace/packaging/docker-build-deb.sh
if ($LASTEXITCODE -ne 0) { throw "docker run failed with exit code $LASTEXITCODE" }
