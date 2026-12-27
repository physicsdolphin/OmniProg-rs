# Changelog

## [Unreleased]

- Added CH347 Read Boost and Write Boost controls mirroring XTW-5: the selectable CH347 base clock is capped at 30 MHz (7 steps down to 468.75 kHz), Read Boost doubles data-read transactions to the next faster step with the same 30 MHz + Read Boost (60 MHz) risk warning dialog, and Write Boost doubles the host-managed SPI clock for SPI NOR program/erase phases only while reads and verification stay at the base speed. SPI training for CH347 now covers base candidates up to 30 MHz and optionally probes the 30 MHz + Read Boost (60 MHz) stage after 30 MHz passes by comparing a boosted 1 MiB readback against a 30 MHz baseline snapshot; CLI adds `--read-boost` and `--write-boost`. Read Boost keeps status/ID/SFDP reads at the base clock.
- Fixed CH347 SPI transfers by switching the backend from SPI mode 3 to mode 0. On CH347T hardware, mode 3 corrupted write commands ending in a set LSB, which caused page programming failures, bogus status polls during erase, and blank checks that still read `0x00`; mode 0 was hardware-validated for read, page program, 4 KiB/64 KiB erase and blank check on a W25Q256FV.
- Added explicit target SPI mode selection (Mode 0–3 / CPOL/CPHA) for CH347 in the GUI (`SPI模式` dropdown with hover help explaining CPOL/CPHA) and CLI (`--spi-mode`); Mode 0 remains the default, the selected mode is stored per programmer tab, and choosing Mode 3 raises a confirmation warning dialog about the known CH347T write corruption risk.
- Fixed operation log/detail auto-follow when an error InfoBar appears: keyed root layout rows keep the log `ScrollView` instance alive, and pending follow state survives layout/content updates so failed operations keep the newest entries visible at the bottom instead of jumping back to the top.
- Added right-click `跳空擦除` (Skip Blank Erase) on the Erase button: the operation reads the affected SPI NOR erase units first and erases only units containing non-`0xFF` target data, skipping already-blank units; partial ranges still restore bytes outside the target via RMW, and the CLI erase command accepts `--skip-blank`. Transport fallbacks (for example whole-chip-only programmers) report when per-unit erase is unavailable.
- Improved CH347 write throughput by routing short SPI transactions through the CH347 `0xC2` full-duplex command with auto-releasing chip select and adding a 350 µs initial status-poll delay. On CH347T + W25Q256FV a 64 KiB full write with post-verify completes in about 280 ms (~230 KiB/s) and a 64 KiB block erase in about 220 ms, versus ~140 KiB/s before. The remaining gap to XTW-5 (~520 KiB/s) is structural: each 256-byte CH347 page still needs separate CS-framed WREN, Page Program and status-poll transactions through the WCH USB driver, whereas XTW-5 runs the page loop inside its MCU. CH347T 60 MHz reads showed sparse 0→1 sampling errors; Mode 3 or Fast Read did not fix them, while 30 MHz reads were clean, which led to the 30 MHz selectable cap and explicit Read/Write Boost toggles.
- Made host-side SPI auto-training robust against sparse high-speed read errors: it probes the start of all eight equal chip partitions for non-FF reference blocks, expands contiguous blocks after rich references, falls back to the first-1 MiB sequential scan, uses the whole chip repeatedly as the reference for chips smaller than 4 KiB, tests candidate rates fastest-first and stops at the first passing rate, and requires at least five matching reads plus a sustained 200 ms probe. On CH347T hardware the new check rejects 60 MHz at the first mismatching reference block and selects 30 MHz.
- Fixed the segmented differential write report so a failed later cluster clears the earlier `verified` flag; the app now reports the actual write failure instead of the misleading “写入后校验失败: 写入操作未完成，分段校验未覆盖全部写入范围”.
- Fixed status-bar read/write rate calculation for phases that emit only one final progress event, such as CH347's 64 KiB differential-RMW baseline and verify reads: the read rate now reflects the actual read duration instead of staying blank/stale, and consecutive same-phase segments/clusters reset their timing so rates are not averaged or misreported.
- CI and release workflows now run lint, test, x64/arm64 release builds and
  per-architecture packaging as parallel jobs.
