// SPDX-License-Identifier: GPL-3.0-or-later
use crate::control::{CancelToken, Progress};
use crate::error::{Error, Result};
use crate::model::{ChipFamily, ChipSpec, Voltage};
use crate::range::ByteRange;
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Transaction-level programmer interface.
///
/// Protocols never toggle chip-select themselves: one `spi_transfer` call is
/// exactly one CS-framed SPI transaction. This is what allows transports such
/// as CH341A to coalesce command, address and data into one USB stream instead
/// of issuing several round trips per command.
pub trait Programmer {
    fn info(&self) -> &ProgrammerInfo;

    fn spi_transfer(&mut self, _write: &[u8], _read_len: usize) -> Result<Vec<u8>> {
        Err(Error::Unsupported(format!(
            "{} does not support SPI",
            self.info().name
        )))
    }

    fn i2c_write(&mut self, _addr7: u8, _data: &[u8]) -> Result<()> {
        Err(Error::Unsupported(format!(
            "{} does not support I2C",
            self.info().name
        )))
    }

    fn i2c_read(&mut self, _addr7: u8, _buf: &mut [u8]) -> Result<()> {
        Err(Error::Unsupported(format!(
            "{} does not support I2C",
            self.info().name
        )))
    }

    /// Combined write + repeated-start read, used for EEPROM random reads.
    fn i2c_write_read(&mut self, _addr7: u8, _write: &[u8], _read: &mut [u8]) -> Result<()> {
        Err(Error::Unsupported(format!(
            "{} does not support I2C",
            self.info().name
        )))
    }

    /// Address-only probe: returns true when the device ACKs its address.
    fn i2c_probe(&mut self, _addr7: u8) -> Result<bool> {
        Err(Error::Unsupported(format!(
            "{} does not support I2C",
            self.info().name
        )))
    }

    fn microwire_transfer(&mut self, _request: &MicrowireRequest) -> Result<Vec<u16>> {
        Err(Error::Unsupported(format!(
            "{} does not support Microwire",
            self.info().name
        )))
    }

    fn microwire_ready(&mut self) -> Result<bool> {
        Err(Error::Unsupported(format!(
            "{} does not support Microwire",
            self.info().name
        )))
    }

    /// True when the programmer exposes selectable target SPI clock speeds.
    fn supports_spi_speed(&self) -> bool {
        false
    }

