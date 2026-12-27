# Product

<!-- impeccable:product-schema 1 -->

## Platform

adaptive

## Users

Primary users are repair technicians and hardware hobbyists working with flash memory chips — BIOS/UEFI, router, console and embedded boards. They connect a CH341A or XTW-5/XTW-5F USB programmer to a target chip and need to detect the chip, read it, inspect or replace the image, write it back and verify the result without losing data.

Secondary audiences (embedded/firmware engineers, small-batch programming operators) are served by the same workbench and CLI, but trade-offs favor the repair/hobbyist user.

## Product Purpose

OmniProg-rs is a Rust-native chip programmer: a desktop workbench and CLI sharing one UI-independent engine. On this branch the workbench targets Linux (Qt 6) and macOS (AppKit); Windows keeps the WinUI 3/reactor application on `main`. It reads, erases, programs, verifies, blank-checks and edits SPI NOR, 24xx I2C EEPROM, 93xx Microwire, 25xx/95xx SPI EEPROM, 45xx DataFlash, SWD ARM and SPI NAND chips, with CH341A and XTW-5 transports on Linux/macOS (the synced 0.2.0 Windows-only backends are compiled on Windows builds), and an explicit in-memory Mock programmer for hardware-free use and testing.

Success means the user reaches a reliable read/edit/write/verify result quickly and simply, with the tool feeling fast and direct rather than weighed down by ceremony.

## Positioning

**Speed first.** The project was born because programming an XTW-5 with this software is dramatically faster than with vendor software/firmware — the user reports about 1 MB/s here versus about 0.2 MB/s with vendor software. The durable positioning to record is "speed first"; the 1 MB/s figure must not be set as a committed goal or benchmark.

Secondary positions:

- **Cross-platform multi-programmer native app** — one shared Rust engine and CLI surface; Windows ships the WinUI 3/reactor app from `main`, Linux and macOS ship the Winio Qt 6/AppKit workbench from this branch.
- **Open chip database with provenance** — the bundled GPL database plus generated public overlay, grouped by JEDEC ID, with searchable aliases and pinned per-record source URLs.

The "safe differential workbench" capabilities (arbitrary ranges, dual buffers, differential write, skip-blank, mutation gates) exist in the product, but they are explicitly **not** a primary positioning goal. Keep the product simple and straightforward; do not over-safe-guard.

## Operating Context

- Used at a repair or hobby bench: a programmer is connected over USB, a chip is selected/detected, and read, edit, write and verify steps are run through the workbench or CLI.
- CH341A uses native `nusb` access on Linux/macOS (usbfs/IOKit with udev rules); Windows adds WinUSB, libusb-win32 and WCH driver backends. XTW-5 uses WinUSB on Windows and native `nusb` on Linux/macOS.
- Documented hardware safety note: verify the programmer's socket VCC and logic level with a multimeter before connecting a chip; a 5 V programmer can damage 3.3 V or 1.8 V parts.
- Workflows cover arbitrary `(offset, length)` operations; a read-only readback buffer beside an editable write buffer; HEX editing with diffs, selection, nibble editing, copy/paste and fill; images in raw binary, Intel HEX, Motorola S-record, ASUS CAP, EEP and NAND main/spare layouts; CRC32, image conversion, SFDP, security registers, bad-block scan, pattern check, benchmark and user-supplied XTW-5 firmware upload.
- The UI is bilingual (Chinese default, live switch to English); engine messages are locale-free IDs, so logs, results and dialogs update immediately on switch.
- This branch owns the Linux/macOS Winio workbench and release pipeline; Windows releases are built from `main` with the WinUI 3/reactor app. The shared core, transport, CLI commands and chip database are synced with `main` 0.2.0; the workbench engine exposes the shared cross-platform command set.

## Capabilities and Constraints