- Windows portable ZIPs now include the CLI executable (`omniprog.exe`) beside
  `omniprog-app.exe`; separate `windows-*-cli.zip` archives are no longer
  published, and `SHA256SUMS.txt` covers the portable ZIPs.

## [0.2.0] - 2026-12-27

- Added native Windows ARM64 (`aarch64-pc-windows-msvc`) portable and CLI
  release archives alongside Windows x64. The ARM64 portable package includes
  the matching self-contained Windows App Runtime and WebView2 files; USB
  programmer support depends on ARM64-compatible device drivers.
- Bottom status bar now groups fixed two-row metrics (`已用时间`/`预计时间` in
  `MM:SS`, read/write rates, green activity dots, large status word), labeled
  `总进度：`/`分进度：` bars aligned to both rows (overall green, local blue),
  bold 13-DIP metric text, a red Cancel button, and a yellow Pause button that
  turns green `继续` only after the worker reaches a safe checkpoint. Pausing
  waits for the in-flight host command to finish and report progress; if no
  checkpoint acknowledges within 10 seconds the request is aborted, reported as
  failed, and the operation continues automatically.
- Added right-click advanced Open/Save actions: Open at Offset places a
  BIN/HEX/EEP/S-Record file at a chosen write-buffer offset with overwrite or
  insert (length-change/truncation warning) and jumps the HEX view there; Save
  at Offset Range selects read/write buffer, offset+length or start/end, and
  either saves only the range or the full buffer length with other bytes
  filled with `0xFF`. Offset/range inputs accept `KiB`/`MiB`/`GiB` suffixes.
  The small bottom progress bar now reports local RMW segment/phase progress
  instead of mirroring the whole-chip offset bar; the whole-chip bar is also
  mirrored to the Windows taskbar progress button, and background write
  completions flash the taskbar task and send a best-effort notification with
  chip, size, image name, CRC32, verification status and elapsed time
  (foreground completions skip notifications).
- Compacted the top-bar interface selector: shorter labels (`CH341A WinUSB`,
  `CH341A libusb`, `CH341A WCH`, `XTW-5 WinUSB`, `XTW100 libusb`,
  `CH347 WCH`, `XTW-3 U盘` / `XTW-3 USB`, `Minpro-I libusb`, `EZP2025 HID`)
  and Segoe UI glyph-metric width sizing remove excess horizontal space from
  both the dropdown button and its menu.
- Generalized multi-programmer auto-probe/tab assignment: every candidate now
  carries its own backend, resolved board profile and stable `DeviceEntry.id`.
  EZP2025 HID, CH347/WCH and XTW-3 devices open directly by their interface
  path/drive id so two identical programmers can stay open in separate tabs
  regardless of enumeration order; other backends resolve the id on a fresh
  enumeration. Compatible active profiles (including 1.8 V adapter selections)
  are preserved per backend, EZP2025 speed is synchronized before auto-connect,
  and each tab records its connected device id so unplugging one of two
  identical devices only clears the affected tab.
- Extended host-side SPI speed auto-training to EZP2025. The EZP2025 speed
  selector now starts with `Auto train` and the parameter band adds a green
  `自动训练`/`Train` button. Training uses the slowest vendor index (95 kHz) as
  the baseline, climbs the vendor speed indices toward 12 MHz requiring five
  exact 4 KiB reads at each step, stops at the first failing rate, and restores
  the previous index on error. CLI `spi-train` prints the selected EZP2025
  speed label/index; the core training helper is shared with XTW-5/XTW100/CH347
  and supports generic programmer speed indices.