    /// Clock steps offered by [`Programmer::set_spi_speed`], in the order the
    /// UI lists them. XTW-5 steps down from 18 MHz; XTW100 from 36 MHz.
    fn spi_speed_steps(&self) -> &'static [SpiSpeed] {
        &SpiSpeed::ALL
    }

    /// Change the programmer's target SPI clock. This is independent of raw
    /// SPI transaction support and is used by high-level programmers such as
    /// the XTW-5, which persist the clock setting on the device.
    fn set_spi_speed(&mut self, _speed: SpiSpeed) -> Result<()> {
        Err(Error::Unsupported(format!(
            "{} does not support SPI speed control",
            self.info().name
        )))
    }

    /// True when the programmer exposes selectable target SPI modes
    /// (CPOL/CPHA, Mode 0 through Mode 3). Currently CH347 supports runtime
    /// mode changes; fixed-protocol backends leave this false.
    fn supports_spi_mode(&self) -> bool {
        false
    }

    /// Currently selected target SPI mode, when the programmer exposes it.
    fn spi_mode(&self) -> Option<SpiMode> {
        None
    }

    /// Change the programmer's target SPI mode. Programmers without runtime
    /// mode control return `Unsupported`.
    fn set_spi_mode(&mut self, _mode: SpiMode) -> Result<()> {
        Err(Error::Unsupported(format!(
            "{} does not support SPI mode selection",
            self.info().name
        )))
    }

    /// True when the programmer exposes a vendor-defined programming-speed
    /// index selector (EZP2025: eight steps from 12 MHz down to 95 kHz sent
    /// in the chip configuration command rather than as a target SPI clock).
    fn supports_speed_index(&self) -> bool {
        false
    }

    /// Display labels for [`Programmer::set_speed_index`], in index order.
    fn speed_index_labels(&self) -> &'static [&'static str] {
        &[]
    }

    /// Currently selected vendor programming-speed index.
    fn speed_index(&self) -> u8 {
        0
    }

    /// Select one of [`Programmer::speed_index_labels`].
    fn set_speed_index(&mut self, _index: u8) -> Result<()> {
        Err(Error::Unsupported(format!(
            "{} does not support programming speed selection",
            self.info().name
        )))
    }

    /// True when the programmer exposes explicit target SPI channel selection
    /// (XTW-5 dual SPI1/SPI2 channels).
    fn supports_spi_channel_selection(&self) -> bool {
        false
    }

    /// Current target SPI channel selection state, if channel control exists.
    fn spi_channel_state(&self) -> Option<SpiChannelState> {
        None
    }

    /// Change the target SPI channel selection. `Auto` follows the channel
    /// presence flags reported by the device; `Fixed(n)` forces channel `n`.
    fn set_spi_channel(&mut self, _setting: SpiChannelSetting) -> Result<()> {
        Err(Error::Unsupported(format!(
            "{} does not support SPI channel selection",
            self.info().name
        )))
    }

    /// Explicitly query per-channel chip presence (XTW-5 command `0x38`).
    ///
    /// Returns the refreshed channel state when the device answered with
    /// concrete presence flags, or `None` when it only returned a generic ACK
    /// (no chip / channels disagree / unsupported firmware).
    fn refresh_spi_channel_presence(
        &mut self,
        _chip: Option<&ChipSpec>,
    ) -> Result<Option<SpiChannelState>> {
        Err(Error::Unsupported(format!(
            "{} does not support SPI channel presence query",
            self.info().name
        )))
    }

    /// True when the programmer exposes replaceable socket modes (XTW-3
    /// normal / dual-socket modes).
    fn supports_socket_mode(&self) -> bool {
        false
    }

    /// Current socket mode and last known per-socket presence, if supported.
    fn socket_state(&self) -> Option<SocketState> {
        None
    }

    /// Select the programmer's socket/operation mode.
    fn set_socket_mode(&mut self, _mode: SocketMode) -> Result<()> {
        Err(Error::Unsupported(format!(
            "{} does not support socket mode selection",
            self.info().name
        )))
    }

    /// Query per-socket chip presence for the optional selected chip (XTW-3
    /// command 0x38). Updates and returns the cached socket state.
    fn refresh_socket_status(&mut self, _chip: Option<&ChipSpec>) -> Result<SocketState> {
        Err(Error::Unsupported(format!(
            "{} does not support socket status query",
            self.info().name
        )))
    }

    /// True when the programmer supports doubling the target write-data SPI
    /// clock relative to the selected SPI speed.
    fn supports_write_boost(&self) -> bool {
        false
    }

    /// Enable or disable the write-data SPI clock boost. Programmers that do
    /// not support it return `Unsupported`.
    fn set_write_boost(&mut self, _enabled: bool) -> Result<()> {
        Err(Error::Unsupported(format!(
            "{} does not support write speed boost",
            self.info().name
        )))
    }

    /// Notify a host-clocked programmer that a SPI NOR program/erase phase is
    /// starting or ending. Firmware-internal boost implementations ignore
    /// this; host-driven transports such as CH347 switch their SPI clock for
    /// the whole phase so reads and verification stay at the base speed.
    fn set_write_phase(&mut self, _active: bool) -> Result<()> {
        Ok(())
    }

    /// True when the programmer supports doubling the target read-data SPI
    /// clock relative to the selected SPI speed.
    fn supports_read_boost(&self) -> bool {
        false
    }

    /// Enable or disable the read-data SPI clock boost. Programmers that do
    /// not support it return `Unsupported`.
    fn set_read_boost(&mut self, _enabled: bool) -> Result<()> {
        Err(Error::Unsupported(format!(
            "{} does not support read speed boost",
            self.info().name
        )))
    }

    /// True when the programmer is a high-level memory device that executes
    /// read/write/erase/detect itself instead of exposing raw bus transfers.
    fn supports_memory_ops(&self) -> bool {
        false
    }

    /// True when `erase_memory` can erase a sub-range at hardware erase-unit
    /// granularity (for example XTW-5 sector erase). Core then performs the
    /// preserve-outside read/erase/restore pass itself. Transports that only
    /// expose whole-chip erase implement partial erase internally (typically
    /// by writing 0xFF with page RMW or whole-chip read/erase/restore) and
    /// leave this false.
    fn supports_partial_erase(&self, _chip: &ChipSpec) -> bool {
        false
    }

    /// True when the programmer exposes raw SPI transfers large enough for
    /// SPI NAND page reads/programs (page + spare), not just small SPI
    /// transactions. XTW-5 provides this from `.8N` firmware (command 0x41 +
    /// 0x42 large frame preparation).
    fn supports_raw_spi_nand(&self) -> bool {
        false
    }

    /// True when the programmer/firmware can read the chip internally and
    /// return only a CRC-32 result instead of streaming readback data.
    fn supports_fast_verify(&self) -> bool {
        false
    }

    /// Whether fast verify is available for this specific chip.
    fn supports_fast_verify_chip(&self, _chip: &ChipSpec) -> bool {
        self.supports_fast_verify()
    }

    /// Compute CRC-32/ISO-HDLC over a range using the programmer's internal
    /// read engine. Returns the same finalized CRC as `crc32::crc32`.
    fn verify_memory_crc32(
        &mut self,
        _chip: &ChipSpec,
        _range: ByteRange,
        _cancel: &CancelToken,
        _progress: &mut dyn FnMut(Progress),
    ) -> Result<u32> {
        Err(self.unsupported_memory("fast verify"))
    }

    /// True when the programmer/firmware can check a range for all-0xFF
    /// internally and report the first non-blank byte address.
    fn supports_fast_blank_check(&self) -> bool {
        false
    }

    /// Whether firmware blank check is available for this specific chip.
    fn supports_fast_blank_check_chip(&self, _chip: &ChipSpec) -> bool {
        self.supports_fast_blank_check()
    }

    /// Check whether a range is all 0xFF using the programmer's internal
    /// read engine. Returns immediately with the first non-0xFF address when
    /// non-blank data is found; no range data is streamed back to the host.
    fn blank_check_memory(
        &mut self,
        _chip: &ChipSpec,
        _range: ByteRange,
        _cancel: &CancelToken,
        _progress: &mut dyn FnMut(Progress),
    ) -> Result<FastBlankCheckResult> {
        Err(self.unsupported_memory("fast blank check"))
    }

    /// True when the programmer/firmware can check a range for a repeated
    /// byte or 32-bit little-endian word pattern internally.
    fn supports_fast_pattern_check(&self) -> bool {
        false
    }

    /// Whether firmware pattern checking is available for this chip.
    fn supports_fast_pattern_check_chip(&self, _chip: &ChipSpec) -> bool {
        self.supports_fast_pattern_check()
    }

    /// Check whether every byte (or every little-endian 32-bit word) in the
    /// range equals `pattern`, returning the first mismatching byte address.
    fn check_memory_pattern(
        &mut self,
        _chip: &ChipSpec,
        _range: ByteRange,
        _pattern: MemoryPattern,
        _cancel: &CancelToken,
        _progress: &mut dyn FnMut(Progress),
    ) -> Result<MemoryPatternCheckResult> {
        Err(self.unsupported_memory("pattern check"))
    }

    /// True when the programmer supports a host-forced target SPI VCC
    /// override (XTW-5: overrides the `0x39` voltage_code field).
    fn supports_vcc_override(&self) -> bool {
        false
    }

    /// Set or clear a host-forced target SPI VCC override. `None` restores
    /// automatic chip-database voltage selection. When `chip` is provided a
    /// high-level programmer may apply the setting via its configure command
    /// immediately; otherwise it applies on the next configure.
    fn set_vcc_override(&mut self, _chip: Option<&ChipSpec>, _vcc: Option<SpiVcc>) -> Result<()> {
        Err(Error::Unsupported(format!(
            "{} does not support SPI VCC override",
            self.info().name
        )))
    }

    /// True when the programmer can read a target reference block while
    /// stepping through its selectable SPI clock rates to find the highest
    /// stable speed for the current wiring/adapter setup.
    fn supports_spi_training(&self) -> bool {
        false
    }

    /// Train the target SPI clock on the selected chip and leave the
    /// programmer configured at the highest stable speed. `log` receives
    /// human-readable progress lines; cancellation is checked between reads
    /// and speed changes.
    fn train_spi_speed(
        &mut self,
        _chip: &ChipSpec,
        _cancel: &CancelToken,
        _log: &mut dyn FnMut(String),
        _progress: &mut dyn FnMut(Progress),
    ) -> Result<SpiTrainingResult> {
        Err(Error::Unsupported(format!(
            "{} does not support SPI speed training",
            self.info().name
        )))
    }

    /// True when the programmer can train a vendor-defined speed-index
    /// selector (EZP2025) using the same reference-block algorithm. Index 0
    /// is the fastest rate and higher indices are slower; the training helper
    /// takes the exact baseline and candidate index list from the backend.
    fn supports_spi_speed_index_training(&self) -> bool {
        false
    }

    /// Train the selected programmer speed index on the selected chip and
    /// leave the programmer at the highest stable index.
    fn train_spi_speed_index(
        &mut self,
        _chip: &ChipSpec,
        _cancel: &CancelToken,
        _log: &mut dyn FnMut(String),
        _progress: &mut dyn FnMut(Progress),
    ) -> Result<SpeedIndexTrainingResult> {
        Err(Error::Unsupported(format!(
            "{} does not support speed-index SPI training",
            self.info().name
        )))
    }

    fn unsupported_memory(&self, op: &str) -> Error {
        Error::Unsupported(format!(
            "{} does not support high-level {op}",
            self.info().name
        ))
    }

    /// Detect a target chip with the programmer's built-in detector.
    fn detect_memory(&mut self) -> Result<MemoryDetection> {
        Err(self.unsupported_memory("chip detection"))
    }

    /// Read the target's raw identification bytes through the programmer's
    /// built-in high-level read-ID command (EZP2025 `0x01`, three bytes).
    fn read_chip_id(&mut self, _chip: &ChipSpec) -> Result<Vec<u8>> {
        Err(self.unsupported_memory("read ID"))
    }

    /// True when the programmer exposes raw fuse/lock read and write
    /// commands (EZP2025 `0x03`/`0x04`/`0x06` for chips with fuse metadata).
    fn supports_fuse_lock(&self) -> bool {
        false
    }

    /// Read `len` fuse bytes (EZP2025 command `0x03`; `len = 1` reads a lock
    /// byte too).
    fn read_fuse_bytes(&mut self, _chip: &ChipSpec, _len: u8) -> Result<Vec<u8>> {
        Err(self.unsupported_memory("fuse read"))
    }

    /// Write fuse bytes (EZP2025 command `0x04`, max 43 bytes).
    fn write_fuse_bytes(&mut self, _chip: &ChipSpec, _data: &[u8]) -> Result<()> {
        Err(self.unsupported_memory("fuse write"))
    }

    /// Write lock bytes (EZP2025 command `0x06`, max 43 bytes).
    fn write_lock_bytes(&mut self, _chip: &ChipSpec, _data: &[u8]) -> Result<()> {
        Err(self.unsupported_memory("lock write"))
    }

    /// Read a byte range through the programmer's high-level memory engine.
    fn read_memory(
        &mut self,
        _chip: &ChipSpec,
        _range: ByteRange,
        _cancel: &CancelToken,
        _progress: &mut dyn FnMut(Progress),
    ) -> Result<Vec<u8>> {
        Err(self.unsupported_memory("read"))
    }

    /// Program data through the programmer's high-level memory engine.
    fn write_memory(
        &mut self,
        _chip: &ChipSpec,
        _range: ByteRange,
        _data: &[u8],
        _cancel: &CancelToken,
        _progress: &mut dyn FnMut(Progress),
    ) -> Result<()> {
        Err(self.unsupported_memory("write"))
    }

    /// Erase a range through the programmer's high-level memory engine.
    fn erase_memory(
        &mut self,
        _chip: &ChipSpec,
        _range: ByteRange,
        _cancel: &CancelToken,
        _progress: &mut dyn FnMut(Progress),
    ) -> Result<()> {
        Err(self.unsupported_memory("erase"))
    }

    /// Monotonic time since the programmer session started.
    fn now(&mut self) -> Duration;

    fn delay(&mut self, duration: Duration);

    /// Optional delay before the first SR1 ready poll after a program/erase
    /// command. Transports whose status poll round-trip is expensive can wait
    /// for a typical page-program time first to avoid an immediately busy
    /// poll without changing other backends.
    fn status_poll_initial_delay(&self) -> Duration {
        Duration::ZERO
    }

    fn stats(&self) -> BusStats {
        BusStats::default()
    }

    fn reset_stats(&mut self) {}

    fn close(&mut self) -> Result<()> {
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProgrammerInfo {
    pub id: String,
    pub name: String,
    pub detail: String,
    pub capabilities: ProgrammerCapabilities,
}

/// Selectable target SPI clock rates exposed by programmers that support
/// runtime clock control. XTW-5 and XTW100 use the halving series from
/// 18/36 MHz down to 281.25 kHz; CH347 uses its own 60 MHz series down to
/// 468.75 kHz. The two lowest XTW-5 steps need firmware whose 0x3A handler
/// accepts codes 6 and 7 (see [`SpiSpeed::XTW5_UNIVERSAL_STEPS`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SpiSpeed {
    Mhz60,
    Mhz36,
    Mhz30,
    Mhz18,
    Mhz15,
    Mhz9,
    Mhz7_5,
    Mhz4_5,
    Mhz3_75,
    Mhz2_25,
    Mhz1_875,
    Mhz1_125,
    Khz937_5,
    Khz562_5,
    Khz468_75,
    Khz281_25,
}