- **Chip families:** SPI NOR (including SFDP, 3/4-byte addressing and security registers), 24xx I2C EEPROM, 93xx Microwire and SPI NAND (on-die ECC, bad-block handling, spare-area editing) work over the cross-platform CH341A/XTW-5 protocols. The 25xx/95xx SPI EEPROM, 45xx DataFlash and SWD ARM additions from 0.2.0 use the synced XTW-3 high-level memory backend on Windows builds; on Linux/macOS they are searchable/geometry-aware but read-only without a native backend. Other database entries are searchable but read-only.
- **Transports:** on Linux/macOS, CH341A and XTW-5 via native `nusb`; Windows-only 0.2.0 backends (CH347, XTW100, Minpro-I, EZP2025, XTW-3, CH341A libusb/WCH) are compiled and exposed on Windows builds only. XTW-5 supports SPI speed selection, VCC override, channel selection, optional read/write boost, SPI training, cross-channel copy and optional device-side verify/blank checks (firmware-dependent); Mock programmer profiles (XTW-5F, CH341A, generic) with deterministic contents and fault injection.
- **Chip database:** unmodified upstream `data/IMSProg.Dat` (836 records) plus generated public overlay `data/chips_imported.tsv` (4,153 records, of which 2,438 SPI NOR) from GPL-compatible open-source tables pinned in `tools/chip_db_sources.json` and `data/chip_corrections.tsv`. Grouping is by family + JEDEC ID + size + voltage, with aliases, voltage-conflict notes and `公开来源:` provenance metadata.
- **Operations:** arbitrary-range read, erase, program and verify; differential write by default (read-modify-write preserving data outside the target range); separate skip-blank (`--skip-blank`) for all-0xFF pages; minimal erase units; optional verify-after-write with fast on-device verify when the programmer supports it; buffer copy/swap/clear, file load/save (BIN/HEX/S-record/CAP/EEP), byte/word/random fill, paste and nibble edits; the CLI reuses the same core engine and Mock workflows plus the synced 0.2.0 commands.
- **Engine (factual current state):** a UI-independent `omniprog-engine` carries typed commands/events, explicit simulator-only connections (real-device failures never fall back to Mock), prepared single-use mutation tokens bound to session/chip/range/buffer state, re-detection before mutation, indeterminate-state blocking after interrupted mutations, and revisioned buffer patches. Platform crate provides hotplug notifications, sleep inhibition while a real mutation is armed, and typed USB diagnostics.
- **Targets:** Linux (Qt 6) and macOS (AppKit) on x64 and arm64 are the release targets of this branch's Winio workbench; Windows ships the WinUI 3/reactor app from `main`. Desktops share the synced engine, transport core, CLI commands and chip database.
- **Licensing and distribution:** GPL-3.0-or-later; no XTW-5 firmware, modified firmware, patch sources/recipes or proprietary vendor packages are distributed — the firmware-update action only uploads a file the user supplies. Prebuilt packages are portable; builds are unsigned apart from macOS ad-hoc signing.
- **No external state:** the chip database is embedded in the binary, logs live in memory, and the user explicitly chooses file paths.
- **Validation status:** automated tests use Mock and in-memory chip simulators; real USB paths, timing and chip-specific behavior remain incomplete for some transports, security-register operations and SPI NAND paths and must be confirmed on hardware (prefer read-only checks on sacrificial parts first).
- **Explicitly undecided:** no fixed throughput target (1 MB/s is not a committed goal); no formal accessibility standard beyond keyboard-first operation and readable contrast.

## Brand Commitments

- **Name:** OmniProg-rs (project) / OmniProg; CLI binary `omniprog`, workbench binary `omniprog-workbench`. The window title stays a generic programmer title ("OmniProg-rs · 通用编程器") and does not name a specific programmer model.
- **License & no firmware:** project code remains GPL-3.0-or-later; XTW-5 firmware and proprietary vendor material are never packaged or distributed.
- **Language:** Chinese is the default UI language; Chinese/English switching happens live at runtime without restart.
- **Distribution:** portable unsigned builds; no installer or code-signing claims.

## Evidence on Hand

- `docs/app-screenshot.png` — screenshot of the current Linux/Qt 6 Winio workbench. The Windows WinUI 3/reactor app and packaging remain on `main`.
- `data/IMSProg.Dat` (836 upstream records), `data/chips_imported.tsv` (4,153 public overlay records), `data/chip_corrections.tsv`, `tools/chip_db_sources.json`.
- `README.md`, `README.zh-CN.md`, `docs/architecture.md`, `CHANGELOG.md`, `NOTICE.md`, `THIRD_PARTY_NOTICES.md`, `licenses/`.
- `packaging/linux/udev/` — desktop ACL and headless group rules for XTW-5 and CH341A.
- Absent: no testimonials, customer logos, press coverage, published benchmarks, pricing or performance graphs exist. Do not fabricate them; the speed claim is user-reported context, not a measured artifact in the repository.

## Product Principles

1. **Speed first.** Performance is why the project exists: minimize latency and friction across connect, detect, read, edit, write and verify, and prefer direct fast paths over ceremonial steps.
2. **Simple and straightforward.** Repair techs and hobbyists should reach their result with minimal ceremony; do not over-safe-guard or pile on defensive confirmations for routine work.
3. **One engine, two release lines.** Windows ships the WinUI 3/reactor app from `main`; Linux and macOS ship the Winio Qt/AppKit workbench from this branch. Both share the synced core, transport layer, CLI and database, and the design language is kept aligned across the two front ends.
4. **Native and honest.** Stay native on every OS, never silently fall back from real hardware to the simulator, keep provenance on every database record, and distribute no firmware or proprietary vendor material.
5. **Built for the bench.** Center the detect → read → edit/compare → write → verify loop, with Chinese default and immediate English switching.

## Accessibility & Inclusion

- **Keyboard-first:** core flows (connect, detect, read, HEX edit, write, verify) must be fully operable from the keyboard.
- **Readable contrast:** text and controls must stay legible in the dark workbench palette.
- **Language:** Chinese and English UI with live switching.
- No formal standard (e.g. WCAG level) is required.