- Added EZP2025 support as a driverless HID backend (VID `C251` / PID `1C01`,
  strings `YaoJie-USBProg` / `WinUSBCom`, bound to the in-box `HidUsb`
  driver). The 64-byte HID feature-report protocol implements configure
  (`0x09`), JEDEC ID read (`0x01`), read/write setup (`0x07`), erase/status
  (`0x02`/`0x0C`), chip-family probe (`0x0B`) and session end (`0x0A`), with
  data transferred through feature reports 2–7 (64/128/256/512/264/528-byte
  chunks). Chip type, subtype, page size, timing, total size and JEDEC ID are
  derived from OmniProg's own chip metadata for SPI NOR, 24xx I2C EEPROM, 93xx
  Microwire, and 25xx/95xx SPI EEPROM; no vendor database or firmware is
  bundled. SPI flash whole-chip erase uses argument `0x8000`; partial SPI
  erase performs a read/erase/restore cycle because the firmware has no sector
  erase. The app adds an `EZP2025 (HID)` interface entry with 3.3 V and 1.8 V
  adapter board profiles (the 1.8 V profile triggers the existing physical
  adapter warning dialog), includes EZP2025 in startup auto-probe and HID
  hotplug notifications, and the CLI accepts `--driver ezp2025`. Device
  enumeration, connection/info, no-chip detection and the HID data-report
  path were exercised on hardware with an empty socket; chip read/write/erase/
  verify validation with an inserted chip is still pending.
- Aligned EZP2025 host functionality with the vendor app: the parameter band
  now provides the vendor eight-step speed selector (`12MHz`..`95KHz`), raw
  chip-ID read (`0x01`), and an Extend dialog for raw fuse/lock read/write
  (`0x03`/`0x04`/`0x06`, max 43 bytes), 32-bit little-endian serial-number
  patching with auto increment/decrement, and load-file-at-address. File
  loading now supports `.cap` (2048-byte header skip), `.eep` (first-byte
  Intel HEX / S-Record sniffing), `.srec/.s19/.s28/.s37/.mot`, and binary
  files, and the fill dialog supports byte, little-endian 16-bit word and
  random non-0xFF patterns. The auto sequence adds Serial and Fuse/Lock steps,
  and the EZP2025 band adds vendor-style batch burn-on-insert mode: a timer
  polls chip presence, runs the auto sequence with the currently selected chip
  once per insertion, and waits for removal before re-arming. CLI
  adds `--ezp-speed`, `read-id`, `write --serial-number/--serial-offset`, and
  `fuse read/write/lock-read/lock-write`.
- Added Minpro-I (Yaojie CH552G, libusb-win32) support as a separate backend.
  Minpro-I shares XTW100's `1FC8:300B` VID/PID, USB strings and libusb-win32
  driver, so the previous VID/PID-only match misidentified it as XTW100 and
  failed with `-22` when sending commands to the nonexistent XTW100 endpoint.
  The host now classifies `1FC8:300B` devices from libusb-win32's cached
  configuration descriptor (XTW100 `04/05/85`; Minpro-I `02/01/82` for the
  `WinUSBComm` variant with big-endian command fields, or `01/02/81` for the
  `WinUSB1` variant with little-endian fields), filters each backend
  accordingly, and implements the 64-byte Minpro-I host protocol:
  configure/detect/status/set-address/END, erase with a 16-bit argument at
  offset 26, page-chunk read/write, I2C write settle, SPI erase polling, the
  `EN25LF40` special byte at offset 28, raw SPI `00/0B` (`B7h` 4-byte address
  mode before read/write/verify/blank-check for chips >16 MiB), and hardware
  info `00/0C` (hardware/firmware/serial appended to connection details).
  Detection also probes the legacy SPI subtype; partial 24-series erase writes
  `0xFF` with page-boundary RMW. The vendor's GD32-only `00/0D` DFU upgrade
  path is intentionally not exposed. The app adds a `Minpro-I (libusb-win32)`
  interface entry without the XTW100/XTW-5 parameter band, includes Minpro-I
  in startup auto-probe and hotplug handling, and the CLI accepts
  `--driver minproi` plus an `info` command. Detected/read/write command
  sequences and the >16 MiB `B7h` path were exercised on hardware with an
  empty socket (the attached firmware returned empty `00/0C` fields); chip
  read/write/erase verification with an inserted chip is still pending.