/// Target SPI bus mode, defined by clock polarity (CPOL) and clock phase
/// (CPHA). Mode 0 is the common default for SPI NOR flash; some programmers
/// and targets use Mode 3 (CPOL=1, CPHA=1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SpiMode {
    Mode0,
    Mode1,
    Mode2,
    Mode3,
}

impl SpiMode {
    /// Modes in numeric order for UI selectors and CLI parsing.
    pub const ALL: [Self; 4] = [Self::Mode0, Self::Mode1, Self::Mode2, Self::Mode3];

    pub const fn number(self) -> u8 {
        match self {
            Self::Mode0 => 0,
            Self::Mode1 => 1,
            Self::Mode2 => 2,
            Self::Mode3 => 3,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Mode0 => "Mode 0",
            Self::Mode1 => "Mode 1",
            Self::Mode2 => "Mode 2",
            Self::Mode3 => "Mode 3",
        }
    }

    pub const fn selector_index(self) -> usize {
        self.number() as usize
    }

    pub const fn from_selector_index(index: usize) -> Option<Self> {
        match index {
            0 => Some(Self::Mode0),
            1 => Some(Self::Mode1),
            2 => Some(Self::Mode2),
            3 => Some(Self::Mode3),
            _ => None,
        }
    }

    /// Clock polarity: false = idle low (CPOL=0), true = idle high (CPOL=1).
    pub const fn cpol(self) -> bool {
        matches!(self, Self::Mode2 | Self::Mode3)
    }

