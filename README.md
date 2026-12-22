# OmniProg-rs

[![CI](https://github.com/physicsdolphin/OmniProg-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/physicsdolphin/OmniProg-rs/actions/workflows/ci.yml)
[![License: GPL-3.0-or-later](https://img.shields.io/badge/license-GPL--3.0--or--later-blue.svg)](LICENSE)

A Rust-native Windows programmer with a WinUI 3 desktop app and a CLI. It supports
CH341A programmers (WinUSB, libusb-win32 and WCH driver backends), XTW-5 over
WinUSB, and a built-in Mock programmer for testing without hardware.

[中文说明](README.zh-CN.md)

> The application UI supports live Chinese/English switching (default Chinese). Prebuilt packages are unsigned.

![OmniProg-rs application window](docs/app-screenshot.png)

## Features

- **Arbitrary ranges**: read, erase, program and verify any `(offset, length)`
  range, not only whole chips.
- **Read and write buffers**: keep a read-only readback buffer and an editable
  write buffer side by side. The HEX view supports per-byte differences,
  arbitrary selection, nibble editing, copy/paste and fill.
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
- **Chip families**: SPI NOR (including SFDP, 3/4-byte addressing and security
  registers), 24xx I2C EEPROM, 93xx Microwire and SPI NAND (on-die ECC, bad-block
  handling and spare-area editing). Other database entries are searchable but
  read-only.
- **CH341A transport**: transaction-level wire protocol, queued IN transfers and
  three driver backends. The SPI clock is fixed by CH341A hardware.
- **XTW-5 transport**: separate WinUSB protocol backend with SPI speed selection,
  VCC override, channel selection, optional read/write boost, SPI training,
  cross-channel copy and optional device-side verify/blank checks. These
  extended functions depend on compatible XTW-5 device firmware; no XTW-5
  firmware is distributed by this project.
- **Chip database**: the bundled upstream GPL database plus a public overlay
  generated from GPL-compatible open-source chip tables. The overlay has 4,148
  records (including 2,438 SPI NOR records), covering SPI NOR, I2C/Microwire
  EEPROM, SPI NAND and clearly-labelled unsupported families, with JEDEC-ID
  grouping and searchable aliases. Every public overlay record carries a pinned
  source URL in its metadata.
- **Bilingual UI**: switch between Chinese and English at runtime from the title
  bar; existing logs, results and dialogs update immediately.
- **CLI**: the same core engine, Mock workflows, CRC32, image conversion, and
  hardware smoke-test commands.

## Downloads

Prebuilt Windows packages are published on the
[Releases](https://github.com/physicsdolphin/OmniProg-rs/releases) page. Extract a
portable ZIP and run `omniprog-app.exe`; the package is self-contained and needs
no installer. The CLI is available as `omniprog.exe`.

The builds are not Authenticode-signed, so Windows SmartScreen may show a
warning. Device drivers are not bundled:

- **CH341A WinUSB**: bind interface 0 to WinUSB with [Zadig](https://zadig.akeo.ie/).
- **CH341A libusb**: install the libusb-win32 driver (`libusb0.sys`); the app
  loads `libusb0.dll` at runtime.
- **CH341A WCH**: use the installed WCH CH341 driver.
- **XTW-5**: uses WinUSB; install/bind it with Zadig if needed.

Before connecting a chip, verify the programmer's socket VCC and logic level with
a multimeter. A 5 V programmer can damage 3.3 V or 1.8 V parts.

## Quick start from source

Requirements: Windows x64, Rust 1.95+ with the MSVC toolchain, and the Windows
App SDK build prerequisites. The repository `rust-toolchain.toml` follows the
latest stable Rust toolchain and includes `rustfmt` and `clippy`.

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