- Added an original application logo (SVG source, multi-size ICO and title-bar
  image), embedded Windows icon/version resources in `omniprog-app.exe`, and
  set the runtime window/taskbar icon.
- Fixed XTW-5 `0x31` no-chip responses being reported as protocol errors; a
  generic ACK now clears cached channel detection state and reports that no SPI
  chip was detected.
- Added XTW-5 command wrappers for `0x11` hardware-version details and `0x38`
  per-channel chip-presence detection (SPI NOR, I2C, 25xx/95xx EEPROM chip
  types; generic ACK is treated as unknown presence). The app adds an XTW-5
  `检测通道` button and the CLI `sockets` command now also works with XTW-5;
  dangerous MCU-internal-flash `0xF4` and unverified commands remain unwired.
- Removed the extra gap between the custom title bar and the top command bar.
- Added XTW100 / XTW100PRO support: a libusb-win32 (`libusb0.dll`, shared dynamic
  binding also used by the CH341A libusb backend) transport that speaks the
  vendor firmware's own 64-byte command set (configure, set address, detect,
  status, erase, END), with eight SPI clock steps from 36 MHz down to
  281.25 kHz, page-aligned SPI NOR / 24-series I2C read and write, whole-chip
  SPI erase and per-range I2C erase. Opening follows the vendor host's plain
  `usb_open` + `usb_claim_interface(0)` sequence (no extra reconfiguration,
  clear-halt or END probe at open) and only drains stale IN packets. The app
  adds an `XTW100 (libusb-win32)`
  interface entry with its own `XTW100 参数` speed band (no boost, VCC or
  channel controls; includes the host-side SPI Auto train entry and eight
  native clock steps), includes XTW100 in startup auto-probe, handles its USB
  hotplug notifications and never offers firmware update for it. The CLI
  accepts `--driver xtw100` and the 36 MHz speed step.
- Added host-side SPI speed auto-training for XTW100 and CH347, with the same
  host fallback already used by stock XTW-5 firmware (only XTW-5's optional
  36 MHz read-boost stage needs compatible modified firmware). All three
  transports now expose `Auto train` as the first rate-selector entry and a
  green `自动训练` button; CLI `spi-train` works with XTW-5, XTW100 and CH347.
  Training locates a 4 KiB non-FF reference segment at a safe baseline
  (1.125 MHz for XTW-5/XTW100, 1.875 MHz for CH347), verifies five exact reads
  at each ascending native clock step, stops at the first failing rate and
  restores the previous speed on failure.
- Fixed XTW100 hotplug/replug failures where the device enumerated OK but
  opening failed during the extra endpoint probe (`clear_halt` Win32 error 31
  followed by an END timeout): XTW100 now matches the vendor host's plain
  `usb_open` + `usb_claim_interface(0)` flow with no `SET_CONFIGURATION`,
  clear-halt, or END probe at open, only draining stale IN packets with a
  short timeout. Also fixed libusb0 error text mojibake by decoding the ANSI
  (system code page) message from `usb_strerror()` instead of treating it as
  UTF-8.
- Added CH347T / CH347F support: direct transport over the WCH `CH341WDM`
  (`CH341W64.SYS`) driver interface used by the 64-bit CH347 DLL (no vendor DLL
  dependency), implementing SPI block read/write with chip-select control,
  I2C streams with ACK checking, and eight SPI clock steps from 60 MHz down to
  468.75 kHz. The app adds a `CH347 (WCH 驱动)` interface entry with a compact
  `CH347 参数` speed band, includes CH347 in startup auto-probe and USB hotplug
  notifications, and exposes 3.3 V and external 1.8 V adapter board profiles.
  The CLI accepts `--driver ch347` and the CH347 clock steps. The CH341A WCH
  backend now excludes CH347 interfaces when enumerating CH341A devices.