    /// Clock phase: false = sample on first edge (CPHA=0), true = sample on
    /// second edge (CPHA=1).
    pub const fn cpha(self) -> bool {
        matches!(self, Self::Mode1 | Self::Mode3)
    }
}

impl SpiSpeed {
    /// XTW-5 steps, fastest first (command 0x3A codes 1..=7).
    pub const ALL: [Self; 7] = [
        Self::Mhz18,
        Self::Mhz9,
        Self::Mhz4_5,
        Self::Mhz2_25,
        Self::Mhz1_125,
        Self::Khz562_5,
        Self::Khz281_25,
    ];

    /// Leading entries of [`Self::ALL`] accepted by every XTW-5 firmware
    /// (0x3A codes 1..=5). Codes 6 and 7 only work on a firmware whose 0x3A
    /// handler stores them and whose SPI prescaler switch has BR=6/7 cases;
    /// stock 1.1.3 and the custom `.8B`..`.8N` builds range-check the code to
    /// 1..=5 and silently keep the previous clock, so programmers offer the
    /// two low steps through `Programmer::spi_speed_steps` only when the
    /// connected firmware is known to take them.
    pub const XTW5_UNIVERSAL_STEPS: usize = 5;

    /// XTW100 steps, fastest first: 36 MHz / 2^index for index 0..=7.
    pub const XTW100_STEPS: [Self; 8] = [
        Self::Mhz36,
        Self::Mhz18,
        Self::Mhz9,
        Self::Mhz4_5,
        Self::Mhz2_25,
        Self::Mhz1_125,
        Self::Khz562_5,
        Self::Khz281_25,
    ];

