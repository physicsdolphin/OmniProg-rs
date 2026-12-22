# Changelog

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
- Added English and Chinese READMEs and a concise public architecture overview.

Known limitations:

- The application UI is Chinese-only.
- Builds are unsigned and there is no installer yet.
- Real-hardware validation is still incomplete for some transports, security
  register operations and SPI NAND paths.
- XTW-5 firmware is not distributed; some extended features require compatible
  device firmware.
