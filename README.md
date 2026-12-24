# OmniProg-rs

[![CI](https://github.com/physicsdolphin/OmniProg-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/physicsdolphin/OmniProg-rs/actions/workflows/ci.yml)
[![License: GPL-3.0-or-later](https://img.shields.io/badge/license-GPL--3.0--or--later-blue.svg)](LICENSE)

A native cross-platform chip programmer workbench and CLI for CH341A and XTW-5
programmers, written in Rust. The GUI is built with
[Winio](https://github.com/compio-rs/winio) native backends: **WinUI 3 on
Windows, Qt 6 on Linux, AppKit on macOS** — no Electron and no WebView.

[中文说明](README.zh-CN.md)

> The UI supports live Chinese/English switching (default Chinese). Prebuilt
> packages are unsigned.

![OmniProg-rs workbench on Linux/Qt 6](docs/app-screenshot.png)

## Features

- **Arbitrary ranges**: read, erase, program and verify any `(offset, length)`
  range, not only whole chips.
- **Read and write buffers**: keep a read-only readback buffer and an editable
  write buffer side by side. The virtualized HEX view supports per-byte
  differences, arbitrary selection, nibble editing, copy/paste, fill, Go to
  offset and dual-buffer sync scroll.
- **Diagnostics copy**: copy the selected HEX bytes, full operation log, results
  and selected chip details (including source provenance) from the Edit menu.
- **Differential programming**: enabled by default in the app (CLI: on by
  default, use `--full` to disable). The core reuses a complete readback baseline
  where available, otherwise reads erase units on demand, then performs
  read-modify-write while preserving data outside the target range.
- **Skip-blank programming (跳空)**: separate option (CLI `--skip-blank`).
  All-`0xFF` pages judged from the write buffer are skipped and remaining pages
  are programmed directly without read-modify-write or erase, assuming skipped
  areas are already blank on the chip.
- **Advanced operation options**: manual erase can preserve bytes outside the
  target range within the same erase unit (`preserve_outside`), and fast
  firmware verification can be disabled to force byte-for-byte readback.
- **Chip families**: SPI NOR (including SFDP, 3/4-byte addressing and security
  registers), 24xx I2C EEPROM, 93xx Microwire and SPI NAND (on-die ECC, bad-block
  handling and spare-area editing). Other database entries are searchable but
  read-only.
- **CH341A transport**: transaction-level wire protocol, queued IN transfers and
  three Windows driver backends (WinUSB, libusb-win32, WCH); Linux/macOS use
  native USB via `nusb`.
- **XTW-5 transport**: cross-platform native USB protocol backend with SPI speed
  selection, VCC override, channel selection, optional read/write boost, SPI
  training, cross-channel copy and device-side verify/blank checks. Extended
  functions depend on compatible XTW-5 device firmware; no XTW-5 firmware is
  distributed by this project.
- **Chip database**: the bundled upstream GPL database plus a public overlay
  generated from GPL-compatible open-source chip tables (4,148 records,
  including 2,438 SPI NOR records), with JEDEC-ID grouping, searchable aliases
  and pinned source metadata.
- **Bilingual UI**: switch between Chinese and English at runtime; existing
  logs, results and dialogs update immediately.
- **CLI**: the same core/engine, Mock workflows, CRC32, image conversion and
  hardware diagnostics.

## Downloads

Prebuilt packages are published on the
[Releases](https://github.com/physicsdolphin/OmniProg-rs/releases) page:

- **Linux x64**: `OmniProg-rs-v<version>-linux-x86_64.tar.gz` and
  `OmniProg-rs-v<version>-linux-x86_64.deb`. Run `omniprog-workbench` for the
  Qt 6 GUI or `omniprog` for the CLI.
- **Windows x64**: `OmniProg-rs-v<version>-windows-x64-portable.zip` (run
  `omniprog-workbench.exe`) and `OmniProg-rs-v<version>-windows-x64-cli.zip`
  (`omniprog.exe`).
- **macOS**: `OmniProg-rs-v<version>-macos-<arch>.zip` containing
  `OmniProg-rs.app` and the `omniprog` CLI.

Builds are not code-signed apart from macOS ad-hoc signing. Windows SmartScreen
or macOS Gatekeeper may show a warning.

### Linux USB permissions

Install the udev rules before connecting a programmer (do not run as root and do
not use `0666`):

```sh
sudo install -m 0644 packaging/linux/udev/99-omniprog-xtw5.rules /etc/udev/rules.d/
sudo install -m 0644 packaging/linux/udev/99-omniprog-ch341a.rules /etc/udev/rules.d/
sudo udevadm control --reload-rules
sudo udevadm trigger --subsystem-match=usb --attr-match=idVendor=1a86
```

See [packaging/linux/udev/README.md](packaging/linux/udev/README.md) for the
headless-session group rules. The `.deb` installs the desktop-seat rules and
reloads udev on install. Qt 6 Widgets runtime and Noto Sans CJK fonts are
recommended (`fonts-noto-cjk`).

### Windows runtime and drivers

The WinUI 3 backend requires the **Windows App Runtime** on Windows 10 1809+.
If `omniprog-workbench.exe` cannot load `Microsoft.WindowsAppRuntime.dll` /
`Microsoft.UI.Xaml.dll`, install the x64 Windows App Runtime from
<https://learn.microsoft.com/windows/apps/windows-app-sdk/downloads>. WebView2
is **not** required. If a `WindowsAppRuntimeInstall.exe` is bundled in the ZIP,
run it once.

Device drivers are not bundled:

- **CH341A WinUSB**: bind interface 0 to WinUSB with [Zadig](https://zadig.akeo.ie/).
- **CH341A libusb**: install libusb-win32 (`libusb0.sys`); place `libusb0.dll`
  beside `omniprog-workbench.exe` when using that backend.
- **CH341A WCH**: use the installed WCH CH341 driver.
- **XTW-5**: uses WinUSB; bind it with Zadig if needed.

Before connecting a chip, verify the programmer's socket VCC and logic level with
a multimeter. A 5 V programmer can damage 3.3 V or 1.8 V parts.

### macOS notes

macOS 11 or newer is required. The AppKit app is not sandboxed so it can claim
USB interfaces directly; new USB devices may still need approval in System
Settings. The release ZIP is ad-hoc signed unless signed with a Developer ID
during packaging; notarization is required for warning-free distribution.

## Quick start from source

Requirements: Rust 1.95+ (see `rust-toolchain.toml`), plus platform build tools:

- **Linux**: Qt 6 Widgets development files (`qt6-base-dev`,
  `qt6-base-dev-tools`, `libqt6widgets6`), a C++17 compiler and `pkg-config`.
- **Windows**: MSVC toolchain and Windows App SDK runtime files.
- **macOS**: Xcode Command Line Tools (AppKit / Objective-C++).

```sh
# Run the CLI without hardware
cargo run -p omniprog-cli -- --mock --chip nor read --out dump.bin --length 1024
cargo run -p omniprog-cli -- --mock --chip nor crc32 --offset 0 --length 0x100

# Run the native GUI (starts on the explicit simulator, disconnected)
cargo run -p omniprog-workbench -- --device mock-xtw5f

# Build release binaries
cargo build --locked --release -p omniprog-workbench -p omniprog-cli
```

Packaging scripts (outputs go to `dist/release/`):

```sh
# Linux: portable tar.gz + .deb (needs dpkg-deb)
packaging/linux/package.sh

# macOS: .app bundle zip (needs codesign/ditto; optional MACOS_SIGN_IDENTITY)
packaging/macos/package.sh

# Windows: portable GUI ZIP + CLI ZIP (optional -RuntimeInstaller path)
powershell -NoProfile -ExecutionPolicy Bypass -File tools/package-windows.ps1
```

## Tests

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
python -I tools/build_chip_db.py --check data/chips_imported.tsv
python -I tools/check_licenses.py
```

Automated tests use the Mock programmer and in-memory chip simulators. Real USB
paths, timing and chip-specific behavior must be confirmed on hardware. CI
builds and tests natively on Ubuntu, Windows and macOS; Linux also smoke-tests
the GUI under Xvfb with the simulator.

## Chip database

The bundled database combines:

- `data/IMSProg.Dat`: the unmodified 68-byte-record database from upstream
  [IMSProg](https://github.com/bigbigmdm/IMSProg) (GPL-3.0-or-later, 836 records).
- `data/chips_imported.tsv`: generated from GPL-compatible public chip tables
  (minipro `devices.h` and `infoic.xml`, flashrom, SNANDer and U-Boot) by
  `tools/build_chip_db.py`; pinned commits are in `tools/chip_db_sources.json`.
- `data/chip_corrections.tsv`: curated datasheet-verified corrections applied
  before JEDEC grouping.

Records with a JEDEC ID are merged by family + ID + size + voltage, keeping
different model names as searchable aliases. Source records and metadata are
kept in the default-collapsed “来源详情 / Source details” panel.

## Project layout

```
crates/omniprog-core       models, database, images, planning, operation core, protocols
crates/omniprog-transport  CH341A backends and XTW-5 USB transport
crates/omniprog-engine     typed command/event engine, sessions, tokens, revisioned buffers
crates/omniprog-platform   hotplug, sleep inhibition, diagnostics, platform timing
crates/omniprog-workbench  Winio native workbench (WinUI 3 / Qt 6 / AppKit)
crates/omniprog-cli        command-line interface and Mock workflows
crates/omniprog-testkit    in-memory programmer simulator and test support
data/                      bundled chip database and corrections
packaging/                 Linux desktop/udev/icon and macOS/Windows packaging
tools/                     chip database, license/release checks, Windows packaging
docs/                      public architecture notes
```

See [docs/architecture.md](docs/architecture.md) for the architecture overview.

## Limitations

- Real-hardware validation is incomplete for some transports, security-register
  operations, SPI NAND paths and the Windows/macOS GUI backends; use read-only
  checks first on sacrificial parts.
- Unsupported database families are intentionally read-only.
- XTW-5 firmware is not included, linked or licensed by this project. The
  firmware-update feature only accepts files supplied separately by the user.
- No installer, Authenticode signing or automatic updater yet.

## License and credits

OmniProg-rs is licensed under **GPL-3.0-or-later**. See [LICENSE](LICENSE),
[NOTICE.md](NOTICE.md) and [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

Protocol and database-format work builds on
[IMSProg](https://github.com/bigbigmdm/IMSProg) by Mikhail Medvedev and
contributors (GPL-3.0-or-later). The public chip overlay uses data from minipro,
flashrom, SNANDer and U-Boot under their respective GPL-compatible licenses.