    /// Selectable CH347 SPI steps, fastest first. The UI/CLI cap is
    /// 30 MHz because 60 MHz reads are marginal on CH347T wiring; 60 MHz is
    /// reached only through the explicit read/write boost toggles.
    pub const CH347_STEPS: [Self; 7] = [
        Self::Mhz30,
        Self::Mhz15,
        Self::Mhz7_5,
        Self::Mhz3_75,
        Self::Mhz1_875,
        Self::Khz937_5,
        Self::Khz468_75,
    ];

    /// XTW-5 command 0x3A speed code. Steps outside the XTW-5 series return 0
    /// (the firmware rejects 0).
    pub const fn code(self) -> u8 {
        match self {
            Self::Mhz18 => 1,
            Self::Mhz9 => 2,
            Self::Mhz4_5 => 3,
            Self::Mhz2_25 => 4,
            Self::Mhz1_125 => 5,
            Self::Khz562_5 => 6,
            Self::Khz281_25 => 7,
            _ => 0,
        }
    }

    /// XTW100 command-packet speed index (0 = 36 MHz ... 7 = 281.25 kHz);
    /// steps outside the XTW100 series map to 0.
    pub const fn xtw100_index(self) -> u8 {
        match self {
            Self::Mhz36 => 0,
            Self::Mhz18 => 1,
            Self::Mhz9 => 2,
            Self::Mhz4_5 => 3,
            Self::Mhz2_25 => 4,
            Self::Mhz1_125 => 5,
            Self::Khz562_5 => 6,
            Self::Khz281_25 => 7,
            _ => 0,
        }
    }

    /// CH347 SPI clock index (0 = 60 MHz ... 7 = 468.75 kHz); `None` for
    /// steps outside the CH347 series.
    pub const fn ch347_index(self) -> Option<u8> {
        match self {
            Self::Mhz60 => Some(0),
            Self::Mhz30 => Some(1),
            Self::Mhz15 => Some(2),
            Self::Mhz7_5 => Some(3),
            Self::Mhz3_75 => Some(4),
            Self::Mhz1_875 => Some(5),
            Self::Khz937_5 => Some(6),
            Self::Khz468_75 => Some(7),
            _ => None,
        }
    }

    /// Next-faster CH347 clock used by the read/write boost toggles (2x the
    /// selected base speed), or `None` when `self` is not a CH347 step or is
    /// already the 60 MHz hardware maximum.
    pub const fn ch347_boost(self) -> Option<Self> {
        match self {
            Self::Mhz30 => Some(Self::Mhz60),
            Self::Mhz15 => Some(Self::Mhz30),
            Self::Mhz7_5 => Some(Self::Mhz15),
            Self::Mhz3_75 => Some(Self::Mhz7_5),
            Self::Mhz1_875 => Some(Self::Mhz3_75),
            Self::Khz937_5 => Some(Self::Mhz1_875),
            Self::Khz468_75 => Some(Self::Khz937_5),
            _ => None,
        }
    }

    /// XTW-5 step for a command 0x3A code (1..=7); `None` for 0 and for
    /// codes above 7.
    pub const fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::Mhz18),
            2 => Some(Self::Mhz9),
            3 => Some(Self::Mhz4_5),
            4 => Some(Self::Mhz2_25),
            5 => Some(Self::Mhz1_125),
            6 => Some(Self::Khz562_5),
            7 => Some(Self::Khz281_25),
            _ => None,
        }
    }

    pub const fn hz(self) -> u32 {
        match self {
            Self::Mhz60 => 60_000_000,
            Self::Mhz36 => 36_000_000,
            Self::Mhz30 => 30_000_000,
            Self::Mhz18 => 18_000_000,
            Self::Mhz15 => 15_000_000,
            Self::Mhz9 => 9_000_000,
            Self::Mhz7_5 => 7_500_000,
            Self::Mhz4_5 => 4_500_000,
            Self::Mhz3_75 => 3_750_000,
            Self::Mhz2_25 => 2_250_000,
            Self::Mhz1_875 => 1_875_000,
            Self::Mhz1_125 => 1_125_000,
            Self::Khz937_5 => 937_500,
            Self::Khz562_5 => 562_500,
            Self::Khz468_75 => 468_750,
            Self::Khz281_25 => 281_250,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Mhz60 => "60 MHz",
            Self::Mhz36 => "36 MHz",
            Self::Mhz30 => "30 MHz",
            Self::Mhz18 => "18 MHz",
            Self::Mhz15 => "15 MHz",
            Self::Mhz9 => "9 MHz",
            Self::Mhz7_5 => "7.5 MHz",
            Self::Mhz4_5 => "4.5 MHz",
            Self::Mhz3_75 => "3.75 MHz",
            Self::Mhz2_25 => "2.25 MHz",
            Self::Mhz1_875 => "1.875 MHz",
            Self::Mhz1_125 => "1.125 MHz",
            Self::Khz937_5 => "937.5 kHz",
            Self::Khz562_5 => "562.5 kHz",
            Self::Khz468_75 => "468.75 kHz",
            Self::Khz281_25 => "281.25 kHz",
        }
    }
}

