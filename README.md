# OmniProg-rs

[![CI](https://github.com/physicsdolphin/OmniProg-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/physicsdolphin/OmniProg-rs/actions/workflows/ci.yml)
[![License: GPL-3.0-or-later](https://img.shields.io/badge/license-GPL--3.0--or--later-blue.svg)](LICENSE)

A Rust-native Windows programmer with a WinUI 3 desktop app and a CLI. It supports
CH341A programmers (WinUSB, libusb-win32 and WCH driver backends), CH347T/F
over the WCH driver, XTW-5 over WinUSB, XTW100/XTW100PRO and Minpro-I over
libusb-win32, EZP2025 over its driverless HID interface, XTW-3 over its USB
mass-storage mailbox protocol, and a built-in Mock programmer for testing
without hardware.

[中文说明](README.zh-CN.md)

> The application UI supports live Chinese/English switching (default Chinese). Prebuilt packages are unsigned.

![OmniProg-rs application window](docs/app-screenshot.png)

## Features

- **Arbitrary ranges**: read, erase, program and verify any `(offset, length)`
  range, not only whole chips.
- **Read and write buffers**: keep a read-only readback buffer and an editable
  write buffer side by side. The HEX view supports per-byte differences,
  arbitrary selection, nibble editing, copy/paste and fill. Buffers survive
  disconnect/reconnect, hotplug and backend changes; changing chips keeps the
  same-capacity buffers, pads larger capacities with `0xFF`, and asks whether to
  keep the leading part or clear both buffers when the new chip is smaller.
- **Differential programming**: enabled by default in the app (CLI: on by
  default, use `--full` to disable). The core reuses a complete readback baseline
  where available, otherwise it reads erase units on demand, then performs
  read-modify-write while preserving data outside the target range.
- **Skip-blank programming (跳空)**: separate option (CLI `--skip-blank`).
  All-`0xFF` pages judged from the write buffer are skipped and remaining pages
  are programmed directly without read-modify-write or erase, assuming skipped
  areas are already blank on the chip. When combined with differential write,
  no automatic blank check is performed; skip-blank still runs directly and the
  log reminds the user to confirm blankness first (for example via an explicit
  blank check or erase).
  The Erase button's right-click menu also offers `跳空擦除` / Skip Blank Erase
  (CLI `erase --skip-blank`): affected SPI NOR erase units are read first and
  only units containing non-`0xFF` target data are erased; blank units are
  skipped, and partial ranges preserve outside bytes via RMW.
- **Chip families**: SPI NOR (including SFDP, 3/4-byte addressing and security
  registers), 24xx I2C EEPROM, 93xx Microwire, 25xx/95xx SPI EEPROM, 45xx
  DataFlash, SWD ARM targets (through the XTW-3 high-level memory engine) and
  SPI NAND (on-die ECC, bad-block handling and spare-area editing). Other
  database entries are searchable but read-only.
- **CH341A transport**: transaction-level wire protocol, queued IN transfers and
  three driver backends. The SPI clock is fixed by CH341A hardware.
- **CH347 transport**: direct WCH `CH341WDM` driver transport for CH347T/CH347F
  with raw SPI block read/write, I2C streams, seven selectable SPI clock steps
  from 30 MHz down to 468.75 kHz, host-side SPI speed auto-training and explicit
  target SPI mode selection (Mode 0–3 via the GUI `SPI模式` dropdown or CLI
  `--spi-mode`, default Mode 0; Mode 3 shows a warning dialog because CH347T
  can corrupt writes whose final byte has LSB=1). Short commands use the
  `0xC2` full-duplex path with auto-releasing chip select and a 350 µs initial
  status-poll delay. CH347T 60 MHz reads can show sparse 0→1 sampling errors
  (Mode 3 and Fast Read did not help; 30 MHz reads were clean), so the
  selectable base clock is capped at 30 MHz and the CH347 band provides Read
  Boost and Write Boost checkboxes like XTW-5: Read Boost doubles data-read
  transactions (30→60 MHz) with a risk confirmation dialog for the 30 MHz +
  Read Boost combination, while Write Boost doubles the program/erase phase
  and leaves readback verification at the base clock. Training probes all
  eight equal partitions with multiple reference blocks and a sustained 200 ms
  read check, then optionally validates the 30 MHz + Read Boost (60 MHz) stage
  by comparing a boosted 1 MiB readback against a 30 MHz snapshot; it normally
  selects 30 MHz on W25Q256FV. CLI adds `--read-boost` and
  `--write-boost`.
- **XTW-5 transport**: separate WinUSB protocol backend with SPI speed selection,
  VCC override, channel selection, per-channel `0x38` presence detection,
  hardware-version reporting from `0x11`, optional read/write boost, host-side
  SPI training, cross-channel copy and optional device-side verify/blank
  checks. SPI speed training works with stock XTW-5 firmware; the optional
  36 MHz read boost uses modified firmware (`.8R`+). No XTW-5 firmware is
  distributed by this project.
- **XTW100 / XTW100PRO transport**: libusb-win32 backend for the 2014 XTW100
  programmer whose STM32F103 firmware runs the 25-series SPI and 24-series I2C
  protocols itself. Eight SPI clock steps (36 MHz down to 281.25 kHz),
  host-side SPI speed auto-training, chip detection, page-aligned read/write
  and whole-chip SPI erase (24-series erase writes 0xFF over any range). The
  vendor protocol has no voltage or channel control and no firmware update
  command; no firmware is bundled.
- **Minpro-I transport**: libusb-win32 backend for the Yaojie Minpro-I
  (CH552G) programmer whose firmware runs the 25-series SPI and 24-series I2C
  protocols. Minpro-I shares the `1FC8:300B` VID/PID and libusb-win32 driver
  with XTW100; OmniProg-rs distinguishes them by their USB endpoint layout
  (XTW100 `04/05/85`; Minpro-I `02/01/82` for the `WinUSBComm` big-endian
  command variant or `01/02/81` for the `WinUSB1` little-endian variant)
  instead of misidentifying Minpro-I as XTW100. Supports chip detection
  (including the legacy SPI subtype), page-aligned read/write, whole-chip SPI
  erase, whole-chip per-page and partial-range 24-series erase, the `00/0B`
  4-byte address mode for chips larger than 16 MiB, and hardware/firmware/
  serial info from `00/0C` (shown in the connection details and available via
  CLI `info`). The protocol has no voltage selection; the vendor's GD32-only
  `00/0D` firmware-upgrade command is intentionally not implemented (CH552G
  uses hardware DFU with WCHISPTool), and no firmware is bundled.
- **EZP2025 transport**: driverless HID vendor-defined programmer (VID
  `C251` / PID `1C01`, manufacturer `YaoJie-USBProg`, product `WinUSBCom`,
  bound to the in-box `HidUsb` driver). Firmware-side 25/24/93/95-series
  protocols use 64-byte HID feature-report commands (configure, JEDEC ID,
  setup, erase/status, family probe, end) and feature reports 2–7 for data
  chunks up to 528 bytes. Supports SPI NOR, 24xx I2C EEPROM, 93xx Microwire,
  25xx and 95xx SPI EEPROM mapped from OmniProg chip metadata. SPI flash
  whole-chip erase uses the vendor `0x8000` command; partial SPI erase is
  implemented as a read/erase/restore cycle because the firmware exposes no
  sector erase. The app adds an `EZP2025 (HID)` interface entry with a
  3.3 V profile and an EZP2025 1.8 V adapter profile that triggers the same
  physical-adapter warning dialog as CH341A/CH347, includes EZP2025 in startup
  auto-probe and HID hotplug notifications, and the CLI accepts
  `--driver ezp2025`. The EZP2025 parameter band exposes the vendor eight-step
  speed selector (12 MHz down to 95 kHz; its first `Auto train` entry and the
  green `自动训练` button use the same host-side training as XTW-5/XTW100/CH347:
  the slowest 95 kHz index is the safe baseline, candidates are tested
  fastest-first from 12 MHz with sustained multi-block reference probes, and
  the first passing index is selected), explicit read-ID, Extend settings and
  batch burn-on-insert controls.
  Host functionality aligned with the vendor app
  includes the raw chip-ID command `0x01`, raw fuse/lock byte read/write
  (`0x03`/`0x04`/`0x06`, up to 43 bytes), 32-bit little-endian serial-number
  patching with auto increment/decrement after a successful auto cycle,
  load-file-at-address (BIN/HEX/IHEX/EEP/SREC/S19/S28/S37/MOT, with `.eep`
  format sniffing and `.cap` 2048-byte header skip), byte / 16-bit
  little-endian word / random non-0xFF buffer fill modes, Serial and Fuse/Lock
  steps in the auto sequence, and batch burn-on-insert mode that polls chip
  presence and runs the auto sequence with the selected chip once per inserted
  chip until it is removed. The CLI adds `--ezp-speed`, `read-id`,
  `write --serial-number/--serial-offset`, and `fuse read/write/lock-read/
  lock-write`; CLI `spi-train` also works with EZP2025. The protocol has no
  software voltage switch; 1.8 V targets
  require the EZP2025 1.8 V adapter. No vendor database or firmware is
  bundled.
- **XTW-3 transport**: USB mass-storage mailbox protocol for the CH32V-based
  XTW-3 programmer (it enumerates as a small removable volume, VID `1A86` / PID
  `5722`, label `YGSDTR`). Chip detection, block read, page-aligned write and
  erase run in the device firmware; the host speaks framed CRC-16 commands
  through `Write.Temp` / `Read.Temp`. Supports SPI NOR and 24-series I2C with
  chip-metadata voltage/configuration codes. Socket modes (Normal CH1, Dual
  CH1&CH2), command `0x38` channel-presence checks, hardware/firmware/
  serial details from command `0x11` and all vendor chip types are supported:
  SPI NOR (type 1), 24xx I2C EEPROM (type 2), 25xx SPI EEPROM (type 3),
  AT45 DataFlash (type 4), 93xx Microwire (type 5), 95xx SPI EEPROM (type 6)
  and SWD ARM targets (type 7). Full-chip erase uses the hardware `0x32` phase
  sequence for types 1/4/7 and a `0x35` all-`0xFF` stream for types 2/3/5/6;
  page write/erase paths preserve bytes outside the selected range. Offline-
  project onboard storage helpers (`0x44` configuration upload and
  channel-1/type-1 `0x34`/`0x35` read/write/verify) are exposed via CLI
  `xtw3-onboard-*` and `xtw3-config-upload`. Connection, info queries, reading,
  no-chip detection and read-only onboard-storage access are validated on
  hardware; write/erase/I2C/Microwire/EEPROM/DataFlash/SWD and onboard write
  paths await testing with target chips. The vendor host has no SPI clock-switch
  command (the XTW-3 uses fixed firmware timing); offline project manager UI,
  OTP/serial-number fields and mass-production looping are not implemented.
  Firmware-update commands (`0xF0`–`0xF3`) are encapsulated in a dedicated
  module and are never used by normal programmer operations. The app's XTW-3
  `固件更新` button follows the XTW-5 flow: it accepts only `.iap` packages,
  validates the vendor container layout (header signature, directory and
  `iap.bin` bounds) and extracts the padded `iap.bin` payload, rejecting
  malformed files before any device I/O. Only confirming the dialog enters
  BOOT mode (`0xF0`) and flashes the image (padded `0xF1` chunks, `0xF3` MD5
  verification, `0xF2` reboot); cancelling sends nothing. Custom `.iap`
  packages with the valid container layout are accepted. This update path was
  implemented from static protocol analysis and has not been hardware-tested;
  no XTW-3 firmware is bundled, so only use an `.iap` package matching the
  XTW-3 hardware and keep a recovery path.
- **Multi-programmer tabs and auto-assignment**: the top-left tab strip has
  four fixed-width numbered tabs (1–4); each tab preserves its own live
  session, interface/profile/device selection, XTW-5/XTW-3 parameters, selected
  chip, read/write buffers, range, HEX/security view, write options and logs
  when switching. The selected tab is green with a bold digit, other tabs with
  a live physical programmer are light blue, and empty slots stay hollow grey.
  The app runs one automatic multi-device probe on startup and finishes on tab
  1. Auto-probe scans every supported interface, logs all discovered programmer
  devices (for example CH347 and XTW-3 at the same time), connects a single
  device to the current tab, or assigns multiple openable devices sequentially
  to tabs 1–4 (tab 1 CH347, tab 2 XTW-3, ...) with each assignment listed in the
  completion log, falling back to Mock only when no physical device can be
  opened. Identical programmers on the same backend are tracked by stable
  device ids (HID/WCH interface path, XTW-3 drive or USB bus/address), keep
  their compatible 1.8 V adapter profile selection, and are closed per-tab
  when only that specific device is unplugged.
- **Chip database**: the bundled upstream GPL database plus a public overlay
  generated from GPL-compatible open-source chip tables. The overlay has 4,153
  records (including 2,438 SPI NOR records), covering SPI NOR, I2C/Microwire/
  25xx/95xx EEPROM, 45xx DataFlash, SWD ARM targets, SPI NAND and clearly-
  labelled unsupported families, with JEDEC-ID grouping and searchable aliases.
  Every public overlay record carries a pinned source URL in its metadata.
- **Bilingual UI**: switch between Chinese and English at runtime from the title
  bar; existing logs, results and dialogs update immediately.
- **CLI**: the same core engine, Mock workflows, CRC32, image conversion, and
  hardware smoke-test commands.

## Downloads

Prebuilt Windows packages are published on the
[Releases](https://github.com/physicsdolphin/OmniProg-rs/releases) page for both
`windows-x64` and `windows-arm64`. Extract the portable ZIP matching your system
and run `omniprog-app.exe`; the package is self-contained and needs no installer.
The same portable ZIP also includes the CLI as `omniprog.exe` beside
`omniprog-app.exe` (no separate CLI ZIP is published). The ARM64 build runs
natively on Windows on ARM; programmer support depends on whether the device
driver is available for ARM64.

The builds are not Authenticode-signed, so Windows SmartScreen may show a
warning. Device drivers are not bundled:

- **CH341A WinUSB**: bind interface 0 to WinUSB with [Zadig](https://zadig.akeo.ie/).
- **CH341A libusb** / **XTW100** / **Minpro-I**: install the libusb-win32 driver
  (`libusb0.sys`); the app loads `libusb0.dll` at runtime. Both the XTW100 and
  Minpro-I vendor packages ship a libusb-win32 installer; they share the same
  VID/PID and driver, and the app distinguishes them by their actual USB
  endpoint layout.
- **CH341A WCH** / **CH347**: use the installed WCH CH341PAR/CH341WDM driver
  (64-bit `CH341W64.SYS`). Old 32-bit-era CH341 drivers fail to start CH347
  MI_02; install the current CH341PAR package if the SPI interface is missing.
- **XTW-5**: uses WinUSB; install/bind it with Zadig if needed.
- **EZP2025**: no driver installation is needed; Windows binds it to the
  in-box `HidUsb` driver (shown as a vendor-defined HID device). For 1.8 V
  chips select the EZP2025 1.8 V adapter profile and install the physical
  1.8 V adapter.
- **XTW-3**: no driver installation is needed; Windows exposes it as a
  removable mass-storage volume. Close the vendor app that uses the same volume
  before connecting.

Before connecting a chip, verify the programmer's socket VCC and logic level with
a multimeter. A 5 V programmer can damage 3.3 V or 1.8 V parts.

## Quick start from source

Requirements: Windows x64 or ARM64, Rust 1.95+ with the MSVC toolchain, and the
Windows App SDK build prerequisites. The repository `rust-toolchain.toml`
follows the latest stable Rust toolchain and includes `rustfmt` and `clippy`.

```powershell
# Run the CLI without hardware
cargo run -p omniprog-cli -- --mock --chip nor read --out dump.bin --length 1024
cargo run -p omniprog-cli -- --mock --chip nor crc32 --offset 0 --length 0x100

# Build and stage the self-contained GUI (dist\omniprog-app-release)
powershell -NoProfile -ExecutionPolicy Bypass -File tools/build.ps1

# Build the CLI
cargo build --locked --release -p omniprog-cli
```

`tools/build.ps1` uses `windows-reactor-setup` to stage Windows App Runtime
2.6.4 and WebView2 files beside `omniprog-app.exe`. The optional
`python -I tools/fetch-reactor-runtime.py --workers 24` step prefetches the
runtime cache before the first build.

## Tests

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
python -I tools/build_chip_db.py --check data/chips_imported.tsv
```

Automated tests use the Mock programmer and in-memory chip simulators. Real USB
paths, timing and chip-specific behavior must be confirmed on hardware.

## Chip database

The bundled database combines:

- `data/IMSProg.Dat`: the unmodified 68-byte-record database from the upstream
  [IMSProg](https://github.com/bigbigmdm/IMSProg) project (GPL-3.0-or-later,
  836 records).
- `data/chips_imported.tsv`: generated from GPL-compatible public chip tables
  (minipro `devices.h` and `infoic.xml`, flashrom, SNANDer and U-Boot) by
  `tools/build_chip_db.py`. See `tools/chip_db_sources.json` for pinned upstream
  commits.
- `data/chip_corrections.tsv`: curated datasheet-verified corrections applied
  before JEDEC grouping.

Records with a JEDEC ID are merged by family + ID + size + voltage, keeping
different model names as searchable aliases. Source records and metadata are
kept in the default-collapsed “来源详情” panel. Normal builds and tests do not
need the upstream source checkouts; only regenerating the overlay does.

## Project layout

```
crates/omniprog-core       models, database, images, planning, operation engine, protocols
crates/omniprog-transport  CH341A backends and XTW-5 USB transport
crates/omniprog-app        WinUI 3 desktop application
crates/omniprog-cli        command-line interface and Mock workflows
crates/omniprog-testkit    in-memory programmer simulator and test support
data/                      bundled chip database and corrections
tools/                     build, packaging and chip-database generator scripts
docs/                      public architecture notes and screenshot
vendor/windows-reactor     locally patched windows-reactor 0.101.0 (MIT OR Apache-2.0)
```

See [docs/architecture.md](docs/architecture.md) for a host-side architecture
overview.

## Limitations

- The UI defaults to Chinese and can be switched to English at runtime.
- Real-hardware validation is incomplete for some transports, security-register
  operations and SPI NAND paths; use read-only checks first on sacrificial parts.
- Unsupported database families are intentionally read-only.
- XTW-5 firmware is not included, linked or licensed by this project. The
  firmware-update feature only accepts files provided separately by the user;
  obtain firmware from the device vendor.
- No installer, code signing or automatic updater yet.

## License and credits

OmniProg-rs is licensed under **GPL-3.0-or-later**. See [LICENSE](LICENSE),
[NOTICE.md](NOTICE.md) and [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

Protocol and database-format work builds on
[IMSProg](https://github.com/bigbigmdm/IMSProg) by Mikhail Medvedev and
contributors (GPL-3.0-or-later). The public chip overlay uses data from minipro,
flashrom, SNANDer and U-Boot under their respective GPL-compatible licenses; see
[THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) and `licenses/`.
