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

    /// Change the programmer's target SPI clock. This is independent of raw
    /// SPI transaction support and is used by high-level programmers such as
    /// the XTW-5, which persist the clock setting on the device.
    fn set_spi_speed(&mut self, _speed: SpiSpeed) -> Result<()> {
        Err(Error::Unsupported(format!(
            "{} does not support SPI speed control",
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
/// runtime clock control (XTW-5: 18 MHz divided by 1, 2, 4, 8 or 16).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SpiSpeed {
    Mhz18,
    Mhz9,
    Mhz4_5,
    Mhz2_25,
    Mhz1_125,
}

impl SpiSpeed {
    pub const ALL: [Self; 5] = [
        Self::Mhz18,
        Self::Mhz9,
        Self::Mhz4_5,
        Self::Mhz2_25,
        Self::Mhz1_125,
    ];

    /// XTW-5 command 0x3A speed code.
    pub const fn code(self) -> u8 {
        match self {
            Self::Mhz18 => 1,
            Self::Mhz9 => 2,
            Self::Mhz4_5 => 3,
            Self::Mhz2_25 => 4,
            Self::Mhz1_125 => 5,
        }
    }

    pub const fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::Mhz18),
            2 => Some(Self::Mhz9),
            3 => Some(Self::Mhz4_5),
            4 => Some(Self::Mhz2_25),
            5 => Some(Self::Mhz1_125),
            _ => None,
        }
    }

    pub const fn hz(self) -> u32 {
        match self {
            Self::Mhz18 => 18_000_000,
            Self::Mhz9 => 9_000_000,
            Self::Mhz4_5 => 4_500_000,
            Self::Mhz2_25 => 2_250_000,
            Self::Mhz1_125 => 1_125_000,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Mhz18 => "18 MHz",
            Self::Mhz9 => "9 MHz",
            Self::Mhz4_5 => "4.5 MHz",
            Self::Mhz2_25 => "2.25 MHz",
            Self::Mhz1_125 => "1.125 MHz",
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
    /// True for the combined 18 MHz base + read-boost (36 MHz data phase)
    /// probe; false for ordinary base-clock probes.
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