/// Explicit target SPI channel selection for programmers with multiple
/// hardware SPI ports (XTW-5: channel 0 = SPI1, channel 1 = SPI2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SpiChannelSetting {
    /// Follow the channel presence flags reported by the device.
    Auto,
    /// Force the given zero-based channel even if its presence flag is clear.
    Fixed(u8),
}

impl SpiChannelSetting {
    pub const SELECTOR_LABELS: [&'static str; 3] = ["自动选择", "通道 0 (SPI1)", "通道 1 (SPI2)"];

    pub const fn selector_index(self) -> usize {
        match self {
            Self::Auto => 0,
            Self::Fixed(0) => 1,
            Self::Fixed(_) => 2,
        }
    }

    pub const fn from_selector_index(index: usize) -> Option<Self> {
        match index {
            0 => Some(Self::Auto),
            1 => Some(Self::Fixed(0)),
            2 => Some(Self::Fixed(1)),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "自动",
            Self::Fixed(0) => "通道 0 (SPI1)",
            Self::Fixed(_) => "通道 1 (SPI2)",
        }
    }
}

pub const fn spi_channel_label(channel: u8) -> &'static str {
    match channel {
        0 => "通道 0 (SPI1)",
        1 => "通道 1 (SPI2)",
        _ => "未知通道",
    }
}

/// Snapshot of a programmer's target SPI channel selection and availability.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpiChannelState {
    pub setting: SpiChannelSetting,
    /// Channel currently addressed by high-level commands.
    pub active: u8,
    /// Channels whose presence flag was set by the last device detection.
    pub available: [bool; 2],
    /// True when the active channel supports read/write clock boost (SPI1).
    pub boost_capable: bool,
}

/// Socket / programming-head mode for programmers with dual sockets (XTW-3
/// vendor modes 普通模式 / 一拖二模式).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SocketMode {
    /// Single socket, channel 1 (protocol channel byte 0).
    Normal,
    /// Program CH1 and CH2 simultaneously (protocol channel byte 2).
    Dual,
}

impl SocketMode {
    pub const ALL: [Self; 2] = [Self::Normal, Self::Dual];
    pub const SELECTOR_LABELS: [&'static str; 2] = ["普通模式", "一拖二模式"];

    pub const fn selector_index(self) -> usize {
        match self {
            Self::Normal => 0,
            Self::Dual => 1,
        }
    }

    pub const fn from_selector_index(index: usize) -> Option<Self> {
        match index {
            0 => Some(Self::Normal),
            1 => Some(Self::Dual),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        Self::SELECTOR_LABELS[self.selector_index()]
    }

    /// Channel byte sent in XTW-3 0x32/0x34/0x35 commands: normal mode
    /// addresses CH1 (0), dual mode broadcasts to CH1 and CH2 (2).
    pub const fn channel_byte(self) -> u8 {
        match self {
            Self::Normal => 0,
            Self::Dual => 2,
        }
    }
}

/// Snapshot of a programmer's socket mode and per-socket presence flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SocketState {
    pub mode: SocketMode,
    /// Per-socket presence reported by the device (CH1, CH2). When
    /// `presence_known` is false both entries are false.
    pub available: [bool; 2],
    /// True when the last presence query returned a valid status response.
    pub presence_known: bool,
}

/// Host-forced target SPI VCC setting for XTW-5's `0x39` voltage_code
/// byte. `None` in the API means automatic selection from the chip database.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SpiVcc {
    V1_8,
    V3_3,
}

impl SpiVcc {
    pub const ALL: [Self; 2] = [Self::V1_8, Self::V3_3];

    /// XTW-5 `0x39` voltage_code mapping (hardware does not support 5.0 V).
    pub const fn code(self) -> u8 {
        match self {
            Self::V3_3 => 0,
            Self::V1_8 => 1,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::V1_8 => "1.8 V",
            Self::V3_3 => "3.3 V",
        }
    }
}

/// One clock-rate probe performed during SPI auto-training.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpiTrainingAttempt {
    pub speed: SpiSpeed,
    /// True for a combined base + read-boost probe (XTW-5 18->36 MHz,
    /// CH347 30->60 MHz); false for ordinary base-clock probes.
    pub read_boost: bool,
    pub passed: bool,
    /// Number of consecutive full-block reads that matched the reference.
    pub matched_reads: u32,
    /// Total read attempts expected for this rate.
    pub total_reads: u32,
    pub error: Option<String>,
}

/// Result of an SPI auto-training run. The programmer has already been left
/// at `best_speed` with `best_read_boost` applied when this is returned
/// successfully.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpiTrainingResult {
    pub reference_offset: u64,
    pub reference_len: u64,
    pub reference_crc32: u32,
    pub best_speed: SpiSpeed,
    pub best_read_boost: bool,
    pub attempts: Vec<SpiTrainingAttempt>,
}

/// One speed-index probe performed during host-side SPI auto-training for
/// programmers that expose a vendor-defined speed index (EZP2025).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpeedIndexTrainingAttempt {
    pub speed_index: u8,
    pub label: &'static str,
    pub passed: bool,
    /// Number of consecutive full-block reads that matched the reference.
    pub matched_reads: u32,
    /// Total read attempts expected for this rate.
    pub total_reads: u32,
    pub error: Option<String>,
}

