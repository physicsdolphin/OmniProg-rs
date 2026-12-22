<#
.SYNOPSIS
Build omniprog-app and stage a self-contained distribution folder.

.DESCRIPTION
1. Optionally prefetches the Windows App Runtime caches with parallel range
   requests (tools/fetch-reactor-runtime.py) so windows-reactor-setup does not
   have to download 172 MB over a single slow curl connection.
2. Runs `cargo build -p omniprog-app` for the selected profile.
3. Copies the executable and every Reactor runtime file (DLLs, PRI, language
   resource folders) staged by windows-reactor-setup into dist/.

.PARAMETER Profile
Cargo profile to build: release (default) or debug.

.PARAMETER SkipPrefetch
Skip the runtime cache prefetch step.

.EXAMPLE
pwsh tools/build.ps1
pwsh tools/build.ps1 -Profile debug
#>
param(
    [ValidateSet('debug', 'release')]
    [string]$Profile = 'release',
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

$cargoArgs = @('build', '-p', 'omniprog-app', '--locked')
if ($Profile -eq 'release') {
    $cargoArgs += '--release'
}
& cargo @cargoArgs
if ($LASTEXITCODE -ne 0) {
    throw "cargo build failed with exit code $LASTEXITCODE"
}

$targetDir = Join-Path $root (Join-Path 'target' $Profile)
$exe = Join-Path $targetDir 'omniprog-app.exe'
if (-not (Test-Path $exe)) {
    throw "Build output not found: $exe"
}

$dist = Join-Path $root (Join-Path 'dist' "omniprog-app-$Profile")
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