- Added XTW-3 support: a transport for the CH32V USB mass-storage mailbox device
  (VID `1A86` / PID `5722`, 18,944-byte removable volume labelled `YGSDTR`)
  implementing the framed CRC-16 mailbox protocol with sector-aligned
  `Write.Temp` / `Read.Temp` I/O. Supports firmware-side chip detection, block
  read, page-aligned SPI NOR / 24-series I2C write and erase, busy-sentinel
  polling and progress tokens. The app adds an `XTW-3 (U盘模式)` interface
  entry with USB hotplug notifications and includes it in startup multi-device
  auto-probe; the CLI accepts `--driver xtw3`. Connection/info/read/no-chip
  paths were hardware-validated; write/erase/I2C paths await chip testing.
  Firmware-update commands (`0xF0`–`0xF3`) are encapsulated in a dedicated
  `firmware_update` module and are never used by normal programmer operations.
  The toolbar's `固件更新` button is enabled for XTW-3 and mirrors the XTW-5
  flow: both XTW-5 and XTW-3 accept only `.iap` packages. The vendor container
  layout (header signature, directory entries, `iap.bin` bounds) is validated
  and the padded `iap.bin` payload extracted before any device I/O, rejecting
  malformed files while accepting valid custom `.iap` packages. Only confirming
  the dialog enters BOOT mode (`0xF0`) and flashes the image (`0xF1` chunks,
  `0xF3` MD5 verification, `0xF2` reboot) before reconnecting; cancelling sends
  nothing. This update path is implemented from static protocol analysis and
  has not been hardware-tested, and no XTW-3 firmware is bundled.
- Extended XTW-3 support from an audit of the vendor host: socket modes
  (Normal CH1, Dual CH1&CH2), command `0x38` per-channel chip presence
  checks, hardware/firmware/serial connection details from command `0x11`, and
  93xx Microwire mapped to vendor chip type 5. The app adds an XTW-3 parameter
  band with a socket-mode selector and channel-check button; the CLI adds
  `--xtw3-mode` and the `sockets` command. Offline-project/onboard-storage
  protocol helpers were added: command `0x44` configuration upload (up to 512
  bytes) and channel-1/chip-type-1 `0x34`/`0x35` read/write/verify, exposed as
  CLI `xtw3-onboard-read`, `xtw3-onboard-write`, `xtw3-onboard-verify` and
  `xtw3-config-upload` (onboard read was hardware-validated read-only). The
  XTW-3 host has no SPI clock-switch command; its firmware runs at fixed
  timing. Vendor chip types 3/4/6 and SWD ARM are now also mapped and
  supported: 25xx SPI EEPROM (type 3), AT45 DataFlash (type 4), 95xx SPI
  EEPROM (type 6) and SWD ARM (type 7), with the vendor `0x32` hardware erase
  sequence for types 1/4/7 and the `0x35` all-`0xFF` stream erase for types
  2/3/5/6; partial erase preserves bytes outside the selected range. New
  `SpiEeprom25`, `SpiEeprom95`, `DataFlash45` and `SwdArm` geometries are
  parsed from the bundled IMSProg database, the public overlay and the
  generator, and are selectable in the app type filter and CLI chip searches.
  Offline-project manager UI, OTP/serial number fields, mass-production looping
  and file merge/find tools remain unimplemented.
- Added four numbered programmer tabs (`1`–`4`) in a fixed-width area at the
  left of the top-bar connection band. Each tab keeps an independent live
  worker session plus its own interface/profile/device selection, XTW-5/XTW-3
  parameters, selected chip, read/write buffers, range, HEX/security view,
  verify/differential/skip-blank options, auto-sequence settings, output and
  logs; switching tabs swaps the saved UI snapshot and releases stale inactive
  session handles on USB removal. The selected tab is green with a bold white
  digit, other tabs holding a live real programmer are light blue with dark
  text, and empty slots stay hollow with grey digits.
- Auto-probe now scans all programmer interfaces first, logs every discovered
  device (so multiple attached programmers such as CH347 and XTW-3 are all
  reported), and assigns openable devices sequentially to tabs 1–4 in order
  (for example tab 1 CH347, tab 2 XTW-3). A single device connects to the
  current tab; failed opens are logged and skipped; Mock is used only when no
  physical device can be opened. Each assigned connection still runs the
  normal post-connect chip detection. Multi-device auto-probe finishes back on
  tab 1 (so tab 2 stays visible in the occupied light-blue state), and the
  completion log lists each assignment explicitly (`标签页 1: CH347 ...`,
  `标签页 2: XTW-3 ...`).