/// Result of a speed-index SPI auto-training run. The programmer has already
/// been left at `best_index` when this is returned successfully.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpeedIndexTrainingResult {
    pub reference_offset: u64,
    pub reference_len: u64,
    pub reference_crc32: u32,
    pub best_index: u8,
    pub best_label: &'static str,
    pub attempts: Vec<SpeedIndexTrainingAttempt>,
}

/// Result of a programmer/firmware-internal blank check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FastBlankCheckResult {
    /// True when the entire requested range was read as 0xFF.
    pub blank: bool,
    /// First non-0xFF byte's absolute chip address when `blank` is false.
    pub first_non_ff: Option<u64>,
}

/// Repeated byte or 32-bit little-endian word expected across a memory range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MemoryPattern {
    /// Every byte must equal this value.
    Byte(u8),
    /// Every 4-byte group interpreted as a little-endian u32 must equal this value.
    Dword(u32),
}

impl MemoryPattern {
    /// The default erased-flash pattern (all 0xFF bytes).
    pub const BLANK: Self = Self::Byte(0xFF);

    /// True when the pattern is all 0xFF bytes (byte 0xFF or dword 0xFFFFFFFF).
    pub const fn is_all_ff(self) -> bool {
        matches!(self, Self::Byte(0xFF) | Self::Dword(0xFFFF_FFFF))
    }

    /// Human-readable pattern label using an uppercase hex value.
    pub fn label(self) -> String {
        match self {
            Self::Byte(value) => format!("0x{value:02X}"),
            Self::Dword(value) => format!("0x{value:08X}"),
        }
    }

    /// Expected byte at `offset` bytes into the pattern (little-endian dword).
    pub const fn byte_at(self, offset: u64) -> u8 {
        match self {
            Self::Byte(value) => value,
            Self::Dword(value) => {
                let bytes = value.to_le_bytes();
                bytes[(offset & 3) as usize]
            }
        }
    }

    /// Whether `len` is a valid range length for this pattern.
    pub const fn accepts_len(self, len: u64) -> bool {
        match self {
            Self::Byte(_) => true,
            Self::Dword(_) => len.is_multiple_of(4),
        }
    }
}

/// Result of a programmer/firmware-internal pattern check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryPatternCheckResult {
    /// True when every byte in the requested range matched the pattern.
    pub matched: bool,
    /// First mismatching byte's absolute chip address when `matched` is false.
    pub first_mismatch: Option<u64>,
}

/// Raw result from a programmer's built-in chip detector.
#[derive(Debug, Clone)]
pub struct MemoryDetection {
    pub family: ChipFamily,
    pub id: Option<Vec<u8>>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgrammerCapabilities {
    pub spi: bool,
    pub i2c: bool,
    pub microwire: bool,
    pub max_spi_hz: u32,
    /// True when `i2c_probe` reliably reports an ACK/NACK. When false,
    /// protocols use a write-cycle delay instead of ACK polling.
    pub i2c_ack_polling: bool,
}

impl ProgrammerCapabilities {
    pub const CH341A: Self = Self {
        spi: true,
        i2c: true,
        microwire: true,
        // CH341A's SPI stream clock is fixed; this is a nominal reference
        // value used for display/diagnostics, not a programmable clock.
        max_spi_hz: 1_600_000,
        // CH341A stream mode does not expose a documented ACK result on this
        // path; hardware probing is still pending. Be conservative.
        i2c_ack_polling: false,
    };

    /// XTW-5 executes chip protocols internally; it does not expose raw SPI,
    /// I2C or Microwire bus transactions.
    pub const XTW5: Self = Self {
        spi: false,
        i2c: false,
        microwire: false,
        max_spi_hz: 0,
        i2c_ack_polling: false,
    };

    /// XTW100 likewise runs SPI NOR and I2C EEPROM protocols in firmware; its
    /// fastest selectable target clock is 36 MHz.
    pub const XTW100: Self = Self {
        spi: false,
        i2c: false,
        microwire: false,
        max_spi_hz: 36_000_000,
        i2c_ack_polling: false,
    };

    /// Minpro-I runs SPI NOR and I2C EEPROM protocols in its CH552G
    /// firmware. The vendor protocol has no host-selectable clock steps.
    pub const MINPROI: Self = Self {
        spi: false,
        i2c: false,
        microwire: false,
        max_spi_hz: 0,
        i2c_ack_polling: false,
    };

    /// EZP2025 is a HID vendor-defined high-level programmer: its firmware
    /// runs 25/24/93/95-series protocols and streams data through HID
    /// feature reports. It exposes no raw bus commands; its eight vendor
    /// speed indices are configured through the chip configure command.
    pub const EZP2025: Self = Self {
        spi: false,
        i2c: false,
        microwire: false,
        max_spi_hz: 12_000_000,
        i2c_ack_polling: false,
    };

    /// CH347T/CH347F exposes raw SPI (up to 60 MHz) and I2C transfers without
    /// Microwire support. CH347 reports one ACK byte per I2C output byte, so
    /// address probing and write-cycle polling are reliable.
    pub const CH347: Self = Self {
        spi: true,
        i2c: true,
        microwire: false,
        max_spi_hz: 60_000_000,
        i2c_ack_polling: true,
    };

