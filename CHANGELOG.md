# Changelog

## [Unreleased]

- Added an original application logo (SVG source, multi-size ICO and title-bar
  image), embedded Windows icon/version resources in `omniprog-app.exe`, and
  set the runtime window/taskbar icon.
- Fixed XTW-5 `0x31` no-chip responses being reported as protocol errors; a
  generic ACK now clears cached channel detection state and reports that no SPI
  chip was detected.
- Removed the extra gap between the custom title bar and the top command bar.

## [0.1.0] - Unreleased

First public release under the OmniProg-rs name.

- Renamed the workspace crates, binaries, CLI command and application title from
  IMSProg-rs to OmniProg-rs; the window title no longer names a specific
  programmer model.
- Replaced the private chip overlay with a generated public overlay of 4,148
  records (2,438 SPI NOR) from GPL-compatible open-source chip tables (minipro
  `devices.h` and GitLab `infoic.xml`, flashrom, SNANDer and U-Boot), with
  per-record provenance.
- Added third-party notices, license texts, dependency license checks and
  release packaging checks that exclude firmware and local-only material.
- Added Windows CI for formatting, clippy, tests, database validation, license
  checks and release packaging.
- Added a separate skip-blank (跳空, `--skip-blank`) write option for SPI NOR:
  all-`0xFF` pages judged from the write buffer are skipped and remaining pages
  are programmed directly without erase or read-modify-write. When combined
  with differential write, skip-blank runs directly without an automatic blank
  check and emits a log reminder so the user can confirm blankness separately.
- Added live Chinese/English UI switching from the title bar, covering static
  labels, dialogs, tooltips, logs, results and error text, with compact English
  top-bar controls that fit the minimum window width. Existing logs and results
  update immediately when the language changes.
- Added English and Chinese READMEs and a concise public architecture overview.

Known limitations:

- Builds are unsigned and there is no installer yet.
- Real-hardware validation is still incomplete for some transports, security
  register operations and SPI NAND paths.
- XTW-5 firmware is not distributed; some extended features require compatible
  device firmware.