- The app now runs one automatic multi-device probe after startup instead of
  waiting disconnected; the startup tab strip defaults to tab 1 selected.
- Selecting a 1.8 V chip via chip detection or active search now auto-selects
  the matching 1.8 V adapter profile on CH341A (WinUSB/libusb/WCH) and CH347
  and opens the same physical-adapter warning dialog; confirming applies the
  profile while canceling leaves the previous board selection unchanged.
- Selecting the CH347 1.8 V adapter profile now shows the same physical
  adapter warning as the CH341A 1.8 V profile: CH347 is a USB-to-SPI/I2C bridge
  without software-controlled target VCC, so 1.8 V needs the external
  LDO/level-shifter adapter. The generated warning schematic was updated so
  the middle adapter card depicts a TO-220 style three-pin linear LDO
  (`IN`/`GND`/`OUT`).
- Keep the read/write buffers across unplug/replug, reconnect, auto-probe and
  programmer/backend changes. Selecting a chip with the same capacity preserves
  both buffers, a larger chip keeps the existing prefix and pads the new tail
  with `0xFF`, and a smaller chip with recorded data prompts the user to keep
  the leading part or clear both buffers (pristine buffers reset silently).
- Fixed chip-search keyboard flow: changing the query clears any stale
  highlight, and Enter now always enters candidate-list navigation (focusing
  the highlighted/first row) before a second Enter selects. Candidate rows fill
  the popup without gaps or a horizontal scrollbar, and the sidebar type and
  query controls match the chip-name dropdown's compact height.
- Added datasheet-verified chip database corrections: EPCS128/EPCQ128/EPCQ128A
  are 16 MiB (128 Mbit), plus EN25D16 and F25L004A aliases.
- Chip candidate labels now show only core model codes: merged same-ID aliases
  no longer prepend manufacturer spellings, and full flashrom vendor strings
  (`Boya/BoHong Microelectronics`, `XTX Technology Limited`,
  `Zbit Semiconductor, Inc.`, `Zetta Device`) are normalized to short names.
- Chip search now returns all matches by default (the 150-item cap is removed);
  the candidate popup renders a 32-row window with spacer panels so thousands
  of matches do not create thousands of WinUI controls, and the closed label
  reads `选择芯片（共 N）`.
- Top-bar dropdown buttons now stretch their content so the down-chevron sits
  at the right edge like the sidebar chip selectors.
- The board-profile selector is hidden for transports without selectable
  wiring profiles (Mock, XTW-5, XTW100, XTW-3); CH341A/CH347 keep their
  hardware voltage declarations. CH341A/CH347 board profiles only describe
  physical wiring and never switch VCC in software; only XTW-5 has the real
  firmware VCC override.
- Selecting the CH341A 1.8 V adapter profile now opens a confirmation warning
  showing the NeoProgrammer reference adapter photo together with an original
  clean-room wiring illustration (CH341A 3.3 V → LDO adapter → 1.8 V chip),
  explaining that a physical 3.3 V-to-1.8 V LDO adapter is required and
  instructing users who have not installed it (or do not recognize it) to
  choose 取消; confirming applies the profile and canceling leaves the previous
  selection unchanged.
- The chip candidate popup now shrinks horizontally to the longest row in the
  current candidate list (capped at 452 DIP), and compact menu flyout rows
  (`全部类型`, top-bar dropdowns) use the same compact density as candidate rows.
- XTW100 stability: matched the reference host's 100 ms settle after 24-series
  writes and accumulate short USB reads/writes instead of failing them.
- XTW-5 low-speed steps (562.5/281.25 kHz) are offered only when the connected
  firmware accepts speed codes 6/7 (`.8L` builds); stock firmware is rejected
  with a clear message and CLI hint.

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
