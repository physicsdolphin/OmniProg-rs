# SPDX-License-Identifier: GPL-3.0-or-later
# Build Windows portable GUI and CLI ZIPs.
#
# Usage:
#   powershell -NoProfile -ExecutionPolicy Bypass -File tools/package-windows.ps1 `
#     [-Version 0.1.0] [-SkipBuild] [-RuntimeInstaller path\to\WindowsAppRuntimeInstall.exe]
param(
    [string]$Version = "",
    [switch]$SkipBuild,
    [string]$RuntimeInstaller = ""
)

$ErrorActionPreference = "Stop"
$Root = Split-Path -Parent $PSScriptRoot
Set-Location $Root

if (-not $Version) {
    $match = Select-String -Path Cargo.toml -Pattern '(?m)^version\s*=\s*"([^"]+)"' | Select-Object -First 1
    if (-not $match) { throw "Could not determine workspace version from Cargo.toml" }
    $Version = $match.Matches[0].Groups[1].Value
}

if (-not $SkipBuild) {
    cargo build --locked --release -p omniprog-workbench -p omniprog-cli
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
}

$Gui = "target\release\omniprog-workbench.exe"
$Cli = "target\release\omniprog.exe"
foreach ($binary in @($Gui, $Cli)) {
    if (-not (Test-Path $binary)) {
        throw "Missing $binary; run without -SkipBuild first"
    }
}

$Out = Join-Path $Root "dist\release"
New-Item -ItemType Directory -Force -Path $Out | Out-Null

function Copy-Legal([string]$Destination) {
    New-Item -ItemType Directory -Force -Path (Join-Path $Destination "licenses") | Out-Null
    Copy-Item LICENSE, NOTICE.md, THIRD_PARTY_NOTICES.md -Destination $Destination -Force
    Copy-Item "licenses\*" -Destination (Join-Path $Destination "licenses") -Force
}

function Copy-RuntimeInstaller([string]$Destination) {
    if (-not $RuntimeInstaller) { return }
    if (-not (Test-Path $RuntimeInstaller)) {
        throw "Runtime installer not found: $RuntimeInstaller"
    }
    Copy-Item $RuntimeInstaller -Destination (Join-Path $Destination "WindowsAppRuntimeInstall.exe") -Force
}

# ---- Portable GUI ZIP -----------------------------------------------------
$GuiName = "OmniProg-rs-v$Version-windows-x64-portable"
$GuiStage = Join-Path $Out $GuiName
$GuiZip = Join-Path $Out "$GuiName.zip"
Remove-Item $GuiStage, $GuiZip -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force -Path $GuiStage | Out-Null
Copy-Item $Gui -Destination (Join-Path $GuiStage "omniprog-workbench.exe") -Force
Copy-Legal $GuiStage
Copy-RuntimeInstaller $GuiStage
$GuiReadme = @"
OmniProg-rs $Version for Windows x64

Run:
  omniprog-workbench.exe      # native WinUI 3 workbench
  omniprog.exe --help         # CLI (in the separate CLI ZIP or built from source)

Requirements:
  - Windows 10 1809 or newer (x64) / Windows 11.
  - The WinUI 3 backend uses the Windows App Runtime. If the app reports that
    Microsoft.WindowsAppRuntime.dll / Microsoft.UI.Xaml.dll cannot be loaded,
    install the Windows App Runtime x64 from:
      https://learn.microsoft.com/windows/apps/windows-app-sdk/downloads
    If WindowsAppRuntimeInstall.exe is bundled in this archive, run it once.
  - WebView2 is NOT required; OmniProg does not use a WebView.

Drivers / USB access:
  - CH341A WinUSB: bind interface 0 to WinUSB with Zadig (https://zadig.akeo.ie/).
  - CH341A libusb: install libusb-win32 (libusb0.sys); place libusb0.dll beside
    omniprog-workbench.exe if needed.
  - CH341A WCH: use the installed WCH CH341 driver.
  - XTW-5: uses WinUSB; bind it with Zadig if needed.

XTW-5 firmware is not included; obtain firmware from the hardware vendor.
"@
Set-Content -Path (Join-Path $GuiStage "README-Windows.txt") -Value $GuiReadme -Encoding utf8
Compress-Archive -Path $GuiStage -DestinationPath $GuiZip -CompressionLevel Optimal
Remove-Item $GuiStage -Recurse -Force

# ---- CLI ZIP --------------------------------------------------------------
$CliName = "OmniProg-rs-v$Version-windows-x64-cli"
$CliStage = Join-Path $Out $CliName
$CliZip = Join-Path $Out "$CliName.zip"
Remove-Item $CliStage, $CliZip -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force -Path $CliStage | Out-Null
Copy-Item $Cli -Destination (Join-Path $CliStage "omniprog.exe") -Force
Copy-Legal $CliStage
$CliReadme = @"
OmniProg-rs $Version CLI for Windows x64

Run:
  omniprog.exe --help

Driver notes mirror the GUI package: CH341A supports WinUSB (Zadig), libusb
(libusb0.dll beside the executable) and the WCH driver; XTW-5 uses WinUSB.
No XTW-5 firmware is included.
"@
Set-Content -Path (Join-Path $CliStage "README-Windows.txt") -Value $CliReadme -Encoding utf8
Compress-Archive -Path $CliStage -DestinationPath $CliZip -CompressionLevel Optimal
Remove-Item $CliStage -Recurse -Force

Write-Host "Built Windows release archives in $Out"
Get-ChildItem $Out -Filter "*.zip" | ForEach-Object {
    Write-Host ("  {0} ({1:N0} bytes)" -f $_.Name, $_.Length)
}
