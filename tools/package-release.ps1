<#
.SYNOPSIS
Build and package the OmniProg-rs Windows portable release artifacts.

.DESCRIPTION
Builds the GUI and CLI, stages a self-contained app directory, adds license and
notice files, verifies the staged tree and ZIPs, and writes SHA256SUMS.txt.

.PARAMETER Version
Release version without a leading "v". Defaults to the workspace Cargo.toml version.

.PARAMETER Arch
Target architecture: x64 (default) or arm64 (aarch64-pc-windows-msvc).

.PARAMETER SkipPrefetch
Pass -SkipPrefetch through to tools/build.ps1 (when the runtime cache is warm).

.PARAMETER SkipBuild
Package existing build outputs instead of rebuilding.
#>
param(
    [string]$Version = '',
    [ValidateSet('x64', 'arm64')]
    [string]$Arch = 'x64',
    [switch]$SkipPrefetch,
    [switch]$SkipBuild
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

if (Get-Process -Name 'imsprog-app', 'omniprog-app' -ErrorAction SilentlyContinue) {
    throw 'Stop all running OmniProg/IMSProg GUI processes before packaging.'
}

if (-not $Version) {
    $cargoToml = Get-Content (Join-Path $root 'Cargo.toml') -Raw
    if ($cargoToml -match '(?m)^version\s*=\s*"([^"]+)"') {
        $Version = $Matches[1]
    } else {
        throw 'Could not read workspace version from Cargo.toml'
    }
}
if ($Version -notmatch '^\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$') {
    throw "Invalid release version: $Version"
}

python -I tools/build_chip_db.py --check data/chips_imported.tsv
if ($LASTEXITCODE -ne 0) {
    throw 'Chip database validation failed.'
}

if (-not $SkipBuild) {
    $buildArgs = @{}
    if ($SkipPrefetch) {
        $buildArgs.SkipPrefetch = $true
    }
    & (Join-Path $PSScriptRoot 'build.ps1') -Arch $Arch @buildArgs
    if ($LASTEXITCODE -ne 0) {
        throw "GUI build failed with exit code $LASTEXITCODE"
    }
    $cliArgs = @('build', '--locked', '--release', '-p', 'omniprog-cli')
    if ($Arch -eq 'arm64') {
        $cliArgs += @('--target', 'aarch64-pc-windows-msvc')
    }
    & cargo @cliArgs
    if ($LASTEXITCODE -ne 0) {
        throw "CLI build failed with exit code $LASTEXITCODE"
    }
}

$appDistName = if ($Arch -eq 'x64') { 'omniprog-app-release' } else { "omniprog-app-release-$Arch" }
$appDist = Join-Path $root (Join-Path 'dist' $appDistName)
$targetRelease = if ($Arch -eq 'arm64') {
    Join-Path $root 'target\aarch64-pc-windows-msvc\release'
} else {
    Join-Path $root 'target\release'
}
$cliExe = Join-Path $targetRelease 'omniprog.exe'
$appExe = Join-Path $appDist 'omniprog-app.exe'
if (-not (Test-Path $appExe)) { throw "Missing GUI build output: $appExe" }
if (-not (Test-Path $cliExe)) { throw "Missing CLI build output: $cliExe" }

$outDir = Join-Path $root 'dist\release'
$stageRoot = Join-Path $outDir "stage-$Arch"
$appStage = Join-Path $stageRoot 'portable'
$cliStage = Join-Path $stageRoot 'cli'
if (Test-Path $stageRoot) {
    Remove-Item $stageRoot -Recurse -Force
}
New-Item -ItemType Directory -Force -Path $appStage, $cliStage | Out-Null

Copy-Item (Join-Path $appDist '*') $appStage -Recurse -Force
Copy-Item $cliExe (Join-Path $cliStage 'omniprog.exe') -Force

$docs = @(
    'LICENSE',
    'NOTICE.md',
    'THIRD_PARTY_NOTICES.md',
    'README.md',
    'README.zh-CN.md',
    'CHANGELOG.md'
)
foreach ($stage in @($appStage, $cliStage)) {
    foreach ($doc in $docs) {
        Copy-Item (Join-Path $root $doc) (Join-Path $stage $doc) -Force
    }
    Copy-Item (Join-Path $root 'licenses') (Join-Path $stage 'licenses') -Recurse -Force
}

python -I tools/check_release.py --exe omniprog-app.exe $appStage
if ($LASTEXITCODE -ne 0) { throw 'Staged portable tree failed release validation.' }
python -I tools/check_release.py --exe omniprog.exe $cliStage
if ($LASTEXITCODE -ne 0) { throw 'Staged CLI tree failed release validation.' }

Add-Type -AssemblyName System.IO.Compression.FileSystem
function New-ReleaseZip {
    param([string]$SourceDir, [string]$ZipPath)
    if (Test-Path $ZipPath) { Remove-Item $ZipPath -Force }
    [System.IO.Compression.ZipFile]::CreateFromDirectory(
        $SourceDir,
        $ZipPath,
        [System.IO.Compression.CompressionLevel]::Optimal,
        $false
    )
}

$appZip = Join-Path $outDir "OmniProg-rs-v$Version-windows-$Arch-portable.zip"
$cliZip = Join-Path $outDir "OmniProg-rs-v$Version-windows-$Arch-cli.zip"
New-ReleaseZip -SourceDir $appStage -ZipPath $appZip
New-ReleaseZip -SourceDir $cliStage -ZipPath $cliZip

python -I tools/check_release.py --exe omniprog-app.exe $appZip
if ($LASTEXITCODE -ne 0) { throw 'Portable ZIP failed release validation.' }
python -I tools/check_release.py --exe omniprog.exe $cliZip
if ($LASTEXITCODE -ne 0) { throw 'CLI ZIP failed release validation.' }

$hashLines = @()
$allZipNames = @(
    "OmniProg-rs-v$Version-windows-x64-portable.zip",
    "OmniProg-rs-v$Version-windows-x64-cli.zip",
    "OmniProg-rs-v$Version-windows-arm64-portable.zip",
    "OmniProg-rs-v$Version-windows-arm64-cli.zip"
)
foreach ($zipName in $allZipNames) {
    $zipPath = Join-Path $outDir $zipName
    if (-not (Test-Path $zipPath)) { continue }
    $hash = (Get-FileHash -Algorithm SHA256 $zipPath).Hash.ToLowerInvariant()
    $hashLines += "$hash  $zipName"
}
$checksums = Join-Path $outDir 'SHA256SUMS.txt'
Set-Content -Path $checksums -Value $hashLines -Encoding ASCII

Write-Host "Created:"
Write-Host "  $appZip"
Write-Host "  $cliZip"
Write-Host "  $checksums"