    /// XTW-3 is a CH32V USB mass-storage high-level programmer; its firmware
    /// runs chip protocols and exchanges block requests through mailbox files.
    pub const XTW3: Self = Self {
        spi: false,
        i2c: false,
        microwire: false,
        max_spi_hz: 0,
        i2c_ack_polling: false,
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgrammerProfile {
    pub id: &'static str,
    pub name: &'static str,
    pub detail: &'static str,
    pub capabilities: ProgrammerCapabilities,
    /// Target voltages the board can supply in its current configuration.
    pub voltages: &'static [Voltage],
    /// Important wiring/safety note shown before connecting.
    pub note: &'static str,
}

/// A 93xx-style Microwire transfer: start bit, 2-bit opcode, address and zero
/// or more data words. Transports batch the whole request into one bus script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MicrowireRequest {
    /// 8 for 93Cxx byte organization, 16 for 93Cxx word organization.
    pub org_bits: u8,
    /// Number of address bits after the opcode (0 when not applicable).
    pub address_bits: u8,
    /// Two-bit opcode (MSB first on the wire).
    pub opcode: u8,
    pub address: u16,
    pub write_words: Vec<u16>,
    pub read_words: usize,
}

impl MicrowireRequest {
    pub fn read(org_bits: u8, address_bits: u8, address: u16, words: usize) -> Self {
        Self {
            org_bits,
            address_bits,
            opcode: 0b10,
            address,
            write_words: Vec::new(),
            read_words: words,
        }
    }

    pub fn write(org_bits: u8, address_bits: u8, address: u16, words: Vec<u16>) -> Self {
        Self {
            org_bits,
            address_bits,
            opcode: 0b01,
            address,
            write_words: words,
            read_words: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct BusStats {
    /// Logical protocol transactions (one SPI CS frame, one I2C transfer...).
    pub transactions: u64,
    /// USB-level submissions. Zero for in-memory mocks.
    pub usb_transfers: u64,
    pub bytes_out: u64,
    pub bytes_in: u64,
    pub delay_us: u64,
}

impl BusStats {
    pub fn delta(self, before: Self) -> Self {
        Self {
            transactions: self.transactions.saturating_sub(before.transactions),
            usb_transfers: self.usb_transfers.saturating_sub(before.usb_transfers),
            bytes_out: self.bytes_out.saturating_sub(before.bytes_out),
            bytes_in: self.bytes_in.saturating_sub(before.bytes_in),
            delay_us: self.delay_us.saturating_sub(before.delay_us),
        }
    }
}

#[cfg(test)]
mod spi_mode_tests {
    use super::SpiMode;

    #[test]
    fn spi_mode_numbers_labels_and_flags_match_spec() {
        let expected = [
            (SpiMode::Mode0, 0, "Mode 0", false, false),
            (SpiMode::Mode1, 1, "Mode 1", false, true),
            (SpiMode::Mode2, 2, "Mode 2", true, false),
            (SpiMode::Mode3, 3, "Mode 3", true, true),
        ];
        assert_eq!(SpiMode::ALL.len(), expected.len());
        for (index, (mode, number, label, cpol, cpha)) in expected.into_iter().enumerate() {
            assert_eq!(mode.number(), number);
            assert_eq!(mode.label(), label);
            assert_eq!(mode.selector_index(), index);
            assert_eq!(SpiMode::from_selector_index(index), Some(mode));
            assert_eq!(mode.cpol(), cpol, "{label}");
            assert_eq!(mode.cpha(), cpha, "{label}");
        }
        assert_eq!(SpiMode::from_selector_index(4), None);
    }
}

#[cfg(test)]
mod spi_speed_tests {
    use super::SpiSpeed;

    #[test]
    fn xtw5_codes_round_trip_through_every_step() {
        assert_eq!(SpiSpeed::ALL.len(), 7);
        for (index, speed) in SpiSpeed::ALL.iter().enumerate() {
            assert_eq!(speed.code(), index as u8 + 1, "{}", speed.label());
            assert_eq!(SpiSpeed::from_code(speed.code()), Some(*speed));
        }
        assert_eq!(SpiSpeed::from_code(0), None);
        assert_eq!(SpiSpeed::from_code(8), None);
        assert_eq!(SpiSpeed::from_code(0xFF), None);
    }

    #[test]
    fn xtw5_steps_halve_down_to_281_25_khz() {
        let mut hz = 18_000_000;
        for speed in SpiSpeed::ALL {
            assert_eq!(speed.hz(), hz, "{}", speed.label());
            hz /= 2;
        }
        assert_eq!(SpiSpeed::Khz562_5.label(), "562.5 kHz");
        assert_eq!(SpiSpeed::Khz281_25.label(), "281.25 kHz");
    }

    #[test]
    fn universal_prefix_is_the_five_firmware_independent_steps() {
        let universal = &SpiSpeed::ALL[..SpiSpeed::XTW5_UNIVERSAL_STEPS];
        assert_eq!(universal.len(), 5);
        assert_eq!(universal[0], SpiSpeed::Mhz18);
        assert_eq!(universal[4], SpiSpeed::Mhz1_125);
        // The gated tail is exactly the pair of codes stock firmware drops.
        assert_eq!(
            &SpiSpeed::ALL[SpiSpeed::XTW5_UNIVERSAL_STEPS..],
            &[SpiSpeed::Khz562_5, SpiSpeed::Khz281_25]
        );
    }
}
