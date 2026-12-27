<#
.SYNOPSIS
Build omniprog-app and stage a self-contained distribution folder.

.DESCRIPTION
1. Optionally prefetches the Windows App Runtime caches with parallel range
   requests (tools/fetch-reactor-runtime.py) so windows-reactor-setup does not
   have to download 172 MB over a single slow curl connection.
2. Runs `cargo build -p omniprog-app` for the selected profile and target
   architecture.
3. Copies the executable and every Reactor runtime file (DLLs, PRI, language
   resource folders) staged by windows-reactor-setup into dist/.

.PARAMETER Profile
Cargo profile to build: release (default) or debug.

.PARAMETER Arch
Target architecture: x64 (default) or arm64 (aarch64-pc-windows-msvc).

.PARAMETER SkipPrefetch
Skip the runtime cache prefetch step.

.EXAMPLE
pwsh tools/build.ps1
pwsh tools/build.ps1 -Profile debug
pwsh tools/build.ps1 -Arch arm64
#>
param(
    [ValidateSet('debug', 'release')]
    [string]$Profile = 'release',
    [ValidateSet('x64', 'arm64')]
    [string]$Arch = 'x64',
    [switch]$SkipPrefetch
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

if (-not $SkipPrefetch) {
    $prefetch = Join-Path $root 'tools\fetch-reactor-runtime.py'
    if (Test-Path $prefetch) {
        try {
            python -I $prefetch --workers 24
            if ($LASTEXITCODE -ne 0) {
                Write-Warning "Runtime prefetch exited with $LASTEXITCODE; cargo build will retry the download."
            }
        }
        catch {
            Write-Warning "Runtime prefetch skipped: $_"
        }
    }
}

$targetTriple = if ($Arch -eq 'arm64') { 'aarch64-pc-windows-msvc' } else { $null }
$cargoArgs = @('build', '-p', 'omniprog-app', '--locked')
if ($Profile -eq 'release') {
    $cargoArgs += '--release'
}
if ($targetTriple) {
    $cargoArgs += @('--target', $targetTriple)
}
& cargo @cargoArgs
if ($LASTEXITCODE -ne 0) {
    throw "cargo build failed with exit code $LASTEXITCODE"
}

$targetDir = if ($targetTriple) {
    Join-Path $root (Join-Path (Join-Path 'target' $targetTriple) $Profile)
} else {
    Join-Path $root (Join-Path 'target' $Profile)
}
$exe = Join-Path $targetDir 'omniprog-app.exe'
if (-not (Test-Path $exe)) {
    throw "Build output not found: $exe"
}

$distName = if ($Arch -eq 'x64') { "omniprog-app-$Profile" } else { "omniprog-app-$Profile-$Arch" }
$dist = Join-Path $root (Join-Path 'dist' $distName)
if (Test-Path $dist) {
    Remove-Item $dist -Recurse -Force
}
New-Item -ItemType Directory -Force -Path $dist | Out-Null

Copy-Item $exe (Join-Path $dist 'omniprog-app.exe')

# Root-level runtime payload staged by windows-reactor-setup: *.dll, *.pri,
# and the extension-less 'microsoft.ui.xaml' file.
Get-ChildItem -Path $targetDir -File |
    Where-Object { $_.Extension -in '.dll', '.pri' -or $_.Name -eq 'microsoft.ui.xaml' } |
    ForEach-Object { Copy-Item $_.FullName (Join-Path $dist $_.Name) -Force }

# Locale resource folders (af-za, de-de, zh-cn, ...). Skip Cargo build folders.
$excluded = @('build', 'deps', 'examples', 'incremental', '.fingerprint')
Get-ChildItem -Path $targetDir -Directory |
    Where-Object { $excluded -notcontains $_.Name } |
    ForEach-Object { Copy-Item $_.FullName (Join-Path $dist $_.Name) -Recurse -Force }

$count = (Get-ChildItem -Path $dist -Recurse -File).Count
Write-Host "Staged $count files into $dist"
Write-Host "Run: $dist\omniprog-app.exe"
