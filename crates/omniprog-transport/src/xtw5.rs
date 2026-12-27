// SPDX-License-Identifier: GPL-3.0-or-later
//! XTW-5 programmer over WinUSB (nusb).
//!
//! The XTW-5 is an ARM-based programmer that executes chip detection,
//! read/write/erase and timing itself. This backend speaks its framed USB
//! protocol and exposes the high-level memory operations of
//! [`omniprog_core::bus::Programmer`] instead of raw SPI/I2C transactions.

use crate::ch341a::DeviceEntry;
use crate::iap::{ensure_iap_extension, extract_iap_payload};
use nusb::transfer::{Bulk, In, Out, TransferError};
use nusb::{Endpoint, Interface, MaybeFuture};
use omniprog_core::bus::{
    BusStats, FastBlankCheckResult, MemoryDetection, MemoryPattern, MemoryPatternCheckResult,
    Programmer, ProgrammerCapabilities, ProgrammerInfo, SpiChannelSetting, SpiChannelState,
    SpiSpeed, SpiTrainingAttempt, SpiTrainingResult, SpiVcc, spi_channel_label,
};
use omniprog_core::control::{CancelToken, Phase, Progress};
use omniprog_core::error::{Error, Result};
use omniprog_core::model::{
    ChipFamily, ChipGeometry, ChipSpec, FourByteStyle, NorAddressing, Voltage,
};
use omniprog_core::range::ByteRange;
use omniprog_core::training::{
    HOST_TRAINING_BLOCK_LEN, HOST_TRAINING_REPEATS, TrainingReference, collect_training_references,
    training_probe_done,
};
use std::path::Path;
use std::time::{Duration, Instant};

const VID_XTW5: u16 = 0x1A86;
const PID_XTW5: u16 = 0x1001;
const EP_OUT: u8 = 0x02;
const EP_IN: u8 = 0x81;

const CMD_GET_FIRMWARE: u8 = 0x10;
/// Hardware-version string (`HardVer` factory key, NUL-terminated).
const CMD_GET_HARDWARE: u8 = 0x11;
const CMD_GET_SERIAL: u8 = 0x12;
const CMD_GET_MODEL: u8 = 0x13;
const CMD_FLOW_CONTROL: u8 = 0x20;
const CMD_DETECT_ID: u8 = 0x31;
const CMD_ERASE_STATUS: u8 = 0x32;
const CMD_READ: u8 = 0x34;
const CMD_WRITE: u8 = 0x35;
/// Explicit per-channel presence query: payload `[chipType]`, response two
/// bytes `[CH1, CH2]` (`0x00` = present, `0xFF` = absent), or a generic ACK.
const CMD_CHANNEL_PRESENCE: u8 = 0x38;
const CMD_CONFIGURE: u8 = 0x39;
const CMD_SET_SPI_SPEED: u8 = 0x3A;
/// v14 firmware extension: payload `[0|1]` enables/disables one-step
/// (2x) faster SPI1 clocking for the page-program data phase.
const CMD_SET_WRITE_BOOST: u8 = 0x3B;
/// v15 firmware extension: erase one 4 KiB sector, 32 KiB block or 64 KiB
/// block using the chip parameters configured by 0x39. Legacy payload is
/// `[size_code, addr_be32]` (channel 0); v19 `.8P` extends it to
/// `[size_code, addr_be32, channel]`. Response kind 0x3C carries a one-byte
/// status (0 = ok, 2 = WIP timeout, 3 = busy before erase, 4 = invalid
/// request, 5 = chip status register fault).
const CMD_SECTOR_ERASE: u8 = 0x3C;
/// v16 firmware extension: payload `[0|1]` enables/disables one-step (2x)
/// faster SPI1 clocking for the SPI NOR read data phase.
const CMD_SET_READ_BOOST: u8 = 0x3D;
/// v17 `.8C` firmware extension: compute a standard CRC-32/ISO-HDLC over a
/// SPI NOR range inside the MCU. Legacy payload is `[family=1, addr_be32,
/// len_be32, seed_be32]` (channel 0); v19 `.8P` extends it to
/// `[family=1, channel, addr_be32, len_be32, seed_be32]`. Response kind 0x3E
/// carries `[status, crc_state_be32]` where status 0 is success and
/// crc_state is the raw (non-finalized) accumulator so the host can continue
/// the CRC across multiple commands.
const CMD_FAST_VERIFY: u8 = 0x3E;
/// v18 `.8K` firmware extension generalized by v19 `.8P`: check a SPI NOR
/// range for a repeated byte or little-endian DWORD pattern inside the MCU
/// and return the first mismatching byte address. Legacy `.8K` payload is
/// `[family=1, addr_be32, len_be32]` (channel 0, byte 0xFF); `.8P` payload is
/// `[family=1, channel, addr_be32, len_be32, unit(0=byte,1=dword),
/// pattern_be32]`. Response kind 0x3F carries `[status, address_be32]`
/// (0 = matched, 1 = mismatch at first bad byte address, 2 = invalid request).
const CMD_FAST_BLANK_CHECK: u8 = 0x3F;
/// v19 `.8P` firmware extension: query or clear the internal write error
/// latch. Payload `[0=query|1=clear]`; response kind 0x40 carries
/// `[busy, error_code, last_sr]`. Error codes are writer status values; 0xE1
/// means the chip status register read returned 0xFF (register fault).
const CMD_WRITE_STATUS: u8 = 0x40;
/// v20 `.8X` firmware extension: raw SPI transaction used by SPI NOR security
/// registers (OTP areas). Payload is `[channel, tx_len_be16, rx_len_be16,
/// tx_bytes...]` with tx_len 1..=512 and rx_len 0..=256. A successful response
/// has kind 0x41 and payload = the rx_len received bytes; invalid requests get
/// kind 0x81 with payload `[0xFF]`.
const CMD_RAW_SPI: u8 = 0x41;
/// v21 `.8N` firmware extension: prepare the next command frame buffer.
/// Payload `[0 = CMD_A | 1 = READ_A]`, response kind 0x42 with empty payload.
/// Large raw SPI requests (> ~1 KiB TX) are delivered in the 8 KiB READ_A
/// buffer; the raw handler resets the pointer back to CMD_A after responding.
const CMD_RAW_PREPARE: u8 = 0x42;
const RAW_SPI_V20_MAX_TX: usize = 512;
const RAW_SPI_V20_MAX_RX: usize = 256;
const RAW_SPI_MAX_TX: usize = 7936;
const RAW_SPI_MAX_RX: usize = 8184;
/// Largest raw TX that still fits in the 1056-byte default CMD_A receive
/// buffer together with frame headers (tx + 13 bytes total).
const RAW_SPI_CMD_A_SAFE_TX: usize = 1000;
const CMD_ENTER_BOOT: u8 = 0xF0;

/// Probe window used to detect whether the 36 MHz read data phase has the
/// deterministic one-bit sampling delay. Must be >= 16 bytes so the firmware
/// uses the boosted DMA path rather than its unboosted slow read fallback.
const READ_BOOST_PROBE_LEN: usize = 64;
const CMD_BOOT_WRITE: u8 = 0xF1;
const CMD_BOOT_REBOOT: u8 = 0xF2;
const CMD_BOOT_VERIFY: u8 = 0xF3;

const BOOT_SERIAL: &str = "102000001E";

const FAMILY_SPI_NOR: u8 = 1;
const FAMILY_I2C_EEPROM: u8 = 2;

const IO_TIMEOUT: Duration = Duration::from_secs(3);
/// The firmware synchronously waits for WIP after issuing a sector/block
/// erase (typ. 45-150 ms, spec max up to ~2 s on slow parts), so leave a wide
/// margin before declaring the command timed out.
const SECTOR_ERASE_TIMEOUT: Duration = Duration::from_secs(40);
/// Host-side chunk size for firmware-internal CRC verification and blank
/// checks. Each command returns one progress event; 256 KiB is ~0.12 s at
/// 18 MHz and ~1.9 s at the slowest 1.125 MHz speed, leaving a wide margin
/// under FAST_INTERNAL_TIMEOUT.
const FAST_INTERNAL_HOST_CHUNK: u64 = 256 * 1024;
const FAST_INTERNAL_TIMEOUT: Duration = Duration::from_secs(30);

/// SPI auto-training probes the eight equal partitions for a non-FF
/// reference set at the safe 1.125 MHz baseline, then tests candidate clocks
/// fastest-first until one passes a sustained read check. Tiny chips use the
/// whole chip as the reference; the sequential fallback scan is shared with
/// the core training helper.
const SPI_TRAINING_CANDIDATES: [SpiSpeed; 4] = [
    SpiSpeed::Mhz2_25,
    SpiSpeed::Mhz4_5,
    SpiSpeed::Mhz9,
    SpiSpeed::Mhz18,
];

fn map_nusb(err: impl std::fmt::Display) -> Error {
    Error::Usb(err.to_string())
}

fn map_transfer_error(err: TransferError) -> Error {
    Error::Usb(format!("USB transfer failed: {err:?}"))
}

fn crc16_modbus(data: &[u8]) -> u16 {
    let mut crc = 0xFFFFu16;
    for &byte in data {
        crc ^= u16::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xA001
            } else {
                crc >> 1
            };
        }
    }
    crc
}

/// Build one XTW-5 request frame:
/// `02 cmd 00 01 len_hi len_lo payload crc_hi crc_lo`.
fn encode_frame(cmd: u8, payload: &[u8]) -> Result<Vec<u8>> {
    if payload.len() > usize::from(u16::MAX) {
        return Err(Error::InvalidArgument(
            "XTW-5 request payload exceeds 65535 bytes".into(),
        ));
    }
    let mut body = Vec::with_capacity(5 + payload.len());
    body.push(cmd);
    body.push(0);
    body.push(1);
    body.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    body.extend_from_slice(payload);
    let crc = crc16_modbus(&body);
    let mut frame = Vec::with_capacity(body.len() + 3);
    frame.push(0x02);
    frame.extend_from_slice(&body);
    frame.extend_from_slice(&crc.to_be_bytes());
    Ok(frame)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Response {
    kind: u8,
    payload: Vec<u8>,
}

fn encode_raw_spi_payload_limited(
    channel: u8,
    write: &[u8],
    read_len: usize,
    max_tx: usize,
    max_rx: usize,
) -> Result<Vec<u8>> {
    if channel > 1 {
        return Err(Error::InvalidArgument(format!(
            "XTW-5 raw SPI channel {channel} is invalid (expected 0 or 1)"
        )));
    }
    if write.is_empty() || write.len() > max_tx {
        return Err(Error::InvalidArgument(format!(
            "XTW-5 raw SPI tx length {} must be 1..={max_tx}",
            write.len()
        )));
    }
    if read_len > max_rx {
        return Err(Error::InvalidArgument(format!(
            "XTW-5 raw SPI rx length {read_len} exceeds {max_rx}"
        )));
    }
    let mut payload = Vec::with_capacity(5 + write.len());
    payload.push(channel);
    payload.extend_from_slice(&(write.len() as u16).to_be_bytes());
    payload.extend_from_slice(&(read_len as u16).to_be_bytes());
    payload.extend_from_slice(write);
    Ok(payload)
}

#[cfg(test)]
fn encode_raw_spi_payload(channel: u8, write: &[u8], read_len: usize) -> Result<Vec<u8>> {
    encode_raw_spi_payload_limited(channel, write, read_len, RAW_SPI_MAX_TX, RAW_SPI_MAX_RX)
}

fn parse_raw_spi_response(response: &Response, read_len: usize) -> Result<Vec<u8>> {
    if response.kind == (CMD_RAW_SPI | 0x80) {
        return Err(Error::Protocol(
            "XTW-5 固件拒绝了原始 SPI 请求（通道或长度无效）".into(),
        ));
    }
    if response.kind != CMD_RAW_SPI {
        return Err(Error::Protocol(format!(
            "XTW-5 raw SPI response has type 0x{:02X}",
            response.kind
        )));
    }
    if response.payload.len() != read_len {
        return Err(Error::Protocol(format!(
            "XTW-5 raw SPI returned {} bytes, expected {read_len}",
            response.payload.len()
        )));
    }
    Ok(response.payload.clone())
}

/// Build the shared 12-byte 0x34/0x35 request header. `addr` is the first
/// address of this chunk and `end_addr` is the exclusive range end used by the
/// firmware read loop; `chunk` is the chunk length in bytes.
fn erase_size_code(len: u64) -> Option<u8> {
    match len {
        4096 => Some(0),
        0x8000 => Some(1),
        0x10000 => Some(2),
        _ => None,
    }
}

fn encode_sector_erase_payload(size_code: u8, addr: u32) -> [u8; 5] {
    let mut payload = [0u8; 5];
    payload[0] = size_code;
    payload[1..5].copy_from_slice(&addr.to_be_bytes());
    payload
}

fn encode_sector_erase_payload_ext(size_code: u8, addr: u32, channel: u8) -> [u8; 6] {
    let mut payload = [0u8; 6];
    payload[0] = size_code;
    payload[1..5].copy_from_slice(&addr.to_be_bytes());
    payload[5] = channel;
    payload
}

fn encode_fast_verify_payload(addr: u32, len: u32, seed: u32) -> [u8; 13] {
    let mut payload = [0u8; 13];
    payload[0] = FAMILY_SPI_NOR;
    payload[1..5].copy_from_slice(&addr.to_be_bytes());
    payload[5..9].copy_from_slice(&len.to_be_bytes());
    payload[9..13].copy_from_slice(&seed.to_be_bytes());
    payload
}

fn encode_fast_verify_payload_ext(addr: u32, len: u32, seed: u32, channel: u8) -> [u8; 14] {
    let mut payload = [0u8; 14];
    payload[0] = FAMILY_SPI_NOR;
    payload[1] = channel;
    payload[2..6].copy_from_slice(&addr.to_be_bytes());
    payload[6..10].copy_from_slice(&len.to_be_bytes());
    payload[10..14].copy_from_slice(&seed.to_be_bytes());
    payload
}

fn parse_fast_verify_response(response: &Response) -> Result<u32> {
    if response.kind != CMD_FAST_VERIFY && response.kind != (CMD_FAST_VERIFY | 0x80) {
        return Err(Error::Protocol(format!(
            "XTW-5 fast verify response has type 0x{:02X}",
            response.kind
        )));
    }
    match response.payload.as_slice() {
        [0, a, b, c, d] => Ok(u32::from_be_bytes([*a, *b, *c, *d])),
        [status, ..] => Err(Error::Protocol(format!(
            "XTW-5 fast verify failed with status 0x{status:02X}"
        ))),
        payload => Err(Error::Protocol(format!(
            "XTW-5 fast verify returned {} payload bytes",
            payload.len()
        ))),
    }
}

fn encode_fast_blank_check_payload(addr: u32, len: u32) -> [u8; 9] {
    let mut payload = [0u8; 9];
    payload[0] = FAMILY_SPI_NOR;
    payload[1..5].copy_from_slice(&addr.to_be_bytes());
    payload[5..9].copy_from_slice(&len.to_be_bytes());
    payload
}

fn encode_pattern_check_payload(
    addr: u32,
    len: u32,
    pattern: MemoryPattern,
    channel: u8,
) -> [u8; 15] {
    let mut payload = [0u8; 15];
    payload[0] = FAMILY_SPI_NOR;
    payload[1] = channel;
    payload[2..6].copy_from_slice(&addr.to_be_bytes());
    payload[6..10].copy_from_slice(&len.to_be_bytes());
    match pattern {
        MemoryPattern::Byte(value) => {
            payload[10] = 0;
            let repeated = u32::from(value) * 0x0101_0101;
            payload[11..15].copy_from_slice(&repeated.to_be_bytes());
        }
        MemoryPattern::Dword(value) => {
            payload[10] = 1;
            payload[11..15].copy_from_slice(&value.to_be_bytes());
        }
    }
    payload
}

fn parse_fast_blank_check_response(response: &Response) -> Result<FastBlankCheckResult> {
    if response.kind != CMD_FAST_BLANK_CHECK && response.kind != (CMD_FAST_BLANK_CHECK | 0x80) {
        return Err(Error::Protocol(format!(
            "XTW-5 fast blank check response has type 0x{:02X}",
            response.kind
        )));
    }
    match response.payload.as_slice() {
        [0, _, _, _, _] => Ok(FastBlankCheckResult {
            blank: true,
            first_non_ff: None,
        }),
        [1, a, b, c, d] => Ok(FastBlankCheckResult {
            blank: false,
            first_non_ff: Some(u64::from(u32::from_be_bytes([*a, *b, *c, *d]))),
        }),
        [2, ..] => Err(Error::Protocol(
            "XTW-5 fast blank check rejected the request (status 0x02)".into(),
        )),
        [status, ..] => Err(Error::Protocol(format!(
            "XTW-5 fast blank check failed with status 0x{status:02X}"
        ))),
        payload => Err(Error::Protocol(format!(
            "XTW-5 fast blank check returned {} payload bytes",
            payload.len()
        ))),
    }
}

fn encode_transfer_header(
    channel: u8,
    family: u8,
    addr: u32,
    end_addr: u32,
    chunk: u16,
) -> [u8; 12] {
    let mut header = [0u8; 12];
    header[0] = channel;
    header[1] = family;
    header[2..6].copy_from_slice(&addr.to_be_bytes());
    header[6..10].copy_from_slice(&end_addr.to_be_bytes());
    header[10..12].copy_from_slice(&chunk.to_be_bytes());
    header
}

fn parse_detect_channel_flags(payload: &[u8]) -> Option<[bool; 2]> {
    if payload.len() == 6 {
        Some([payload[4] == 0x00, payload[5] == 0x00])
    } else {
        None
    }
}

fn resolve_active_channel(
    setting: SpiChannelSetting,
    previous: Option<u8>,
    available: &[u8],
) -> Option<u8> {
    match setting {
        SpiChannelSetting::Fixed(channel) => Some(channel),
        SpiChannelSetting::Auto => previous
            .filter(|channel| available.contains(channel))
            .or_else(|| available.first().copied()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Xtw5WriteStatus {
    busy: bool,
    error: u8,
    error_src_reg: u8,
}

fn parse_write_status_response(response: &Response) -> Result<Xtw5WriteStatus> {
    if response.kind != CMD_WRITE_STATUS && response.kind != (CMD_WRITE_STATUS | 0x80) {
        return Err(Error::Protocol(format!(
            "XTW-5 write status response has type 0x{:02X}",
            response.kind
        )));
    }
    match response.payload.as_slice() {
        [busy, error, error_src_reg] if *busy <= 1 => Ok(Xtw5WriteStatus {
            busy: *busy != 0,
            error: *error,
            error_src_reg: *error_src_reg,
        }),
        [busy, ..] => Err(Error::Protocol(format!(
            "XTW-5 write status returned invalid busy byte 0x{busy:02X}"
        ))),
        payload => Err(Error::Protocol(format!(
            "XTW-5 write status returned {} payload bytes, expected 3",
            payload.len()
        ))),
    }
}

fn parse_response(bytes: &[u8]) -> Result<Response> {
    if bytes.len() < 8 {
        return Err(Error::Protocol(format!(
            "short XTW-5 response ({} bytes)",
            bytes.len()
        )));
    }
    if bytes[0] != 0x02 {
        return Err(Error::Protocol(format!(
            "bad XTW-5 response start byte 0x{:02X}",
            bytes[0]
        )));
    }
    let len = (usize::from(bytes[4]) << 8) | usize::from(bytes[5]);
    if bytes.len() < 8 + len {
        return Err(Error::Protocol(format!(
            "truncated XTW-5 response: header length {len}, got {} bytes",
            bytes.len()
        )));
    }
    Ok(Response {
        kind: bytes[1],
        payload: bytes[6..6 + len].to_vec(),
    })
}

fn validate_command_response(cmd: u8, response: &Response) -> Result<()> {
    // A generic ACK (cmd 0, empty payload) is a valid response for commands
    // whose success is signalled by the ACK itself (0x39/0x20/boost), and for
    // 0x31 where the firmware returns it when neither channel detects a chip
    // (or the two channels disagree). detect_memory/refresh_channel interpret
    // the empty payload as "no chip" instead of treating it as a protocol
    // error; a non-empty payload on a generic ACK is still rejected.
    let generic_ack = response.kind == 0;
    if generic_ack {
        if !response.payload.is_empty()
            || !matches!(
                cmd,
                CMD_CONFIGURE
                    | CMD_FLOW_CONTROL
                    | CMD_DETECT_ID
                    | CMD_GET_HARDWARE
                    | CMD_CHANNEL_PRESENCE
                    | CMD_SET_WRITE_BOOST
                    | CMD_SET_READ_BOOST
            )
        {
            return Err(Error::Protocol(format!(
                "XTW-5 response to 0x{cmd:02X} is a generic ACK with {} payload bytes",
                response.payload.len()
            )));
        }
    } else if response.kind != cmd && response.kind != (cmd | 0x80) {
        return Err(Error::Protocol(format!(
            "XTW-5 response to 0x{cmd:02X} has type 0x{:02X}",
            response.kind
        )));
    }
    Ok(())
}

/// The vendor host app treats a valid response to 0x3A as success and reads
/// the payload byte as the active speed code (it checks twice that the value
/// is 5 after selecting 1.125 MHz). Require the exact echo of the requested
/// code so an unrelated or stale response is not mistaken for success.
fn validate_spi_speed_response(speed: SpiSpeed, response: &Response) -> Result<()> {
    if response.payload.as_slice() != [speed.code()] {
        return Err(Error::Protocol(format!(
            "XTW-5 SPI speed response for code {} was {:02X?}, expected [0x{:02X}]",
            speed.code(),
            response.payload,
            speed.code()
        )));
    }
    Ok(())
}

fn trim_nul(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).trim().to_string()
}

fn xtw5_field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let rest = line.strip_prefix("XTW5: ")?;
    rest.split("; ").find_map(|part| {
        let (name, value) = part.split_once('=')?;
        (name.trim() == key).then_some(value.trim())
    })
}

fn select_xtw5_metadata(chip: &ChipSpec) -> Option<&str> {
    let lines: Vec<&str> = chip
        .metadata
        .iter()
        .map(String::as_str)
        .filter(|line| line.starts_with("XTW5: "))
        .collect();
    if lines.is_empty() {
        return None;
    }
    lines
        .iter()
        .find(|line| {
            xtw5_field(line, "ChipName").is_some_and(|name| name.eq_ignore_ascii_case(&chip.name))
        })
        .or_else(|| lines.first())
        .copied()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Xtw5ChipParams {
    family: u8,
    voltage_code: u8,
    chip_para: u8,
    chip_para1: u8,
    page_size: u16,
    capacity: u32,
    erase_time_ms: u64,
}

impl Xtw5ChipParams {
    fn from_chip(chip: &ChipSpec, vcc_override: Option<SpiVcc>) -> Result<Self> {
        let family = match &chip.geometry {
            ChipGeometry::SpiNor { .. } => FAMILY_SPI_NOR,
            ChipGeometry::I2cEeprom { .. } => FAMILY_I2C_EEPROM,
            ChipGeometry::Microwire { .. } => {
                return Err(Error::Unsupported(format!(
                    "{}: XTW-5 兼容层暂不支持 Microwire 93 系列",
                    chip.name
                )));
            }
            ChipGeometry::SpiNand { .. } => {
                return Err(Error::Unsupported(format!(
                    "{}: XTW-5 兼容层暂不支持 SPI NAND",
                    chip.name
                )));
            }
            ChipGeometry::SpiEeprom25 { .. }
            | ChipGeometry::SpiEeprom95 { .. }
            | ChipGeometry::DataFlash45 { .. }
            | ChipGeometry::SwdArm { .. } => {
                return Err(Error::Unsupported(format!(
                    "{}: XTW-5 兼容层暂不支持 {}",
                    chip.name,
                    chip.family.label()
                )));
            }
            ChipGeometry::Unsupported { reason } => {
                return Err(Error::Unsupported(reason.clone()));
            }
        };

        let meta = select_xtw5_metadata(chip);
        let field = |key: &str| meta.and_then(|line| xtw5_field(line, key));
        let parse_u64 = |key: &str| -> Result<Option<u64>> {
            match field(key) {
                Some(value) if !value.is_empty() => value.parse::<u64>().map(Some).map_err(|_| {
                    Error::Database(format!(
                        "{}: invalid XTW5 metadata {key}={value:?}",
                        chip.name
                    ))
                }),
                _ => Ok(None),
            }
        };
        let parse_u8 = |key: &str| -> Result<Option<u8>> {
            match parse_u64(key)? {
                Some(value) => u8::try_from(value).map(Some).map_err(|_| {
                    Error::Database(format!("{}: XTW5 metadata {key} out of range", chip.name))
                }),
                None => Ok(None),
            }
        };

        let voltage_code = if let Some(vcc) = vcc_override {
            vcc.code()
        } else {
            match parse_u64("Voltage")? {
                Some(3300) => 0,
                Some(1800) => 1,
                Some(5000) => 2,
                Some(other) => {
                    return Err(Error::Unsupported(format!(
                        "{}: XTW5 metadata Voltage={other} mV is not supported",
                        chip.name
                    )));
                }
                None => match chip.voltage {
                    Voltage::V3_3 => 0,
                    Voltage::V1_8 => 1,
                    Voltage::V5_0 => 2,
                    other => {
                        return Err(Error::Unsupported(format!(
                            "{}: XTW-5 不支持电压 {}",
                            chip.name,
                            other.label()
                        )));
                    }
                },
            }
        };

        let capacity = match parse_u64("Capacity")? {
            Some(value) if value != 0 => value,
            _ => chip.size_bytes,
        };
        if capacity != chip.size_bytes {
            return Err(Error::Database(format!(
                "{}: XTW5 metadata capacity {capacity} differs from chip size {}",
                chip.name, chip.size_bytes
            )));
        }
        let capacity = u32::try_from(capacity).map_err(|_| {
            Error::Unsupported(format!(
                "{}: XTW-5 protocol capacity exceeds 32-bit address space",
                chip.name
            ))
        })?;

        let page_size = match parse_u64("PageSize")? {
            Some(value) if value != 0 => value,
            _ => u64::from(chip.page_size().ok_or_else(|| {
                Error::Unsupported(format!("{}: XTW-5 无法确定 PageSize", chip.name))
            })?),
        };
        let page_size = u16::try_from(page_size).map_err(|_| {
            Error::Unsupported(format!(
                "{}: XTW5 PageSize {page_size} exceeds 65535",
                chip.name
            ))
        })?;

        let (default_para, default_para1) = match &chip.geometry {
            ChipGeometry::SpiNor {
                addressing,
                erase_map,
                ..
            } => {
                let para = match addressing {
                    NorAddressing::ThreeByte => 0,
                    NorAddressing::FourByte(FourByteStyle::Spansion) => 8,
                    NorAddressing::FourByte(_) => 4,
                };
                let _ = erase_map;
                (para, 0)
            }
            ChipGeometry::I2cEeprom { address_bytes, .. } => (u8::from(*address_bytes > 1), 0),
            _ => unreachable!(),
        };
        let chip_para = parse_u8("ChipPara")?.unwrap_or(default_para);
        let chip_para1 = parse_u8("ChipPara1")?.unwrap_or(default_para1);
        let erase_time_ms = parse_u64("EraseTime")?
            .filter(|value| *value != 0)
            .unwrap_or(120_000)
            .clamp(1_000, 600_000);

        Ok(Self {
            family,
            voltage_code,
            chip_para,
            chip_para1,
            page_size,
            capacity,
            erase_time_ms,
        })
    }

    fn configure_payload(self) -> Vec<u8> {
        let mut payload = Vec::with_capacity(10);
        payload.push(self.family);
        payload.push(self.voltage_code);
        payload.push(self.chip_para);
        payload.push(self.chip_para1);
        payload.extend_from_slice(&self.page_size.to_be_bytes());
        payload.extend_from_slice(&self.capacity.to_be_bytes());
        payload
    }
}

/// Enumerate XTW-5 devices visible through WinUSB.
pub fn list_devices() -> Result<Vec<DeviceEntry>> {
    let devices = nusb::list_devices().wait().map_err(map_nusb)?;
    let mut out = Vec::new();
    for info in devices {
        if info.vendor_id() != VID_XTW5 || info.product_id() != PID_XTW5 {
            continue;
        }
        let index = out.len();
        let product = info.product_string().unwrap_or("XTW-5");
        let serial = info.serial_number().unwrap_or("");
        out.push(DeviceEntry {
            index,
            id: format!("{}:{}", info.bus_id(), info.device_address()),
            name: product.to_string(),
            detail: if serial.is_empty() {
                format!("VID {VID_XTW5:04x}:PID {PID_XTW5:04x}")
            } else {
                format!("VID {VID_XTW5:04x}:PID {PID_XTW5:04x}, serial {serial}")
            },
        });
    }
    Ok(out)
}

pub fn open(index: Option<usize>) -> Result<Box<dyn Programmer>> {
    let wanted = index.unwrap_or(0);
    let devices = nusb::list_devices().wait().map_err(map_nusb)?;
    let info = devices
        .into_iter()
        .filter(|d| d.vendor_id() == VID_XTW5 && d.product_id() == PID_XTW5)
        .nth(wanted)
        .ok_or_else(|| Error::DeviceNotFound("XTW-5 (1a86:1001) not found".into()))?;
    let display = format!(
        "{} {:04x}:{:04x}",
        info.product_string().unwrap_or("XTW-5"),
        info.vendor_id(),
        info.product_id()
    );
    let device = info.open().wait().map_err(|e| Error::DriverUnavailable {
        device: display.clone(),
        hint: format!(
            "WinUSB 打开失败：{e}。请确认 XTW-5 接口 0 已由 WinUSB 驱动接管，且未被其他程序占用。"
        ),
    })?;
    let interface = device
        .claim_interface(0)
        .wait()
        .map_err(|e| Error::DriverUnavailable {
            device: display.clone(),
            hint: format!("无法占用接口 0：{e}。请关闭其他占用 XTW-5 的程序后重试。"),
        })?;
    let ep_out = interface
        .endpoint::<Bulk, Out>(EP_OUT)
        .map_err(|e| Error::Usb(format!("missing bulk OUT endpoint 0x{EP_OUT:02x}: {e}")))?;
    let ep_in = interface
        .endpoint::<Bulk, In>(EP_IN)
        .map_err(|e| Error::Usb(format!("missing bulk IN endpoint 0x{EP_IN:02x}: {e}")))?;

    let mut programmer = Xtw5Programmer::new(interface, ep_out, ep_in, display);
    let firmware = programmer.query_text(CMD_GET_FIRMWARE)?;
    programmer.spi_read_chunk = firmware_spi_read_chunk(&firmware);
    programmer.spi_write_chunk = firmware_spi_write_chunk(&firmware);
    programmer.write_boost_supported = firmware_supports_write_boost(&firmware);
    programmer.read_boost_supported = firmware_supports_read_boost(&firmware);
    programmer.sector_erase_supported = firmware_supports_sector_erase(&firmware);
    programmer.fast_verify_supported = firmware_supports_fast_verify(&firmware);
    programmer.fast_blank_check_supported = firmware_supports_fast_blank_check(&firmware);
    programmer.channel_extensions_supported = firmware_supports_channel_extensions(&firmware);
    programmer.fast_pattern_check_supported = firmware_supports_fast_pattern_check(&firmware);
    programmer.write_status_supported = firmware_supports_write_status(&firmware);
    programmer.raw_spi_supported = firmware_supports_raw_spi(&firmware);
    programmer.raw_spi_large = firmware_supports_raw_spi_large(&firmware);
    programmer.low_spi_speed_supported = firmware_supports_low_spi_speed(&firmware);
    programmer.info.capabilities.spi = programmer.raw_spi_supported;
    if firmware.starts_with("BOOT") {
        return Err(Error::DriverUnavailable {
            device: programmer.info.detail.clone(),
            hint: "XTW-5 当前处于 BOOT 固件升级模式（指示灯熄灭）。请重新上电/拔插 USB，或刷回官方 IAP 固件后再连接。".into(),
        });
    }
    // Detection reports which SPI channel(s) currently see a chip. Probe it
    // once eagerly so channel-aware capability checks know whether commands
    // must include the `.8P` channel extension.
    let _ = programmer.refresh_channel();
    // Boost flags live in firmware RAM and are SPI1-only; start from a known
    // disabled state on every connection (especially on channel 1/SPI2).
    if programmer.write_boost_supported {
        let _ = programmer.set_write_boost_wire(false);
    }
    if programmer.read_boost_supported {
        let _ = programmer.set_read_boost_wire(false);
    }
    programmer.read_boost_active = false;
    let hardware = programmer.query_text(CMD_GET_HARDWARE).unwrap_or_default();
    let serial = programmer.query_text(CMD_GET_SERIAL).unwrap_or_default();
    let model = programmer.query_text(CMD_GET_MODEL).unwrap_or_default();
    let mut detail = format!("{} via WinUSB · 固件 {firmware}", programmer.info.name);
    if !hardware.is_empty() {
        detail.push_str(&format!(" · 硬件 {hardware}"));
    }
    if !model.is_empty() {
        detail.push_str(&format!(" · 型号 {model}"));
    }
    if !serial.is_empty() {
        detail.push_str(&format!(" · 序列号 {serial}"));
    }
    programmer.info.detail = detail;
    Ok(Box::new(programmer))
}

/// Progress phase reported while flashing an XTW-5 `.iap` firmware package.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirmwareFlashPhase {
    Writing,
    Verifying,
    WaitingForDevice,
}

impl FirmwareFlashPhase {
    pub const fn progress_key(self) -> &'static str {
        match self {
            Self::Writing => "writing firmware",
            Self::Verifying => "verifying firmware",
            Self::WaitingForDevice => "waiting for programmer",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FirmwareFlashProgress {
    pub phase: FirmwareFlashPhase,
    pub done: u64,
    pub total: u64,
}

pub(crate) fn md5(data: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];

    let mut a0 = 0x67452301u32;
    let mut b0 = 0xefcdab89u32;
    let mut c0 = 0x98badcfeu32;
    let mut d0 = 0x10325476u32;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    for chunk in msg.as_chunks::<64>().0 {
        let mut m = [0u32; 16];
        for (i, word) in m.iter_mut().enumerate() {
            *word = u32::from_le_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | (!b & d), i),
                16..=31 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            let sum = a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(S[i]));
            a = temp;
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..16].copy_from_slice(&d0.to_le_bytes());
    out
}

struct RawXtw5 {
    _interface: Interface,
    ep_out: Endpoint<Bulk, Out>,
    ep_in: Endpoint<Bulk, In>,
}

impl RawXtw5 {
    fn write_frame(&mut self, cmd: u8, payload: &[u8]) -> Result<()> {
        let frame = encode_frame(cmd, payload)?;
        let mut buf = self.ep_out.allocate(frame.len());
        buf.extend_from_slice(&frame);
        let completion = self.ep_out.transfer_blocking(buf, IO_TIMEOUT);
        match completion.status {
            Ok(()) if completion.actual_len == frame.len() => Ok(()),
            Ok(()) => Err(Error::Usb(format!(
                "USB OUT short transfer: {} of {} bytes",
                completion.actual_len,
                frame.len()
            ))),
            Err(err) => Err(map_transfer_error(err)),
        }
    }

    fn read_frame(&mut self, timeout: Duration) -> Result<Response> {
        let mut bytes = Vec::new();
        loop {
            let mut buf = self.ep_in.allocate(512);
            buf.set_requested_len(512);
            let completion = self.ep_in.transfer_blocking(buf, timeout);
            match completion.status {
                Ok(()) => bytes.extend_from_slice(&completion.buffer[..completion.actual_len]),
                Err(err) => return Err(map_transfer_error(err)),
            }
            if bytes.len() >= 8 {
                let len = (usize::from(bytes[4]) << 8) | usize::from(bytes[5]);
                let total = len + 8;
                if bytes.len() >= total {
                    if bytes[0] != 0x02 {
                        return Err(Error::Protocol(format!(
                            "bad XTW-5 response start byte 0x{:02X}",
                            bytes[0]
                        )));
                    }
                    if bytes[6 + len] != 0 {
                        return Err(Error::Protocol(format!(
                            "invalid XTW-5 response tail: {:02X?}",
                            bytes
                        )));
                    }
                    bytes.truncate(total);
                    return parse_response(&bytes);
                }
            }
            if bytes.len() > 8192 {
                return Err(Error::Protocol("XTW-5 response too large".into()));
            }
        }
    }

    fn command(&mut self, cmd: u8, payload: &[u8], timeout: Duration) -> Result<Response> {
        self.write_frame(cmd, payload)?;
        self.read_frame(timeout)
    }

    /// BOOT commands are synchronous (the ACK is only sent after the frame
    /// has been processed), so no artificial delay is needed between frames.
    /// The official updater sleeps 1 s after every write, which only makes
    /// the update unnecessarily slow.
    fn command_boot(&mut self, cmd: u8, payload: &[u8], timeout: Duration) -> Result<Response> {
        self.command(cmd, payload, timeout)
    }

    fn query_firmware(&mut self) -> Result<String> {
        let response = self.command(CMD_GET_FIRMWARE, &[], IO_TIMEOUT)?;
        Ok(trim_nul(&response.payload))
    }
}

fn raw_open(info: nusb::DeviceInfo) -> Result<RawXtw5> {
    let product = info.product_string().unwrap_or("XTW-5").to_string();
    let display = format!(
        "{product} {:04x}:{:04x}",
        info.vendor_id(),
        info.product_id()
    );
    let device = info.open().wait().map_err(|e| Error::DriverUnavailable {
        device: display.clone(),
        hint: format!(
            "WinUSB 打开失败：{e}。请确认 XTW-5 接口 0 已由 WinUSB 驱动接管，且未被其他程序占用。"
        ),
    })?;
    let interface = device
        .claim_interface(0)
        .wait()
        .map_err(|e| Error::DriverUnavailable {
            device: display.clone(),
            hint: format!("无法占用接口 0：{e}。请关闭其他占用 XTW-5 的程序后重试。"),
        })?;
    let ep_out = interface
        .endpoint::<Bulk, Out>(EP_OUT)
        .map_err(|e| Error::Usb(format!("missing bulk OUT endpoint 0x{EP_OUT:02x}: {e}")))?;
    let ep_in = interface
        .endpoint::<Bulk, In>(EP_IN)
        .map_err(|e| Error::Usb(format!("missing bulk IN endpoint 0x{EP_IN:02x}: {e}")))?;
    Ok(RawXtw5 {
        _interface: interface,
        ep_out,
        ep_in,
    })
}

fn xtw_device_infos() -> Result<Vec<nusb::DeviceInfo>> {
    let devices = nusb::list_devices().wait().map_err(map_nusb)?;
    Ok(devices
        .into_iter()
        .filter(|d| d.vendor_id() == VID_XTW5 && d.product_id() == PID_XTW5)
        .collect())
}

fn try_open_boot() -> Result<Option<RawXtw5>> {
    for prefer_boot_serial in [true, false] {
        for info in xtw_device_infos()? {
            let is_boot_serial = info.serial_number() == Some(BOOT_SERIAL);
            if is_boot_serial != prefer_boot_serial {
                continue;
            }
            let Ok(mut handle) = raw_open(info) else {
                continue;
            };
            if let Ok(firmware) = handle.query_firmware()
                && firmware.starts_with("BOOT")
            {
                return Ok(Some(handle));
            }
        }
    }
    Ok(None)
}

fn try_open_normal() -> Result<Option<RawXtw5>> {
    for info in xtw_device_infos()? {
        if info.serial_number() == Some(BOOT_SERIAL) {
            continue;
        }
        let Ok(mut handle) = raw_open(info) else {
            continue;
        };
        if let Ok(firmware) = handle.query_firmware()
            && !firmware.starts_with("BOOT")
        {
            return Ok(Some(handle));
        }
    }
    Ok(None)
}

fn wait_for_boot_device(timeout: Duration) -> Result<RawXtw5> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(handle) = try_open_boot()? {
            return Ok(handle);
        }
        if Instant::now() >= deadline {
            return Err(Error::Timeout {
                phase: "等待 XTW-5 进入 BOOT 模式",
                timeout_ms: timeout.as_millis() as u64,
            });
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn wait_for_normal_device(timeout: Duration) -> Result<(RawXtw5, String)> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(mut handle) = try_open_normal()?
            && let Ok(firmware) = handle.query_firmware()
            && !firmware.starts_with("BOOT")
        {
            return Ok((handle, firmware));
        }
        if Instant::now() >= deadline {
            return Err(Error::Timeout {
                phase: "等待 XTW-5 重启进入应用固件",
                timeout_ms: timeout.as_millis() as u64,
            });
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Flash an XTW-5 `.iap` firmware package over its raw BOOT protocol.
///
/// Works both from normal firmware (sends 0xF0 to enter BOOT) and when the
/// programmer is already in BOOT mode (e.g. after an interrupted update).
/// On success the programmer is rebooted and the new application firmware
/// version string (from command 0x10) is returned.
pub fn flash_firmware_file(
    path: &Path,
    progress: &mut dyn FnMut(FirmwareFlashProgress),
) -> Result<String> {
    ensure_iap_extension(path)?;
    let container = std::fs::read(path).map_err(|err| {
        Error::Io(std::io::Error::new(
            err.kind(),
            format!("读取固件包 {} 失败: {err}", path.display()),
        ))
    })?;
    let data = extract_iap_payload(&container)?;
    let digest = md5(&data);
    let total_chunks = (data.len() / 1024) as u64;

    progress(FirmwareFlashProgress {
        phase: FirmwareFlashPhase::WaitingForDevice,
        done: 0,
        total: 1,
    });
    let mut boot = match try_open_boot()? {
        Some(handle) => handle,
        None => {
            let mut normal = try_open_normal()?
                .ok_or_else(|| Error::DeviceNotFound("未找到 XTW-5 (1a86:1001) 设备".into()))?;
            let firmware = normal.query_firmware()?;
            if !firmware.starts_with("BOOT") {
                normal.command(CMD_ENTER_BOOT, &[], IO_TIMEOUT)?;
                std::thread::sleep(Duration::from_millis(300));
            }
            drop(normal);
            wait_for_boot_device(Duration::from_secs(15))?
        }
    };
    let boot_firmware = boot.query_firmware()?;
    if !boot_firmware.starts_with("BOOT") {
        return Err(Error::Protocol(format!(
            "XTW-5 未进入 BOOT 模式（固件响应 {boot_firmware:?}）"
        )));
    }

    progress(FirmwareFlashProgress {
        phase: FirmwareFlashPhase::Writing,
        done: 0,
        total: total_chunks,
    });
    for (index, chunk) in data.as_chunks::<1024>().0.iter().enumerate() {
        let offset = (index * 1024) as u32;
        let mut payload = Vec::with_capacity(1030);
        payload.extend_from_slice(&offset.to_be_bytes());
        payload.extend_from_slice(&0x0400u16.to_be_bytes());
        payload.extend_from_slice(chunk);
        let mut last_error = None;
        let mut ok = false;
        for _attempt in 0..5 {
            match boot.command_boot(CMD_BOOT_WRITE, &payload, IO_TIMEOUT) {
                Ok(_) => {
                    ok = true;
                    break;
                }
                Err(err) => {
                    last_error = Some(err);
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        }
        if !ok {
            return Err(Error::Protocol(format!(
                "XTW-5 固件写入失败（偏移 0x{offset:X}）: {}",
                last_error
                    .map(|err| err.to_string())
                    .unwrap_or_else(|| "unknown error".into())
            )));
        }
        progress(FirmwareFlashProgress {
            phase: FirmwareFlashPhase::Writing,
            done: (index + 1) as u64,
            total: total_chunks,
        });
    }

    progress(FirmwareFlashProgress {
        phase: FirmwareFlashPhase::Verifying,
        done: 0,
        total: 1,
    });
    let mut verify = Vec::with_capacity(20);
    verify.extend_from_slice(&(data.len() as u32).to_be_bytes());
    verify.extend_from_slice(&digest);
    let response = boot.command_boot(CMD_BOOT_VERIFY, &verify, Duration::from_secs(15))?;
    if response.kind != 0 {
        return Err(Error::Protocol(format!(
            "XTW-5 固件校验失败（响应类型 0x{:02X}）",
            response.kind
        )));
    }
    progress(FirmwareFlashProgress {
        phase: FirmwareFlashPhase::Verifying,
        done: 1,
        total: 1,
    });

    progress(FirmwareFlashProgress {
        phase: FirmwareFlashPhase::WaitingForDevice,
        done: 0,
        total: 1,
    });
    boot.write_frame(CMD_BOOT_REBOOT, &[])?;
    let _ = boot.read_frame(Duration::from_secs(1));
    std::thread::sleep(Duration::from_millis(200));
    drop(boot);
    let (handle, firmware) = wait_for_normal_device(Duration::from_secs(15))?;
    drop(handle);
    progress(FirmwareFlashProgress {
        phase: FirmwareFlashPhase::WaitingForDevice,
        done: 1,
        total: 1,
    });
    Ok(firmware)
}

fn firmware_spi_read_chunk(firmware: &str) -> usize {
    if firmware.ends_with(".8K")
        || firmware.ends_with(".8N")
        || firmware.ends_with(".8L")
        || firmware.ends_with(".8X")
        || firmware.ends_with(".8P")
        || firmware.ends_with(".8W")
        || firmware.ends_with(".8B")
        || firmware.ends_with(".8S")
        || firmware.ends_with(".8R")
        || firmware.ends_with(".8C")
        || firmware.ends_with(".8D")
    {
        8192
    } else if firmware.ends_with(".6K") {
        6144
    } else {
        4096
    }
}

/// v13+ firmware marked `.8W`/`.8B` repurposes the two 8 KiB read buffers as
/// double-buffered 0x35 write frames during writes. A frame is 20 bytes of
/// fixed overhead plus the payload (`12 + write_data`), so the largest
/// page-aligned write chunk fitting in 8192 bytes is 31 * 256 = 7936 bytes.
fn firmware_spi_write_chunk(firmware: &str) -> usize {
    if firmware.ends_with(".8K")
        || firmware.ends_with(".8N")
        || firmware.ends_with(".8L")
        || firmware.ends_with(".8X")
        || firmware.ends_with(".8P")
        || firmware.ends_with(".8W")
        || firmware.ends_with(".8B")
        || firmware.ends_with(".8S")
        || firmware.ends_with(".8R")
        || firmware.ends_with(".8C")
        || firmware.ends_with(".8D")
    {
        7936
    } else {
        1024
    }
}

/// v14+ firmware implements custom command 0x3B to enable or disable one-step
/// (2x) faster SPI clocking during write page data only.
fn firmware_supports_write_boost(firmware: &str) -> bool {
    firmware.ends_with(".8B")
        || firmware.ends_with(".8N")
        || firmware.ends_with(".8L")
        || firmware.ends_with(".8X")
        || firmware.ends_with(".8S")
        || firmware.ends_with(".8R")
        || firmware.ends_with(".8C")
        || firmware.ends_with(".8K")
        || firmware.ends_with(".8P")
        || firmware.ends_with(".8D")
}

/// v15+ firmware implements custom command 0x3C for 4 KiB/32 KiB/64 KiB
/// sector/block erase while preserving the chip configuration from 0x39.
fn firmware_supports_sector_erase(firmware: &str) -> bool {
    firmware.ends_with(".8S")
        || firmware.ends_with(".8N")
        || firmware.ends_with(".8L")
        || firmware.ends_with(".8X")
        || firmware.ends_with(".8R")
        || firmware.ends_with(".8C")
        || firmware.ends_with(".8K")
        || firmware.ends_with(".8P")
        || firmware.ends_with(".8D")
}

/// v16 `.8R` firmware implements custom command 0x3D to enable/disable
/// one-step (2x) faster SPI1 clocking during the SPI NOR read data phase.
fn firmware_supports_read_boost(firmware: &str) -> bool {
    firmware.ends_with(".8R")
        || firmware.ends_with(".8N")
        || firmware.ends_with(".8L")
        || firmware.ends_with(".8X")
        || firmware.ends_with(".8C")
        || firmware.ends_with(".8K")
        || firmware.ends_with(".8P")
        || firmware.ends_with(".8D")
}

/// v17 `.8C` firmware implements custom command 0x3E for MCU-internal
/// SPI NOR CRC32 verification (only the result returns over USB).
fn firmware_supports_fast_verify(firmware: &str) -> bool {
    firmware.ends_with(".8C")
        || firmware.ends_with(".8K")
        || firmware.ends_with(".8N")
        || firmware.ends_with(".8L")
        || firmware.ends_with(".8X")
        || firmware.ends_with(".8P")
        || firmware.ends_with(".8D")
}

/// v18 `.8K` firmware implements custom command 0x3F for MCU-internal
/// SPI NOR blank checks returning the first non-0xFF byte address.
fn firmware_supports_fast_blank_check(firmware: &str) -> bool {
    firmware.ends_with(".8K")
        || firmware.ends_with(".8N")
        || firmware.ends_with(".8L")
        || firmware.ends_with(".8X")
        || firmware.ends_with(".8P")
        || firmware.ends_with(".8D")
}

/// v19 `.8P` firmware accepts an explicit channel byte in 0x3C/0x3E/0x3F and
/// supports channel 1 (SPI2) on every command including sector erase.
fn firmware_supports_channel_extensions(firmware: &str) -> bool {
    firmware.ends_with(".8P")
        || firmware.ends_with(".8X")
        || firmware.ends_with(".8N")
        || firmware.ends_with(".8L")
        || firmware.ends_with(".8D")
}

/// v19 `.8P` firmware generalizes 0x3F to byte/DWORD patterns and reports
/// chip status-register faults through the operation response.
fn firmware_supports_fast_pattern_check(firmware: &str) -> bool {
    firmware.ends_with(".8P")
        || firmware.ends_with(".8X")
        || firmware.ends_with(".8N")
        || firmware.ends_with(".8L")
        || firmware.ends_with(".8D")
}

/// v19 `.8P` firmware exposes the internal write error latch via command 0x40.
fn firmware_supports_write_status(firmware: &str) -> bool {
    firmware.ends_with(".8P")
        || firmware.ends_with(".8X")
        || firmware.ends_with(".8N")
        || firmware.ends_with(".8L")
        || firmware.ends_with(".8D")
}

/// v20 `.8X` firmware implements custom command 0x41 for raw SPI transfers
/// (used by SPI NOR security-register read/program/erase).
fn firmware_supports_raw_spi(firmware: &str) -> bool {
    firmware.ends_with(".8X")
        || firmware.ends_with(".8N")
        || firmware.ends_with(".8L")
        || firmware.ends_with(".8D")
}

/// v21 `.8N` firmware extends raw SPI command 0x41 with large TX/RX transfers
/// (NAND page main+spare data) prepared through command 0x42.
fn firmware_supports_raw_spi_large(firmware: &str) -> bool {
    firmware.ends_with(".8N") || firmware.ends_with(".8L") || firmware.ends_with(".8D")
}

/// Firmware whose 0x3A handler really takes speed codes 6 and 7 (562.5 kHz
/// and 281.25 kHz). Stock `XTW5F-1.1.3.R0` and custom `.8B`..`.8N` images
/// range-check the code to 1..=5 (dispatcher `0x0800BC26`: `cmp r5,#6`
/// rejects the store and the prescaler update) and the SPI1/SPI2 prescaler
/// switches have no case for 6/7, so the device only echoes the unchanged
/// code. The v22 `.8L` image widens the range check to 1..=7, maps SPI1
/// `BR=code` (6 -> /128 = 562.5 kHz, 7 -> /256 = 281.25 kHz) and SPI2
/// `BR=code-1` (6 -> /64 = 562.5 kHz, 7 -> /128 = 281.25 kHz on APB1) and
/// lifts the init/reconfigure clamps so codes 6/7 persist. Add the marker of
/// any further qualifying build to `LOW_SPEED_MARKERS`.
fn firmware_supports_low_spi_speed(firmware: &str) -> bool {
    const LOW_SPEED_MARKERS: [&str; 2] = ["8L", "8D"];
    firmware
        .rsplit('.')
        .next()
        .is_some_and(|marker| LOW_SPEED_MARKERS.contains(&marker))
}

/// XTW-5 clock steps offered on a programmer whose firmware does (`true`)
/// or does not (`false`) take 0x3A codes 6/7. The supported steps are always
/// a prefix of [`SpiSpeed::ALL`], so a step keeps its `SpiSpeed::ALL` index
/// whether or not the low pair is offered.
fn spi_speed_steps_for(low_speed_supported: bool) -> &'static [SpiSpeed] {
    if low_speed_supported {
        &SpiSpeed::ALL
    } else {
        &SpiSpeed::ALL[..SpiSpeed::XTW5_UNIVERSAL_STEPS]
    }
}

/// 0x3A code to send for `speed`, or an error when the firmware would drop
/// it: rejecting here keeps a firmware that ignores the code from being
/// mistaken for one that applied it (and gives a clearer message than the
/// echo mismatch).
fn spi_speed_code_for(speed: SpiSpeed, low_speed_supported: bool) -> Result<u8> {
    if !spi_speed_steps_for(low_speed_supported).contains(&speed) {
        return Err(Error::Unsupported(format!(
            "当前 XTW-5 固件不接受 {}（0x3A 速率码 {}）：原厂及 .8B~.8N 固件仅支持 1..5，562.5/281.25 kHz 需要 .8L 扩展固件",
            speed.label(),
            speed.code()
        )));
    }
    Ok(speed.code())
}

/// Decode a raw 36 MHz boosted read chunk that has the deterministic one-bit
/// sampling delay. `raw` must contain `decoded_len + 1` bytes: the extra byte
/// supplies the final shifted bit. The supplied 36 MHz stream starts with the
/// idle-high MISO bit followed by the data stream delayed by one bit.
fn decode_read_boost_delayed_chunk(raw: &[u8], decoded_len: usize) -> Result<Vec<u8>> {
    if raw.len() < decoded_len.saturating_add(1) {
        return Err(Error::Protocol(format!(
            "XTW-5 boosted read chunk too short: {} raw bytes for {decoded_len} decoded bytes",
            raw.len()
        )));
    }
    let mut out = Vec::with_capacity(decoded_len);
    for index in 0..decoded_len {
        out.push((raw[index] << 1) | (raw[index + 1] >> 7));
    }
    Ok(out)
}

/// True when `boosted` is exactly the delayed representation of `straight`:
/// every byte is shifted right one bit with the previous byte's LSB carried
/// into bit 7, and byte 0 starts with the idle-high bit.
fn read_boost_is_one_bit_delayed(straight: &[u8], boosted: &[u8]) -> bool {
    straight.len() == boosted.len()
        && straight.iter().enumerate().all(|(index, &byte)| {
            let carry = if index == 0 {
                0x80
            } else {
                (straight[index - 1] & 1) << 7
            };
            boosted[index] == (carry | (byte >> 1))
        })
}

struct Xtw5Programmer {
    info: ProgrammerInfo,
    interface: Interface,
    ep_out: Endpoint<Bulk, Out>,
    ep_in: Endpoint<Bulk, In>,
    started: Instant,
    stats: BusStats,
    configured: Option<Xtw5ChipParams>,
    spi_read_chunk: usize,
    spi_write_chunk: usize,
    write_boost_supported: bool,
    read_boost_supported: bool,
    sector_erase_supported: bool,
    fast_verify_supported: bool,
    fast_blank_check_supported: bool,
    channel_extensions_supported: bool,
    fast_pattern_check_supported: bool,
    write_status_supported: bool,
    raw_spi_supported: bool,
    raw_spi_large: bool,
    /// Connected firmware takes 0x3A speed codes 6/7 (562.5/281.25 kHz).
    low_spi_speed_supported: bool,
    spi_channel_setting: SpiChannelSetting,
    spi_channel: Option<u8>,
    available_channels: Vec<u8>,
    spi_speed: SpiSpeed,
    vcc_override: Option<SpiVcc>,
    read_boost_active: bool,
    read_boost_lag: Option<bool>,
    read_boost_chip: Option<String>,
    configured_params: Option<Xtw5ChipParams>,
}

impl Xtw5Programmer {
    fn new(
        interface: Interface,
        ep_out: Endpoint<Bulk, Out>,
        ep_in: Endpoint<Bulk, In>,
        display: String,
    ) -> Self {
        Self {
            info: ProgrammerInfo {
                id: "xtw5".into(),
                name: "XTW-5".into(),
                detail: format!("{display} via WinUSB"),
                capabilities: ProgrammerCapabilities::XTW5,
            },
            interface,
            ep_out,
            ep_in,
            started: Instant::now(),
            stats: BusStats::default(),
            configured: None,
            spi_read_chunk: 4096,
            spi_write_chunk: 1024,
            write_boost_supported: false,
            read_boost_supported: false,
            sector_erase_supported: false,
            fast_verify_supported: false,
            fast_blank_check_supported: false,
            channel_extensions_supported: false,
            fast_pattern_check_supported: false,
            write_status_supported: false,
            raw_spi_supported: false,
            raw_spi_large: false,
            low_spi_speed_supported: false,
            spi_channel_setting: SpiChannelSetting::Auto,
            spi_channel: None,
            available_channels: Vec::new(),
            spi_speed: SpiSpeed::Mhz18,
            vcc_override: None,
            read_boost_active: false,
            read_boost_lag: None,
            read_boost_chip: None,
            configured_params: None,
        }
    }

    fn cancel_and_drain(&mut self) {
        self.ep_in.cancel_all();
        while self.ep_in.pending() > 0 {
            if self
                .ep_in
                .wait_next_complete(Duration::from_millis(200))
                .is_none()
            {
                break;
            }
        }
        self.ep_out.cancel_all();
        while self.ep_out.pending() > 0 {
            if self
                .ep_out
                .wait_next_complete(Duration::from_millis(200))
                .is_none()
            {
                break;
            }
        }
    }

    fn update_channel_from_detect_payload(&mut self, payload: &[u8]) -> Option<u8> {
        if let Some(flags) = parse_detect_channel_flags(payload) {
            let mut available = Vec::new();
            if flags[0] {
                available.push(0);
            }
            if flags[1] {
                available.push(1);
            }
            let previous = self.spi_channel;
            self.spi_channel =
                resolve_active_channel(self.spi_channel_setting, previous, &available);
            self.available_channels = available;
        }
        self.spi_channel
    }

    fn refresh_channel(&mut self) -> Result<Option<u8>> {
        let response = self.command(CMD_DETECT_ID, &[])?;
        if response.payload.is_empty() {
            // 0x31 returns a generic ACK when no chip is seen on either
            // channel; drop any previously cached channel detection state.
            self.spi_channel = None;
            self.available_channels.clear();
            return Ok(None);
        }
        let channel = self.update_channel_from_detect_payload(&response.payload);
        if channel.is_none() {
            self.spi_channel = None;
        }
        Ok(channel)
    }

    fn active_channel(&self) -> u8 {
        match self.spi_channel_setting {
            SpiChannelSetting::Fixed(channel) => channel,
            SpiChannelSetting::Auto => self.spi_channel.unwrap_or(0),
        }
    }

    fn query_channel_presence(
        &mut self,
        chip: Option<&ChipSpec>,
    ) -> Result<Option<SpiChannelState>> {
        let chip_type = match chip.map(|chip| &chip.geometry) {
            Some(ChipGeometry::I2cEeprom { .. }) => 2,
            Some(ChipGeometry::SpiEeprom25 { .. }) => 3,
            Some(ChipGeometry::SpiEeprom95 { .. }) => 6,
            _ => 1,
        };
        let response = self.command(CMD_CHANNEL_PRESENCE, &[chip_type])?;
        if response.kind == 0 && response.payload.is_empty() {
            return Ok(None);
        }
        if response.payload.len() != 2 {
            return Err(Error::Protocol(format!(
                "XTW-5 channel presence query returned {} payload bytes, expected 2",
                response.payload.len()
            )));
        }
        let flags = [response.payload[0] == 0x00, response.payload[1] == 0x00];
        let mut available = Vec::new();
        if flags[0] {
            available.push(0);
        }
        if flags[1] {
            available.push(1);
        }
        let previous = self.spi_channel;
        self.spi_channel = resolve_active_channel(self.spi_channel_setting, previous, &available);
        self.available_channels = available;
        Ok(Some(self.spi_channel_state_inner()))
    }

    fn ensure_channel(&mut self) -> Result<u8> {
        if matches!(self.spi_channel_setting, SpiChannelSetting::Fixed(_)) {
            return Ok(self.active_channel());
        }
        if let Some(channel) = self.spi_channel {
            return Ok(channel);
        }
        match self.refresh_channel()? {
            Some(channel) => Ok(channel),
            None => Ok(0),
        }
    }

    fn spi_channel_state_inner(&self) -> SpiChannelState {
        let active = self.active_channel();
        SpiChannelState {
            setting: self.spi_channel_setting,
            active,
            available: [
                self.available_channels.contains(&0),
                self.available_channels.contains(&1),
            ],
            boost_capable: active == 0,
        }
    }

    fn set_spi_channel_impl(&mut self, setting: SpiChannelSetting) -> Result<()> {
        if let SpiChannelSetting::Fixed(channel) = setting
            && channel > 1
        {
            return Err(Error::InvalidArgument(format!(
                "XTW-5 SPI 通道 {channel} 无效（仅支持 0/1）"
            )));
        }
        self.spi_channel_setting = setting;
        match setting {
            SpiChannelSetting::Fixed(channel) => {
                self.spi_channel = Some(channel);
            }
            SpiChannelSetting::Auto => {
                if self.available_channels.is_empty() {
                    let _ = self.refresh_channel()?;
                } else {
                    self.spi_channel = resolve_active_channel(
                        SpiChannelSetting::Auto,
                        self.spi_channel,
                        &self.available_channels,
                    );
                }
            }
        }
        self.read_boost_lag = None;
        // Read/write clock boost only affects SPI1 (channel 0). When the
        // active channel is SPI2, clear the firmware flags and host state so
        // the UI cannot report an ineffective boost as active.
        if self.active_channel() != 0 {
            if self.write_boost_supported {
                let _ = self.set_write_boost_wire(false);
            }
            if self.read_boost_supported {
                let _ = self.set_read_boost_wire(false);
            }
            self.read_boost_active = false;
        }
        Ok(())
    }

    fn clear_write_status(&mut self) -> Result<()> {
        let response = self.command(CMD_WRITE_STATUS, &[1])?;
        parse_write_status_response(&response)?;
        Ok(())
    }

    fn query_write_status(&mut self) -> Result<Xtw5WriteStatus> {
        let response = self.command(CMD_WRITE_STATUS, &[0])?;
        parse_write_status_response(&response)
    }

    fn write_error_from_status(status: Xtw5WriteStatus) -> Error {
        let description = match status.error {
            0xE1 | 0xE2 | 0x05 => "芯片状态寄存器读取异常（SR1=0xFF，芯片未响应或通道/供电异常）",
            0x02 => "等待芯片写完成超时（WIP 未清零）",
            0x03 => "写入前芯片仍处于忙状态",
            _ => "固件报告芯片写入错误",
        };
        Error::Protocol(format!(
            "XTW-5 {description}（固件错误码 0x{:02X}，最后状态寄存器 SR1=0x{:02X}）",
            status.error, status.error_src_reg
        ))
    }

    fn wait_write_complete(&mut self, cancel: &CancelToken, total_len: u64) -> Result<()> {
        let timeout_ms = 30_000u64.saturating_add(total_len / 20);
        let timeout = Duration::from_millis(timeout_ms);
        let started = Instant::now();
        loop {
            cancel.check()?;
            let status = self.query_write_status()?;
            if !status.busy {
                if status.error == 0 {
                    return Ok(());
                }
                return Err(Self::write_error_from_status(status));
            }
            if started.elapsed() >= timeout {
                return Err(Error::Timeout {
                    phase: "XTW-5 write completion",
                    timeout_ms,
                });
            }
            let elapsed = started.elapsed();
            let delay_ms = if elapsed < Duration::from_millis(10) {
                1
            } else if elapsed < Duration::from_millis(60) {
                5
            } else {
                25
            };
            self.delay(Duration::from_millis(delay_ms));
        }
    }

    fn prepare_raw_command_buffer(&mut self, wide: bool) -> Result<()> {
        let response = self.command(CMD_RAW_PREPARE, &[u8::from(wide)])?;
        if response.kind != CMD_RAW_PREPARE || !response.payload.is_empty() {
            return Err(Error::Protocol(format!(
                "XTW-5 准备原始 SPI 命令缓冲区失败（响应类型 0x{:02X}，{} 字节）",
                response.kind,
                response.payload.len()
            )));
        }
        Ok(())
    }

    fn write_frame(&mut self, cmd: u8, payload: &[u8]) -> Result<()> {
        let frame = encode_frame(cmd, payload)?;
        let mut buf = self.ep_out.allocate(frame.len());
        buf.extend_from_slice(&frame);
        let completion = self.ep_out.transfer_blocking(buf, IO_TIMEOUT);
        self.stats.usb_transfers += 1;
        match completion.status {
            Ok(()) if completion.actual_len == frame.len() => {
                self.stats.bytes_out += frame.len() as u64;
                Ok(())
            }
            Ok(()) => {
                self.cancel_and_drain();
                Err(Error::Usb(format!(
                    "USB OUT short transfer: {} of {} bytes",
                    completion.actual_len,
                    frame.len()
                )))
            }
            Err(err) => {
                self.cancel_and_drain();
                Err(map_transfer_error(err))
            }
        }
    }

    fn read_bytes(&mut self, len: usize, timeout: Duration) -> Result<Vec<u8>> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let mut buf = self.ep_in.allocate(len);
        buf.set_requested_len(len);
        let completion = self.ep_in.transfer_blocking(buf, timeout);
        self.stats.usb_transfers += 1;
        match completion.status {
            Ok(()) => {
                self.stats.bytes_in += completion.actual_len as u64;
                Ok(completion.buffer[..completion.actual_len].to_vec())
            }
            Err(err) => {
                self.cancel_and_drain();
                Err(map_transfer_error(err))
            }
        }
    }

    fn read_response(&mut self, timeout: Duration) -> Result<Response> {
        let mut bytes = self.read_bytes(512, timeout)?;
        while bytes.len() < 8 {
            let chunk = self.read_bytes(512 - bytes.len(), timeout)?;
            if chunk.is_empty() {
                return Err(Error::Protocol("short XTW-5 response".into()));
            }
            bytes.extend_from_slice(&chunk);
        }
        let payload_len = (usize::from(bytes[4]) << 8) | usize::from(bytes[5]);
        let total = payload_len + 8;
        if total > 8192 {
            return Err(Error::Protocol(format!(
                "XTW-5 response too large: {payload_len} payload bytes"
            )));
        }
        while bytes.len() < total {
            let chunk = self.read_bytes(total - bytes.len(), timeout)?;
            if chunk.is_empty() {
                return Err(Error::Protocol(format!(
                    "truncated XTW-5 response: {} of {total} bytes",
                    bytes.len()
                )));
            }
            bytes.extend_from_slice(&chunk);
        }
        bytes.truncate(total);
        parse_response(&bytes)
    }

    fn command_with_timeout(
        &mut self,
        cmd: u8,
        payload: &[u8],
        timeout: Duration,
    ) -> Result<Response> {
        self.write_frame(cmd, payload)?;
        let response = self.read_response(timeout)?;
        validate_command_response(cmd, &response)?;
        self.stats.transactions += 1;
        Ok(response)
    }

    fn command(&mut self, cmd: u8, payload: &[u8]) -> Result<Response> {
        self.command_with_timeout(cmd, payload, IO_TIMEOUT)
    }

    fn control(&mut self, value: u16) -> Result<()> {
        let response = self.command(CMD_FLOW_CONTROL, &value.to_be_bytes())?;
        if !response.payload.is_empty() {
            return Err(Error::Protocol(format!(
                "XTW-5 flow control {value} returned {} unexpected payload bytes",
                response.payload.len()
            )));
        }
        Ok(())
    }

    fn spin_us(&mut self, micros: u64) {
        let deadline = Instant::now() + Duration::from_micros(micros);
        while Instant::now() < deadline {
            std::hint::spin_loop();
        }
        self.stats.delay_us += micros;
    }

    fn finish_flow<T>(&mut self, result: Result<T>) -> Result<T> {
        match result {
            Ok(value) => {
                self.control(0)?;
                Ok(value)
            }
            Err(err) => {
                if !matches!(err, Error::Usb(_)) {
                    let _ = self.control(3);
                }
                Err(err)
            }
        }
    }

    fn query_text(&mut self, cmd: u8) -> Result<String> {
        let response = self.command(cmd, &[])?;
        Ok(trim_nul(&response.payload))
    }

    fn set_spi_speed(&mut self, speed: SpiSpeed) -> Result<()> {
        let response =
            self.command(CMD_SET_SPI_SPEED, &[speed.code()])
                .map_err(|err| match err {
                    Error::Usb(message)
                        if message.to_ascii_lowercase().contains("timedout")
                            || message.to_ascii_lowercase().contains("timeout")
                            || message.to_ascii_lowercase().contains("cancel") =>
                    {
                        Error::Protocol(format!(
                            "XTW-5 未响应 SPI 速率命令 0x3A（{}）；当前固件可能不支持 SPI 调速",
                            speed.label()
                        ))
                    }
                    other => other,
                })?;
        validate_spi_speed_response(speed, &response)?;
        self.spi_speed = speed;
        // The sampling alignment depends on the selected base clock (and thus
        // on the boosted data-phase clock); re-probe on the next read.
        self.read_boost_lag = None;
        Ok(())
    }

    fn set_write_boost_wire(&mut self, enabled: bool) -> Result<()> {
        let response = self.command(CMD_SET_WRITE_BOOST, &[u8::from(enabled)])?;
        if !response.payload.is_empty() {
            return Err(Error::Protocol(format!(
                "XTW-5 write boost returned {} unexpected payload bytes",
                response.payload.len()
            )));
        }
        Ok(())
    }

    fn set_write_boost(&mut self, enabled: bool) -> Result<()> {
        if !self.write_boost_supported {
            return Err(Error::Unsupported(
                "当前 XTW-5 固件不支持写入翻倍（需要带 .8B/.8S/.8R/.8C/.8K/.8P 标记的 v14+ 固件）"
                    .into(),
            ));
        }
        if enabled && self.active_channel() != 0 {
            return Err(Error::Unsupported(format!(
                "当前为 XTW-5 {}，SPI2 最高固定 18 MHz，不支持写入翻倍（仅通道 0/SPI1 支持）",
                spi_channel_label(self.active_channel())
            )));
        }
        self.set_write_boost_wire(enabled)?;
        Ok(())
    }

    fn set_read_boost_wire(&mut self, enabled: bool) -> Result<()> {
        let response = self.command(CMD_SET_READ_BOOST, &[u8::from(enabled)])?;
        if !response.payload.is_empty() {
            return Err(Error::Protocol(format!(
                "XTW-5 read boost returned {} unexpected payload bytes",
                response.payload.len()
            )));
        }
        Ok(())
    }

    fn set_read_boost(&mut self, enabled: bool) -> Result<()> {
        if !self.read_boost_supported {
            return Err(Error::Unsupported(
                "当前 XTW-5 固件不支持读取翻倍（需要带 .8R/.8C/.8K/.8P 标记的 v16+ 固件）".into(),
            ));
        }
        if enabled && self.active_channel() != 0 {
            return Err(Error::Unsupported(format!(
                "当前为 XTW-5 {}，SPI2 最高固定 18 MHz，不支持读取翻倍（仅通道 0/SPI1 支持）",
                spi_channel_label(self.active_channel())
            )));
        }
        self.set_read_boost_wire(enabled)?;
        self.read_boost_active = enabled;
        self.read_boost_lag = None;
        Ok(())
    }

    /// Verify a SPI NOR range by having the XTW-5 MCU read the flash and
    /// compute CRC-32 internally (command 0x3E). Only 5-byte status/state
    /// responses cross USB, so the read is not limited by USB full-speed
    /// bandwidth. The range is split into 256 KiB commands to report progress
    /// and to keep each host transaction well below the USB timeout; the raw
    /// CRC accumulator is carried between commands.
    fn fast_verify_crc32(
        &mut self,
        chip: &ChipSpec,
        range: ByteRange,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<u32> {
        if !self.fast_verify_supported {
            return Err(Error::Unsupported(
                "当前 XTW-5 固件不支持固件内快速校验（需要带 .8C/.8K/.8P 标记的 v17+ 固件）".into(),
            ));
        }
        if !matches!(chip.geometry, ChipGeometry::SpiNor { .. }) {
            return Err(Error::Unsupported(format!(
                "{}: 固件内快速校验仅支持 SPI NOR 芯片",
                chip.name
            )));
        }
        if range.len == 0 {
            return Ok(0);
        }
        // Force 0x39 so the chip parameters are active and the firmware
        // command/response buffers are in their normal single-buffer state.
        self.configured = None;
        let params = self.configure(chip)?;
        if params.family != FAMILY_SPI_NOR {
            return Err(Error::Unsupported(format!(
                "{}: 固件内快速校验仅支持 SPI NOR 芯片",
                chip.name
            )));
        }
        let channel = self.ensure_channel()?;
        if !self.channel_extensions_supported && channel != 0 {
            return Err(Error::Unsupported(
                "XTW-5 旧固件只对通道 0（SPI1）支持固件内快速校验；通道 1（SPI2）需要带 .8P 标记的 v19+ 固件".into(),
            ));
        }
        let (start, _end) = Self::check_u32_range(range)?;
        let total = range.len;
        let mut done = 0u64;
        let mut state = 0xFFFF_FFFFu32;
        progress(Progress::new(Phase::Verifying, 0, total));
        while done < total {
            cancel.checkpoint()?;
            let chunk = (total - done).min(FAST_INTERNAL_HOST_CHUNK);
            let chunk_len = u32::try_from(chunk)
                .map_err(|_| Error::InvalidArgument("XTW-5 fast verify chunk overflows".into()))?;
            let addr = u32::try_from(done)
                .ok()
                .and_then(|offset| start.checked_add(offset))
                .ok_or_else(|| {
                    Error::InvalidArgument("XTW-5 fast verify address overflows".into())
                })?;
            let payload = if self.channel_extensions_supported {
                encode_fast_verify_payload_ext(addr, chunk_len, state, channel).to_vec()
            } else {
                encode_fast_verify_payload(addr, chunk_len, state).to_vec()
            };
            let response =
                self.command_with_timeout(CMD_FAST_VERIFY, &payload, FAST_INTERNAL_TIMEOUT)?;
            state = parse_fast_verify_response(&response)?;
            done += chunk;
            progress(Progress::new(Phase::Verifying, done, total));
        }
        Ok(state ^ 0xFFFF_FFFF)
    }

    /// Check a SPI NOR range for all-0xFF data inside the XTW-5 MCU
    /// (command 0x3F). The firmware scans directly and early-exits on the
    /// first non-0xFF byte, returning its absolute chip address; only the
    /// 5-byte status/address response crosses USB. Ranges are split into
    /// 256 KiB host commands for progress, cancellation and a bounded timeout.
    fn fast_blank_check(
        &mut self,
        chip: &ChipSpec,
        range: ByteRange,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<FastBlankCheckResult> {
        if !self.fast_blank_check_supported {
            return Err(Error::Unsupported(
                "当前 XTW-5 固件不支持固件内查空（需要带 .8K/.8P 标记的 v18+ 固件）".into(),
            ));
        }
        if !matches!(chip.geometry, ChipGeometry::SpiNor { .. }) {
            return Err(Error::Unsupported(format!(
                "{}: 固件内查空仅支持 SPI NOR 芯片",
                chip.name
            )));
        }
        if range.len == 0 {
            return Ok(FastBlankCheckResult {
                blank: true,
                first_non_ff: None,
            });
        }
        // Force 0x39 so the chip parameters are active and the firmware
        // command/response buffers are in their normal single-buffer state.
        self.configured = None;
        let params = self.configure(chip)?;
        if params.family != FAMILY_SPI_NOR {
            return Err(Error::Unsupported(format!(
                "{}: 固件内查空仅支持 SPI NOR 芯片",
                chip.name
            )));
        }
        let channel = self.ensure_channel()?;
        if !self.channel_extensions_supported && channel != 0 {
            return Err(Error::Unsupported(
                "XTW-5 旧固件只对通道 0（SPI1）支持固件内查空；通道 1（SPI2）需要带 .8P 标记的 v19+ 固件".into(),
            ));
        }
        let (start, _end) = Self::check_u32_range(range)?;
        let total = range.len;
        let mut done = 0u64;
        progress(Progress::new(Phase::BlankChecking, 0, total));
        while done < total {
            cancel.checkpoint()?;
            let chunk = (total - done).min(FAST_INTERNAL_HOST_CHUNK);
            let chunk_len = u32::try_from(chunk)
                .map_err(|_| Error::InvalidArgument("XTW-5 blank check chunk overflows".into()))?;
            let addr = u32::try_from(done)
                .ok()
                .and_then(|offset| start.checked_add(offset))
                .ok_or_else(|| {
                    Error::InvalidArgument("XTW-5 blank check address overflows".into())
                })?;
            let payload = if self.channel_extensions_supported {
                encode_pattern_check_payload(addr, chunk_len, MemoryPattern::Byte(0xFF), channel)
                    .to_vec()
            } else {
                encode_fast_blank_check_payload(addr, chunk_len).to_vec()
            };
            let response =
                self.command_with_timeout(CMD_FAST_BLANK_CHECK, &payload, FAST_INTERNAL_TIMEOUT)?;
            let result = parse_fast_blank_check_response(&response)?;
            if !result.blank {
                let address = result.first_non_ff.ok_or_else(|| {
                    Error::Protocol(
                        "XTW-5 fast blank check reported non-blank without an address".into(),
                    )
                })?;
                let chunk_end = u64::from(addr) + u64::from(chunk_len);
                if address < u64::from(addr) || address >= chunk_end {
                    return Err(Error::Protocol(format!(
                        "XTW-5 fast blank check returned address 0x{address:X} outside chunk 0x{addr:X}..0x{chunk_end:X}"
                    )));
                }
                return Ok(result);
            }
            done += chunk;
            progress(Progress::new(Phase::BlankChecking, done, total));
        }
        Ok(FastBlankCheckResult {
            blank: true,
            first_non_ff: None,
        })
    }

    /// Check a SPI NOR range for a repeated byte or little-endian DWORD
    /// pattern inside the XTW-5 MCU (command 0x3F, v19 `.8P` extended payload).
    /// The firmware keeps the active read-boost setting for all-FF patterns
    /// (shift-invariant) and clears/restores it internally for other patterns.
    fn fast_pattern_check(
        &mut self,
        chip: &ChipSpec,
        range: ByteRange,
        pattern: MemoryPattern,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<MemoryPatternCheckResult> {
        if !self.fast_pattern_check_supported {
            return Err(Error::Unsupported(
                "当前 XTW-5 固件不支持固件内图案检查（需要带 .8P 标记的 v19+ 固件）".into(),
            ));
        }
        if !matches!(chip.geometry, ChipGeometry::SpiNor { .. }) {
            return Err(Error::Unsupported(format!(
                "{}: 固件内图案检查仅支持 SPI NOR 芯片",
                chip.name
            )));
        }
        if !pattern.accepts_len(range.len) {
            return Err(Error::InvalidArgument(
                "XTW-5 DWORD 图案检查范围长度必须是 4 的倍数".into(),
            ));
        }
        if range.len == 0 {
            return Ok(MemoryPatternCheckResult {
                matched: true,
                first_mismatch: None,
            });
        }
        self.configured = None;
        let params = self.configure(chip)?;
        if params.family != FAMILY_SPI_NOR {
            return Err(Error::Unsupported(format!(
                "{}: 固件内图案检查仅支持 SPI NOR 芯片",
                chip.name
            )));
        }
        let channel = self.ensure_channel()?;
        let (start, _end) = Self::check_u32_range(range)?;
        let total = range.len;
        let mut done = 0u64;
        progress(Progress::new(Phase::BlankChecking, 0, total));
        while done < total {
            cancel.checkpoint()?;
            let chunk = (total - done).min(FAST_INTERNAL_HOST_CHUNK);
            let chunk_len = u32::try_from(chunk).map_err(|_| {
                Error::InvalidArgument("XTW-5 pattern check chunk overflows".into())
            })?;
            let addr = u32::try_from(done)
                .ok()
                .and_then(|offset| start.checked_add(offset))
                .ok_or_else(|| {
                    Error::InvalidArgument("XTW-5 pattern check address overflows".into())
                })?;
            let payload = encode_pattern_check_payload(addr, chunk_len, pattern, channel);
            let response =
                self.command_with_timeout(CMD_FAST_BLANK_CHECK, &payload, FAST_INTERNAL_TIMEOUT)?;
            let result = parse_fast_blank_check_response(&response)?;
            if !result.blank {
                let address = result.first_non_ff.ok_or_else(|| {
                    Error::Protocol(
                        "XTW-5 fast pattern check reported mismatch without an address".into(),
                    )
                })?;
                let chunk_end = u64::from(addr) + u64::from(chunk_len);
                if address < u64::from(addr) || address >= chunk_end {
                    return Err(Error::Protocol(format!(
                        "XTW-5 fast pattern check returned address 0x{address:X} outside chunk 0x{addr:X}..0x{chunk_end:X}"
                    )));
                }
                return Ok(MemoryPatternCheckResult {
                    matched: false,
                    first_mismatch: Some(address),
                });
            }
            done += chunk;
            progress(Progress::new(Phase::BlankChecking, done, total));
        }
        Ok(MemoryPatternCheckResult {
            matched: true,
            first_mismatch: None,
        })
    }

    /// Probe the eight equal chip partitions for non-FF reference blocks at
    /// the safe 1.125 MHz baseline, then test candidate SPI clocks
    /// fastest-first and stop at the first rate that passes a sustained read
    /// check. After 18 MHz passes, optionally validate 18 MHz + read boost
    /// (36 MHz read data phase) with host compensation.
    fn train_spi_speed_inner(
        &mut self,
        chip: &ChipSpec,
        cancel: &CancelToken,
        log: &mut dyn FnMut(String),
    ) -> Result<SpiTrainingResult> {
        if !matches!(chip.geometry, ChipGeometry::SpiNor { .. }) {
            return Err(Error::Unsupported(format!(
                "{}: SPI 自动训练仅支持 SPI NOR 芯片",
                chip.name
            )));
        }
        if chip.size_bytes == 0 {
            return Err(Error::Unsupported(format!(
                "{}: 芯片容量为 0，无法建立训练参考段",
                chip.name
            )));
        }
        // Reset the configure state so the firmware command/response buffers
        // are in the normal single-buffer state before the baseline scan.
        self.configured = None;
        self.configure(chip)?;
        let active_channel = self.active_channel();
        let boost_capable = active_channel == 0;
        let baseline = SpiSpeed::Mhz1_125;
        self.set_spi_speed(baseline)?;
        let reference_len = HOST_TRAINING_BLOCK_LEN.min(chip.size_bytes);
        log(format!(
            "SPI 自动训练: 基准 {}，在芯片 8 个等分分区查找 {} 字节非 FF 参考段",
            baseline.label(),
            reference_len
        ));

        let references =
            collect_training_references(chip.size_bytes, reference_len, cancel, |offset| {
                self.read_range_raw(
                    chip,
                    ByteRange::new(offset, reference_len),
                    cancel,
                    &mut |_| {},
                )
            })?;
        let Some(primary) = references.first() else {
            return Err(Error::Protocol(
                "SPI 自动训练失败：芯片 8 个等分分区内未找到非 FF 参考段".into(),
            ));
        };
        let reference_offset = primary.offset;
        let confirm = self.read_range_raw(
            chip,
            ByteRange::new(reference_offset, reference_len),
            cancel,
            &mut |_| {},
        )?;
        if confirm.as_slice() != primary.data.as_slice() {
            return Err(Error::Protocol(format!(
                "SPI 自动训练失败：{} 基准重复读取不一致",
                baseline.label()
            )));
        }
        let reference_crc32 = omniprog_core::crc32(&primary.data);
        log(format!(
            "SPI 自动训练: 参考段 0x{:X} - 0x{:X}，CRC32=0x{:08X}",
            reference_offset,
            reference_offset + reference_len,
            reference_crc32
        ));

        let mut best_speed = baseline;
        let mut attempts = Vec::new();
        // Test fastest-first and stop at the first passing rate so lower
        // clocks do not consume training time.
        for speed in SPI_TRAINING_CANDIDATES.iter().rev().copied() {
            cancel.checkpoint()?;
            let mut matched_reads = 0u32;
            let mut total_reads = 0u32;
            let mut failure: Option<String> = None;
            if let Err(err) = self.set_spi_speed(speed) {
                failure = Some(format!("切换速率失败: {err}"));
            } else {
                let started = self.now();
                loop {
                    cancel.checkpoint()?;
                    total_reads += 1;
                    let reference = &references[(total_reads as usize - 1) % references.len()];
                    let range = ByteRange::new(reference.offset, reference_len);
                    match self.read_range_raw(chip, range, cancel, &mut |_| {}) {
                        Ok(data) if data == reference.data => matched_reads += 1,
                        Ok(_) => {
                            failure = Some(format!(
                                "第 {total_reads} 次读回与 {} 基准不一致（参考段 0x{:X}）",
                                baseline.label(),
                                reference.offset
                            ));
                            break;
                        }
                        Err(err) => {
                            failure = Some(format!("第 {total_reads} 次读取失败: {err}"));
                            break;
                        }
                    }
                    if training_probe_done(self, started, matched_reads, total_reads) {
                        break;
                    }
                }
            }
            let passed = failure.is_none() && matched_reads >= HOST_TRAINING_REPEATS;
            if passed {
                best_speed = speed;
                log(format!(
                    "SPI 训练 {}: 通过（{matched_reads}/{total_reads} 次读回一致）",
                    speed.label()
                ));
            } else if let Some(ref error) = failure {
                log(format!(
                    "SPI 训练 {}: 失败（{error}），继续测试下一档",
                    speed.label()
                ));
            }
            attempts.push(SpiTrainingAttempt {
                speed,
                read_boost: false,
                passed,
                matched_reads,
                total_reads,
                error: failure,
            });
            if passed {
                break;
            }
        }

        // The highest optional mode is 18 MHz base + read boost, i.e. a
        // 36 MHz read data phase. Test it only when 18 MHz itself passed:
        // read one extra raw byte per reference block so the host can
        // recognize either straight or deterministic 1-bit-delayed 36 MHz
        // data and compare the decoded result with the 1.125 MHz reference.
        let mut best_read_boost = false;
        if best_speed == SpiSpeed::Mhz18 {
            if !boost_capable {
                log(format!(
                    "SPI 训练 36 MHz（18 MHz + 读取翻倍）: 跳过（当前为 XTW-5 {}，SPI2 固定最高 18 MHz，读取翻倍仅作用于通道 0/SPI1）",
                    spi_channel_label(active_channel)
                ));
            } else if !self.read_boost_supported {
                log("SPI 训练 36 MHz（18 MHz + 读取翻倍）: 跳过（当前固件不支持读取翻倍）".into());
            } else {
                let boost_references: Vec<&TrainingReference> = references
                    .iter()
                    .filter(|reference| {
                        reference
                            .offset
                            .saturating_add(reference_len)
                            .saturating_add(1)
                            <= chip.size_bytes
                    })
                    .collect();
                if boost_references.is_empty() {
                    log(
                        "SPI 训练 36 MHz（18 MHz + 读取翻倍）: 跳过（参考段末尾没有额外 1 字节）"
                            .into(),
                    );
                } else {
                    cancel.checkpoint()?;
                    let mut matched_reads = 0u32;
                    let mut total_reads = 0u32;
                    let mut failure: Option<String> = None;
                    if let Err(err) = self.set_read_boost_wire(true) {
                        failure = Some(format!("开启读取翻倍失败: {err}"));
                    } else {
                        let started = self.now();
                        loop {
                            cancel.checkpoint()?;
                            total_reads += 1;
                            let reference = boost_references
                                [(total_reads as usize - 1) % boost_references.len()];
                            let raw_range = ByteRange::new(reference.offset, reference_len + 1);
                            match self.read_range_raw(chip, raw_range, cancel, &mut |_| {}) {
                                Ok(raw) if raw.len() > reference_len as usize => {
                                    let take = reference_len as usize;
                                    let straight = raw[..take] == reference.data[..];
                                    let delayed = !straight
                                        && decode_read_boost_delayed_chunk(&raw[..take + 1], take)
                                            .map(|decoded| decoded == reference.data)
                                            .unwrap_or(false);
                                    if straight || delayed {
                                        matched_reads += 1;
                                    } else {
                                        failure = Some(format!(
                                            "第 {total_reads} 次 36 MHz 读回与 {} 基准不一致（参考段 0x{:X}）",
                                            baseline.label(),
                                            reference.offset
                                        ));
                                        break;
                                    }
                                }
                                Ok(raw) => {
                                    failure = Some(format!(
                                        "第 {total_reads} 次 36 MHz 读回长度 {} 不足 {}",
                                        raw.len(),
                                        reference_len + 1
                                    ));
                                    break;
                                }
                                Err(err) => {
                                    failure =
                                        Some(format!("第 {total_reads} 次 36 MHz 读取失败: {err}"));
                                    break;
                                }
                            }
                            if training_probe_done(self, started, matched_reads, total_reads) {
                                break;
                            }
                        }
                    }
                    let passed = failure.is_none() && matched_reads >= HOST_TRAINING_REPEATS;
                    if passed {
                        best_read_boost = true;
                        log(format!(
                            "SPI 训练 36 MHz（18 MHz + 读取翻倍）: 通过（{matched_reads}/{total_reads} 次读回一致，主机补偿有效）"
                        ));
                    } else if let Some(ref error) = failure {
                        log(format!(
                            "SPI 训练 36 MHz（18 MHz + 读取翻倍）: 失败（{error}），使用 18 MHz 基础挡位"
                        ));
                    }
                    attempts.push(SpiTrainingAttempt {
                        speed: SpiSpeed::Mhz18,
                        read_boost: true,
                        passed,
                        matched_reads,
                        total_reads,
                        error: failure,
                    });
                }
            }
        } else {
            log("SPI 训练 36 MHz（18 MHz + 读取翻倍）: 跳过（18 MHz 基础挡位未通过）".into());
        }

        if self.read_boost_supported {
            self.set_read_boost_wire(false)?;
        }
        self.read_boost_active = false;
        self.read_boost_lag = None;
        self.set_spi_speed(best_speed)?;
        if boost_capable && self.read_boost_supported && best_read_boost {
            self.set_read_boost(true)?;
        }
        if best_read_boost {
            log("SPI 自动训练完成: 最高稳定配置 18 MHz + 读取翻倍（36 MHz），已自动选择".into());
        } else {
            log(format!(
                "SPI 自动训练完成: 最高稳定速率 {}，已自动选择",
                best_speed.label()
            ));
        }
        Ok(SpiTrainingResult {
            reference_offset,
            reference_len,
            reference_crc32,
            best_speed,
            best_read_boost,
            attempts,
        })
    }

    fn train_spi_speed(
        &mut self,
        chip: &ChipSpec,
        cancel: &CancelToken,
        log: &mut dyn FnMut(String),
    ) -> Result<SpiTrainingResult> {
        let original_speed = self.spi_speed;
        let original_read_boost = self.read_boost_active;
        let boost_supported = self.read_boost_supported;
        let boost_capable = self.active_channel() == 0;
        if boost_supported {
            // Base-rate probes run with read boost off; the 36 MHz phase is
            // explicitly enabled and validated only after 18 MHz passes.
            self.set_read_boost_wire(false)?;
            self.read_boost_active = false;
        }
        let result = self.train_spi_speed_inner(chip, cancel, log);
        match result {
            Ok(outcome) => Ok(outcome),
            Err(err) => {
                let restore_speed = self.set_spi_speed(original_speed);
                if boost_supported {
                    if boost_capable {
                        let _ = self.set_read_boost(original_read_boost);
                    } else {
                        let _ = self.set_read_boost_wire(false);
                        self.read_boost_active = false;
                        self.read_boost_lag = None;
                    }
                }
                match restore_speed {
                    Ok(()) => Err(err),
                    Err(restore_err) => Err(Error::Protocol(format!(
                        "SPI 自动训练失败: {err}；恢复原 SPI 速率 {} 也失败: {restore_err}",
                        original_speed.label()
                    ))),
                }
            }
        }
    }

    fn erase_sector_unit(&mut self, addr: u32, unit_len: u64) -> Result<()> {
        if !self.sector_erase_supported {
            return Err(Error::Unsupported(
                "当前 XTW-5 固件不支持按扇区/块擦除（需要带 .8S/.8R/.8C/.8K/.8P 标记的 v15+ 固件）"
                    .into(),
            ));
        }
        let size_code = erase_size_code(unit_len).ok_or_else(|| {
            Error::Unsupported(format!("XTW-5 擦除不支持 {unit_len} 字节擦除单元"))
        })?;
        let channel = self.active_channel();
        if !self.channel_extensions_supported && channel != 0 {
            return Err(Error::Unsupported(
                "XTW-5 旧固件只对通道 0（SPI1）支持扇区/块擦除；通道 1（SPI2）需要带 .8P 标记的 v19+ 固件".into(),
            ));
        }
        let payload = if self.channel_extensions_supported {
            encode_sector_erase_payload_ext(size_code, addr, channel).to_vec()
        } else {
            encode_sector_erase_payload(size_code, addr).to_vec()
        };
        let response =
            self.command_with_timeout(CMD_SECTOR_ERASE, &payload, SECTOR_ERASE_TIMEOUT)?;
        if response.kind != CMD_SECTOR_ERASE && response.kind != (CMD_SECTOR_ERASE | 0x80) {
            return Err(Error::Protocol(format!(
                "XTW-5 sector erase returned type 0x{:02X}",
                response.kind
            )));
        }
        match response.payload.as_slice() {
            [0x00] => Ok(()),
            [0x05] => Err(Error::Protocol(format!(
                "XTW-5 sector erase failed at 0x{addr:X}: 芯片状态寄存器读取异常（SR1=0xFF，芯片未响应或通道/供电异常，状态 0x05）"
            ))),
            [0x02] => Err(Error::Protocol(format!(
                "XTW-5 sector erase failed at 0x{addr:X}: 等待擦除完成超时（状态 0x02）"
            ))),
            [0x03] => Err(Error::Protocol(format!(
                "XTW-5 sector erase failed at 0x{addr:X}: 擦除前芯片仍处于忙状态（状态 0x03）"
            ))),
            [0x04] => Err(Error::Protocol(format!(
                "XTW-5 sector erase failed at 0x{addr:X}: 固件拒绝了擦除请求（状态 0x04）"
            ))),
            [status] => Err(Error::Protocol(format!(
                "XTW-5 sector erase failed at 0x{addr:X} with status 0x{status:02X}"
            ))),
            payload => Err(Error::Protocol(format!(
                "XTW-5 sector erase returned {} payload bytes",
                payload.len()
            ))),
        }
    }

    /// Partial SPI NOR erase fallback for firmware without 0x3C sector
    /// erase: read the whole chip, set the requested range to 0xFF, perform a
    /// whole-chip erase, then program back every non-0xFF page run. This is
    /// the "write 0xFF with RMW" path; page boundaries preserve bytes outside
    /// the requested range.
    fn erase_spi_nor_partial_fallback(
        &mut self,
        chip: &ChipSpec,
        params: Xtw5ChipParams,
        range: ByteRange,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<()> {
        let full = ByteRange::new(0, chip.size_bytes);
        let mut image = self.read_range(chip, full, cancel, &mut |_| {})?;
        let start = usize::try_from(range.offset)
            .map_err(|_| Error::InvalidArgument("XTW-5 erase range offset overflow".into()))?;
        let end = usize::try_from(range.offset + range.len)
            .map_err(|_| Error::InvalidArgument("XTW-5 erase range end overflow".into()))?;
        if end > image.len() {
            return Err(Error::InvalidArgument(
                "XTW-5 erase range exceeds chip size".into(),
            ));
        }
        image[start..end].fill(0xFF);

        self.configure(chip)?;
        self.control(1)?;
        let result = self.poll_erase(
            params.family,
            cancel,
            &mut |_| {},
            chip,
            params.erase_time_ms,
        );
        self.finish_flow(result)?;

        let page = usize::from(params.page_size);
        if page == 0 {
            return Err(Error::Protocol(format!(
                "{}: XTW-5 page size is zero",
                chip.name
            )));
        }
        let mut index = 0usize;
        while index < image.len() {
            let page_end = (index + page).min(image.len());
            if image[index..page_end].iter().all(|byte| *byte == 0xFF) {
                index = page_end;
                continue;
            }
            let run_start = index;
            while index < image.len() {
                let next = (index + page).min(image.len());
                if image[index..next].iter().all(|byte| *byte == 0xFF) {
                    break;
                }
                index = next;
            }
            cancel.checkpoint()?;
            let run_range = ByteRange::new(run_start as u64, (index - run_start) as u64);
            self.write_range(
                chip,
                run_range,
                &image[run_start..index],
                cancel,
                Phase::Erasing,
                &mut |_| {},
            )?;
        }
        progress(Progress::new(Phase::Erasing, range.len, range.len));
        Ok(())
    }

    fn erase_spi_nor_units(
        &mut self,
        chip: &ChipSpec,
        range: ByteRange,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<()> {
        if !self.sector_erase_supported {
            return Err(Error::Unsupported(format!(
                "当前 XTW-5 固件不支持按扇区/块擦除（需要带 .8S/.8R/.8C/.8K/.8P 标记的 v15+ 固件），只能整片擦除 0x0..0x{:X}",
                chip.size_bytes
            )));
        }
        let ChipGeometry::SpiNor { erase_map, .. } = &chip.geometry else {
            return Err(Error::Unsupported(format!(
                "{}: 不是 SPI NOR 芯片",
                chip.name
            )));
        };
        let affected = erase_map.units_intersecting(range);
        if affected.is_empty() {
            return Ok(());
        }
        let mut plan = Vec::with_capacity(affected.len());
        for unit in affected {
            let addr = u32::try_from(unit.offset).map_err(|_| {
                Error::Unsupported("XTW-5 erase address exceeds 32-bit range".into())
            })?;
            if erase_size_code(unit.len).is_none() {
                return Err(Error::Unsupported(format!(
                    "XTW-5 不支持擦除 {} 字节的擦除单元",
                    unit.len
                )));
            }
            plan.push((addr, unit.len));
        }
        let total: u64 = plan.iter().map(|(_, len)| *len).sum();
        self.configure(chip)?;
        self.control(1)?;
        let result = (|| -> Result<()> {
            let mut done = 0u64;
            progress(Progress::new(Phase::Erasing, 0, total));
            for (addr, len) in plan {
                cancel.checkpoint()?;
                self.erase_sector_unit(addr, len)?;
                done += len;
                progress(Progress::new(Phase::Erasing, done, total));
            }
            Ok(())
        })();
        self.finish_flow(result)
    }

    fn configure(&mut self, chip: &ChipSpec) -> Result<Xtw5ChipParams> {
        let params = Xtw5ChipParams::from_chip(chip, self.vcc_override)?;
        self.ensure_channel()?;
        if self.configured_params != Some(params)
            || self.read_boost_chip.as_deref() != Some(chip.name.as_str())
        {
            self.configured_params = Some(params);
            self.read_boost_chip = Some(chip.name.clone());
            self.read_boost_lag = None;
        }
        if self.configured == Some(params) {
            return Ok(params);
        }
        let response = self.command(CMD_CONFIGURE, &params.configure_payload())?;
        if !response.payload.is_empty() {
            return Err(Error::Protocol(format!(
                "XTW-5 configure returned {} unexpected payload bytes",
                response.payload.len()
            )));
        }
        self.configured = Some(params);
        Ok(params)
    }

    /// Override the `voltage_code` byte sent in the XTW-5 `0x39` configure
    /// payload (0=3.3 V, 1=1.8 V). `None` restores the voltage
    /// derived from the selected chip's metadata/database entry. When a chip
    /// is supplied, the new configuration is sent immediately so the rail
    /// and IO configuration change before the next operation.
    fn set_vcc_override_impl(
        &mut self,
        chip: Option<&ChipSpec>,
        vcc: Option<SpiVcc>,
    ) -> Result<()> {
        let previous = self.vcc_override;
        let changed = previous != vcc;
        self.vcc_override = vcc;
        if changed {
            self.configured = None;
            self.configured_params = None;
            self.read_boost_lag = None;
        }
        if let Some(chip) = chip
            && let Err(err) = self.configure(chip)
        {
            self.vcc_override = previous;
            self.configured = None;
            self.configured_params = None;
            self.read_boost_lag = None;
            return Err(err);
        }
        Ok(())
    }

    fn read_chunk_size(&self, chip: &ChipSpec) -> Result<usize> {
        match &chip.geometry {
            ChipGeometry::SpiNor { .. } => Ok(self.spi_read_chunk),
            ChipGeometry::I2cEeprom { .. } => Ok(256),
            ChipGeometry::Microwire { .. } => Err(Error::Unsupported(format!(
                "{}: XTW-5 兼容层暂不支持 Microwire 93 系列",
                chip.name
            ))),
            ChipGeometry::SpiNand { .. } => Err(Error::Unsupported(format!(
                "{}: XTW-5 兼容层暂不支持 SPI NAND",
                chip.name
            ))),
            ChipGeometry::SpiEeprom25 { .. }
            | ChipGeometry::SpiEeprom95 { .. }
            | ChipGeometry::DataFlash45 { .. }
            | ChipGeometry::SwdArm { .. } => Err(Error::Unsupported(format!(
                "{}: XTW-5 兼容层暂不支持 {}",
                chip.name,
                chip.family.label()
            ))),
            ChipGeometry::Unsupported { reason } => Err(Error::Unsupported(reason.clone())),
        }
    }

    fn write_chunk_max(&self, chip: &ChipSpec) -> Result<usize> {
        match &chip.geometry {
            ChipGeometry::SpiNor { .. } => Ok(self.spi_write_chunk),
            ChipGeometry::I2cEeprom { .. } => Ok(1024),
            ChipGeometry::Microwire { .. } => Err(Error::Unsupported(format!(
                "{}: XTW-5 兼容层暂不支持 Microwire 93 系列",
                chip.name
            ))),
            ChipGeometry::SpiNand { .. } => Err(Error::Unsupported(format!(
                "{}: XTW-5 兼容层暂不支持 SPI NAND",
                chip.name
            ))),
            ChipGeometry::SpiEeprom25 { .. }
            | ChipGeometry::SpiEeprom95 { .. }
            | ChipGeometry::DataFlash45 { .. }
            | ChipGeometry::SwdArm { .. } => Err(Error::Unsupported(format!(
                "{}: XTW-5 兼容层暂不支持 {}",
                chip.name,
                chip.family.label()
            ))),
            ChipGeometry::Unsupported { reason } => Err(Error::Unsupported(reason.clone())),
        }
    }

    /// Return `(start, end)` for the XTW-5 0x34/0x35 header. The firmware read
    /// state machine advances `addr` by `chunk` and stops once `addr >= total`,
    /// so the wire `total32` field is an exclusive end address, not a length.
    fn check_u32_range(range: ByteRange) -> Result<(u32, u32)> {
        let end = range.end().ok_or_else(|| {
            Error::InvalidArgument("XTW-5 range offset + length overflows u64".into())
        })?;
        if end > u64::from(u32::MAX) {
            return Err(Error::Unsupported(
                "XTW-5 range end exceeds 32-bit protocol address range".into(),
            ));
        }
        Ok((range.offset as u32, end as u32))
    }

    /// Issue one 0x34 read chunk, queueing the command OUT transfer and the
    /// data IN transfer together. The firmware keeps the previous chunk in its
    /// second buffer while the next chunk is read; submitting both USB requests
    /// before waiting lets the host controller start the bulk IN as soon as
    /// the device has data instead of paying a driver round-trip between OUT
    /// completion and IN submission.
    fn read_chunk_pipelined(
        &mut self,
        family: u8,
        addr: u32,
        end_addr: u32,
        chunk: u16,
    ) -> Result<Vec<u8>> {
        if self.ep_out.pending() != 0 || self.ep_in.pending() != 0 {
            self.cancel_and_drain();
        }
        let payload = encode_transfer_header(self.active_channel(), family, addr, end_addr, chunk);
        let frame = encode_frame(CMD_READ, &payload)?;
        let mut out_buf = self.ep_out.allocate(frame.len());
        out_buf.extend_from_slice(&frame);
        let want = usize::from(chunk);
        let max_packet = self.ep_in.max_packet_size().max(1);
        let request_len = want.div_ceil(max_packet) * max_packet;
        let mut in_buf = self.ep_in.allocate(request_len);
        in_buf.set_requested_len(request_len);

        self.ep_in.submit(in_buf);
        self.ep_out.submit(out_buf);
        // Keep the same request-to-data spacing as the vendor host requirement;
        // the IN transfer is already queued, so this only delays the waits.
        self.spin_us(1);

        let out_completion = match self.ep_out.wait_next_complete(IO_TIMEOUT) {
            Some(completion) => completion,
            None => {
                self.cancel_and_drain();
                return Err(Error::Timeout {
                    phase: "XTW-5 read request",
                    timeout_ms: IO_TIMEOUT.as_millis() as u64,
                });
            }
        };
        self.stats.usb_transfers += 1;
        match out_completion.status {
            Ok(()) if out_completion.actual_len == frame.len() => {
                self.stats.bytes_out += frame.len() as u64;
            }
            Ok(()) => {
                let actual = out_completion.actual_len;
                self.cancel_and_drain();
                return Err(Error::Usb(format!(
                    "USB OUT short transfer: {actual} of {} bytes",
                    frame.len()
                )));
            }
            Err(err) => {
                self.cancel_and_drain();
                return Err(map_transfer_error(err));
            }
        }

        let mut out = Vec::with_capacity(want);
        loop {
            let completion = match self.ep_in.wait_next_complete(IO_TIMEOUT) {
                Some(completion) => completion,
                None => {
                    self.cancel_and_drain();
                    return Err(Error::Timeout {
                        phase: "XTW-5 read data",
                        timeout_ms: IO_TIMEOUT.as_millis() as u64,
                    });
                }
            };
            self.stats.usb_transfers += 1;
            match completion.status {
                Ok(()) => {
                    let actual = completion.actual_len;
                    self.stats.bytes_in += actual as u64;
                    let remaining = want - out.len();
                    let take = actual.min(remaining);
                    out.extend_from_slice(&completion.buffer[..take]);
                    if out.len() >= want {
                        break;
                    }
                    if actual == 0 {
                        self.cancel_and_drain();
                        return Err(Error::Protocol(format!(
                            "XTW-5 USB IN returned empty data with {} bytes still expected",
                            want - out.len()
                        )));
                    }
                    let next_want = remaining - take;
                    let next_len = next_want.div_ceil(max_packet) * max_packet;
                    let mut next = self.ep_in.allocate(next_len);
                    next.set_requested_len(next_len);
                    self.ep_in.submit(next);
                }
                Err(err) => {
                    self.cancel_and_drain();
                    return Err(map_transfer_error(err));
                }
            }
        }
        Ok(out)
    }

    /// Run the original raw read loop (unboosted semantics or straight boosted
    /// data). Used for ordinary reads, calibration probes, and unboosted tail
    /// fallback chunks.
    #[allow(clippy::too_many_arguments)]
    fn read_raw_chunks_flow(
        &mut self,
        family: u8,
        start: u32,
        end_addr: u32,
        len: u64,
        chunk_max: usize,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<Vec<u8>> {
        self.control(1)?;
        let result = (|| -> Result<Vec<u8>> {
            let mut out = Vec::with_capacity(len as usize);
            let mut done = 0u64;
            while done < len {
                cancel.checkpoint()?;
                let chunk = (len - done).min(chunk_max as u64) as u16;
                let addr = start
                    .checked_add(done as u32)
                    .ok_or_else(|| Error::InvalidArgument("XTW-5 read address overflows".into()))?;
                let data = self.read_chunk_pipelined(family, addr, end_addr, chunk)?;
                out.extend_from_slice(&data);
                done += u64::from(chunk);
                self.stats.transactions += 1;
                progress(Progress::new(Phase::Reading, done, len));
            }
            Ok(out)
        })();
        self.finish_flow(result)
    }

    fn read_range_raw(
        &mut self,
        chip: &ChipSpec,
        range: ByteRange,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<Vec<u8>> {
        let params = self.configure(chip)?;
        let chunk_max = self.read_chunk_size(chip)?;
        let (start, end_addr) = Self::check_u32_range(range)?;
        self.read_raw_chunks_flow(
            params.family,
            start,
            end_addr,
            range.len,
            chunk_max,
            cancel,
            progress,
        )
    }

    fn read_range_without_boost(
        &mut self,
        chip: &ChipSpec,
        range: ByteRange,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<Vec<u8>> {
        self.set_read_boost_wire(false)?;
        let result = self.read_range_raw(chip, range, cancel, progress);
        let reenable = self.set_read_boost_wire(true);
        match result {
            Ok(data) => {
                reenable?;
                Ok(data)
            }
            Err(err) => {
                let _ = reenable;
                Err(err)
            }
        }
    }

    /// Probe a few locations inside the requested range to decide whether the
    /// boosted data phase is straight or has the deterministic one-bit delay.
    /// `None` means every probe was all-0xFF (shift-invariant) and the caller
    /// must use an unboosted read for this operation to stay safe.
    fn calibrate_read_boost_lag(
        &mut self,
        params: Xtw5ChipParams,
        range: ByteRange,
        cancel: &CancelToken,
    ) -> Result<Option<bool>> {
        if params.family != FAMILY_SPI_NOR || range.len < 16 {
            return Ok(None);
        }
        let probe_len = range.len.min(READ_BOOST_PROBE_LEN as u64) as usize;
        let mut addresses = Vec::new();
        for addr in [
            range.offset,
            range.offset + (range.len - probe_len as u64) / 2,
            range.offset + range.len - probe_len as u64,
        ] {
            if !addresses.contains(&addr) {
                addresses.push(addr);
            }
        }
        for addr in addresses {
            let start = u32::try_from(addr).map_err(|_| {
                Error::Unsupported("XTW-5 read probe address exceeds 32-bit range".into())
            })?;
            let end = start.checked_add(probe_len as u32).ok_or_else(|| {
                Error::InvalidArgument("XTW-5 read probe address overflows".into())
            })?;
            let boosted = self.read_raw_chunks_flow(
                params.family,
                start,
                end,
                probe_len as u64,
                probe_len,
                cancel,
                &mut |_| {},
            )?;
            self.set_read_boost_wire(false)?;
            let normal_res = self.read_raw_chunks_flow(
                params.family,
                start,
                end,
                probe_len as u64,
                probe_len,
                cancel,
                &mut |_| {},
            );
            let reenable = self.set_read_boost_wire(true);
            let normal = match normal_res {
                Ok(data) => data,
                Err(err) => {
                    let _ = reenable;
                    return Err(err);
                }
            };
            reenable?;
            if boosted.len() != probe_len || normal.len() != probe_len {
                return Err(Error::Protocol(format!(
                    "XTW-5 read boost probe returned {}/{} bytes, expected {probe_len}",
                    boosted.len(),
                    normal.len()
                )));
            }
            if boosted == normal {
                if normal.iter().all(|byte| *byte == 0xFF) {
                    continue;
                }
                return Ok(Some(false));
            }
            if read_boost_is_one_bit_delayed(&normal, &boosted) {
                return Ok(Some(true));
            }
            return Err(Error::Protocol(format!(
                "XTW-5 读取倍频校准失败：0x{start:X} 处读回数据既不是直通也不是 1-bit 延迟模式"
            )));
        }
        Ok(None)
    }

    /// Read through a 36 MHz boosted data phase that has the known one-bit
    /// sampling lag. Read `take + 1` raw bytes per chunk and decode `take`
    /// complete bytes (stride chunk_max - 1), leaving the final chip byte or
    /// a <16-byte tail to an unboosted read because the extra bit would fall
    /// outside the chip or outside the firmware's boosted length range.
    fn read_range_realigned(
        &mut self,
        params: Xtw5ChipParams,
        chip: &ChipSpec,
        range: ByteRange,
        chunk_max: usize,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<Vec<u8>> {
        let (_, end_addr) = Self::check_u32_range(range)?;
        let range_end = range
            .end()
            .ok_or_else(|| Error::InvalidArgument("XTW-5 read range overflows u64".into()))?;
        let step = chunk_max.saturating_sub(1);
        if step < 16 {
            return Err(Error::Unsupported(format!(
                "XTW-5 read chunk size {chunk_max} is too small for read alignment"
            )));
        }
        let mut out = Vec::with_capacity(range.len as usize);
        let mut addr = range.offset;
        let mut decoded_limit = range_end;
        if range_end == chip.size_bytes {
            // The extra bit for the last byte would require reading past the
            // end of the chip; leave the last byte to the unboosted tail.
            decoded_limit = decoded_limit.saturating_sub(1);
        }
        if decoded_limit > addr {
            let mut boosted_len = decoded_limit - addr;
            let remainder = boosted_len % step as u64;
            if remainder != 0 && remainder < 16 {
                boosted_len -= remainder;
            }
            if boosted_len > 0 {
                let boosted_end = addr + boosted_len;
                self.control(1)?;
                let result = (|| -> Result<()> {
                    while addr < boosted_end {
                        cancel.checkpoint()?;
                        let remaining = boosted_end - addr;
                        let take = remaining.min(step as u64) as usize;
                        let raw_len = take + 1;
                        let start = u32::try_from(addr).map_err(|_| {
                            Error::Unsupported(
                                "XTW-5 aligned read address exceeds 32-bit range".into(),
                            )
                        })?;
                        let chunk_end = start.checked_add(raw_len as u32).ok_or_else(|| {
                            Error::InvalidArgument("XTW-5 aligned read address overflows".into())
                        })?;
                        let raw = self.read_chunk_pipelined(
                            params.family,
                            start,
                            chunk_end,
                            raw_len as u16,
                        )?;
                        let decoded = decode_read_boost_delayed_chunk(&raw, take)?;
                        out.extend_from_slice(&decoded);
                        addr += take as u64;
                        self.stats.transactions += 1;
                        progress(Progress::new(
                            Phase::Reading,
                            addr - range.offset,
                            range.len,
                        ));
                    }
                    Ok(())
                })();
                self.finish_flow(result)?;
            }
        }
        if addr < range_end {
            let tail_len = range_end - addr;
            let start = u32::try_from(addr).map_err(|_| {
                Error::Unsupported("XTW-5 aligned read tail exceeds 32-bit range".into())
            })?;
            self.set_read_boost_wire(false)?;
            let base_done = addr - range.offset;
            let mut mapped = |p: Progress| {
                progress(Progress::new(Phase::Reading, base_done + p.done, range.len));
            };
            let tail_res = self.read_raw_chunks_flow(
                params.family,
                start,
                end_addr,
                tail_len,
                chunk_max,
                cancel,
                &mut mapped,
            );
            let reenable = self.set_read_boost_wire(true);
            match tail_res {
                Ok(tail) => {
                    reenable?;
                    out.extend_from_slice(&tail);
                }
                Err(err) => {
                    let _ = reenable;
                    return Err(err);
                }
            }
        }
        Ok(out)
    }

    fn read_range(
        &mut self,
        chip: &ChipSpec,
        range: ByteRange,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<Vec<u8>> {
        if range.len == 0 {
            return Ok(Vec::new());
        }
        let params = self.configure(chip)?;
        let chunk_max = self.read_chunk_size(chip)?;
        // The firmware's slow fallback path for <16-byte chunks never applies
        // read boost, so those reads are already straight.
        if params.family == FAMILY_SPI_NOR && self.read_boost_active && range.len >= 16 {
            let lag = match self.read_boost_lag {
                Some(lag) => Some(lag),
                None => {
                    let probed = self.calibrate_read_boost_lag(params, range, cancel)?;
                    if probed.is_some() {
                        self.read_boost_lag = probed;
                    }
                    probed
                }
            };
            return match lag {
                Some(false) => self.read_range_raw(chip, range, cancel, progress),
                Some(true) => {
                    self.read_range_realigned(params, chip, range, chunk_max, cancel, progress)
                }
                None => self.read_range_without_boost(chip, range, cancel, progress),
            };
        }
        self.read_range_raw(chip, range, cancel, progress)
    }

    fn write_range(
        &mut self,
        chip: &ChipSpec,
        range: ByteRange,
        data: &[u8],
        cancel: &CancelToken,
        phase: Phase,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<()> {
        if data.len() as u64 != range.len {
            return Err(Error::InvalidArgument(format!(
                "XTW-5 write data length {} does not match range length {}",
                data.len(),
                range.len
            )));
        }
        if range.len == 0 {
            return Ok(());
        }
        // Wide-write firmware needs the 0x39 configure handler to point the
        // command receive buffer at the large write-frame buffer before the
        // first (possibly multi-KiB) 0x35 frame arrives, even if the same chip
        // was already configured for an earlier read/write.
        self.configured = None;
        let params = self.configure(chip)?;
        let channel = self.active_channel();
        let page_size = u64::from(params.page_size);
        if page_size == 0 {
            return Err(Error::Protocol(format!(
                "{}: XTW-5 page size is zero",
                chip.name
            )));
        }
        let target_end = range.end().ok_or_else(|| {
            Error::InvalidArgument("XTW-5 range offset + length overflows u64".into())
        })?;
        if target_end > chip.size_bytes {
            return Err(Error::InvalidArgument(format!(
                "XTW-5 write range ends at 0x{target_end:X}, beyond chip size 0x{:X}",
                chip.size_bytes
            )));
        }
        let aligned_start = range.offset / page_size * page_size;
        let aligned_end = target_end.div_ceil(page_size) * page_size;
        if aligned_end > chip.size_bytes {
            return Err(Error::InvalidArgument(format!(
                "XTW-5 page-aligned write ends at 0x{aligned_end:X}, beyond chip size 0x{:X}",
                chip.size_bytes
            )));
        }
        let aligned_len = aligned_end - aligned_start;
        let chunk_limit = self.write_chunk_max(chip)? as u64;
        let chunk_max = (chunk_limit / page_size) * page_size;
        if chunk_max == 0 {
            return Err(Error::Unsupported(format!(
                "{}: XTW-5 page size {page_size} exceeds write block limit {chunk_limit}",
                chip.name
            )));
        }
        let (start, end_addr) = Self::check_u32_range(ByteRange::new(aligned_start, aligned_len))?;
        let aligned_range = ByteRange::new(aligned_start, aligned_len);

        // The firmware programs whole pages only. For SPI NOR, expanding the
        // write to page boundaries with 0xFF is harmless (programming only
        // clears 1 bits); for I2C EEPROM, preserve bytes outside `range` by
        // reading the aligned pages back and merging before programming.
        let aligned_data = if params.family == FAMILY_SPI_NOR {
            let mut buf = vec![0xFFu8; aligned_len as usize];
            let dst = (range.offset - aligned_start) as usize;
            buf[dst..dst + data.len()].copy_from_slice(data);
            buf
        } else if aligned_range == range {
            data.to_vec()
        } else {
            cancel.checkpoint()?;
            let mut existing = self.read_range(chip, aligned_range, cancel, &mut |_progress| {})?;
            let dst = (range.offset - aligned_start) as usize;
            existing[dst..dst + data.len()].copy_from_slice(data);
            existing
        };

        if self.write_status_supported {
            self.clear_write_status()?;
        }
        self.control(1)?;
        let result = (|| -> Result<()> {
            let mut done = 0u64;
            while done < aligned_len {
                cancel.checkpoint()?;
                let chunk_len = (aligned_len - done).min(chunk_max) as u16;
                let addr = start.checked_add(done as u32).ok_or_else(|| {
                    Error::InvalidArgument("XTW-5 write address overflows".into())
                })?;
                let offset = done as usize;
                let end = offset + usize::from(chunk_len);
                let mut payload = Vec::with_capacity(12 + usize::from(chunk_len));
                payload.extend_from_slice(&encode_transfer_header(
                    channel,
                    params.family,
                    addr,
                    end_addr,
                    chunk_len,
                ));
                payload.extend_from_slice(&aligned_data[offset..end]);
                self.write_frame(CMD_WRITE, &payload)?;
                let response = self.read_response(IO_TIMEOUT)?;
                let section_ok = response.kind == CMD_WRITE || response.kind == (CMD_WRITE | 0x80);
                let generic_ack = response.kind == 0 && response.payload.is_empty();
                if !section_ok && !generic_ack {
                    return Err(Error::Protocol(format!(
                        "XTW-5 write response has type 0x{:02X}",
                        response.kind
                    )));
                }
                if !response.payload.is_empty()
                    && !(response.payload.len() == 1 && matches!(response.payload[0], 0x00 | 0x55))
                {
                    return Err(Error::Protocol(format!(
                        "XTW-5 write failed at 0x{addr:X} with status {:02X?}",
                        response.payload
                    )));
                }
                done += u64::from(chunk_len);
                self.stats.transactions += 1;
                let target_done = (done * range.len / aligned_len).min(range.len);
                progress(Progress::new(phase, target_done, range.len));
                if params.family == FAMILY_I2C_EEPROM && done < aligned_len {
                    self.delay(Duration::from_millis(10));
                }
            }
            if self.write_status_supported {
                self.wait_write_complete(cancel, aligned_len)?;
            }
            Ok(())
        })();
        self.finish_flow(result)
    }

    fn erase_status_error(stage: &str, status: u8) -> Error {
        let description = match status {
            0xE2 | 0x05 => "芯片状态寄存器读取异常（SR1=0xFF，芯片未响应或通道/供电异常）",
            0x02 => "等待擦除完成超时（WIP 未清零）",
            0x03 => "擦除前芯片仍处于忙状态",
            0x04 => "固件拒绝了擦除请求",
            _ => "固件报告擦除失败",
        };
        Error::Protocol(format!(
            "XTW-5 erase {stage} failed: {description} (status 0x{status:02X})"
        ))
    }

    fn check_erase_stage(stage: &str, response: &Response) -> Result<()> {
        match response.payload.as_slice() {
            [0x00] | [0x55] => Ok(()),
            [status] => Err(Self::erase_status_error(stage, *status)),
            payload => Err(Error::Protocol(format!(
                "XTW-5 erase {stage} returned {} payload bytes",
                payload.len()
            ))),
        }
    }

    fn poll_erase(
        &mut self,
        family: u8,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
        chip: &ChipSpec,
        erase_time_ms: u64,
    ) -> Result<()> {
        let channel = self.ensure_channel()?;
        let mut request = [channel, family, 0xFF];
        let status = self.command(CMD_ERASE_STATUS, &request)?;
        Self::check_erase_stage("prepare", &status)?;
        self.delay(Duration::from_millis(100));

        request[2] = 0;
        let status = self.command(CMD_ERASE_STATUS, &request)?;
        Self::check_erase_stage("start", &status)?;

        request[2] = 1;
        let total = chip.size_bytes;
        progress(Progress {
            phase: Phase::Erasing,
            done: 0,
            total,
            message: Some("按芯片标称擦除时间估算".into()),
            offset: None,
            segment: None,
        });
        let timeout_ms = erase_time_ms.saturating_add(30_000);
        let timeout = Duration::from_millis(timeout_ms);
        let nominal_ms = erase_time_ms.max(1);
        let started = Instant::now();
        loop {
            cancel.check()?;
            let response = self.command(CMD_ERASE_STATUS, &request)?;
            match response.payload.as_slice() {
                [0x55] => {
                    progress(Progress {
                        phase: Phase::Erasing,
                        done: total,
                        total,
                        message: None,
                        offset: None,
                        segment: None,
                    });
                    return Ok(());
                }
                [0x00] => {
                    // The firmware only reports busy/ready, so map elapsed
                    // time onto the chip's nominal erase duration to keep
                    // percent, rate and ETA moving; hold at 99% until ready.
                    let elapsed_ms = started.elapsed().as_millis() as u64;
                    let estimated_ms = elapsed_ms.min(nominal_ms.saturating_sub(1));
                    let done = if total == 0 {
                        0
                    } else {
                        total
                            .saturating_mul(estimated_ms)
                            .checked_div(nominal_ms)
                            .unwrap_or(0)
                            .min(total - 1)
                    };
                    progress(Progress {
                        phase: Phase::Erasing,
                        done,
                        total,
                        message: Some("按芯片标称擦除时间估算".into()),
                        offset: None,
                        segment: None,
                    });
                }
                [status] => {
                    return Err(Self::erase_status_error("poll", *status));
                }
                payload => {
                    return Err(Error::Protocol(format!(
                        "XTW-5 erase poll returned {} payload bytes",
                        payload.len()
                    )));
                }
            }
            if started.elapsed() >= timeout {
                return Err(Error::Timeout {
                    phase: "XTW-5 erase poll",
                    timeout_ms,
                });
            }
            self.delay(Duration::from_millis(100));
        }
    }
}

impl Programmer for Xtw5Programmer {
    fn info(&self) -> &ProgrammerInfo {
        &self.info
    }

    fn spi_transfer(&mut self, write: &[u8], read_len: usize) -> Result<Vec<u8>> {
        if !self.raw_spi_supported {
            return Err(Error::Unsupported(
                "当前 XTW-5 固件不支持原始 SPI 操作（读取/写入安全寄存器需要带 .8X/.8N/.8L 标记的 v20+ 固件，SPI NAND 需要 .8N/.8L 固件）"
                    .into(),
            ));
        }
        let (max_tx, max_rx) = if self.raw_spi_large {
            (RAW_SPI_MAX_TX, RAW_SPI_MAX_RX)
        } else {
            (RAW_SPI_V20_MAX_TX, RAW_SPI_V20_MAX_RX)
        };
        let channel = self.ensure_channel()?;
        let payload = encode_raw_spi_payload_limited(channel, write, read_len, max_tx, max_rx)?;
        if self.raw_spi_large && write.len() > RAW_SPI_CMD_A_SAFE_TX {
            self.prepare_raw_command_buffer(true)?;
        }
        let response = self.command(CMD_RAW_SPI, &payload)?;
        parse_raw_spi_response(&response, read_len)
    }

    fn supports_raw_spi_nand(&self) -> bool {
        self.raw_spi_supported && self.raw_spi_large
    }

    fn supports_memory_ops(&self) -> bool {
        true
    }

    fn supports_partial_erase(&self, chip: &ChipSpec) -> bool {
        self.sector_erase_supported && matches!(chip.geometry, ChipGeometry::SpiNor { .. })
    }

    fn supports_spi_speed(&self) -> bool {
        true
    }

    fn spi_speed_steps(&self) -> &'static [SpiSpeed] {
        spi_speed_steps_for(self.low_spi_speed_supported)
    }

    fn set_spi_speed(&mut self, speed: SpiSpeed) -> Result<()> {
        spi_speed_code_for(speed, self.low_spi_speed_supported)?;
        Xtw5Programmer::set_spi_speed(self, speed)
    }

    fn supports_spi_channel_selection(&self) -> bool {
        true
    }

    fn spi_channel_state(&self) -> Option<SpiChannelState> {
        Some(self.spi_channel_state_inner())
    }

    fn set_spi_channel(&mut self, setting: SpiChannelSetting) -> Result<()> {
        self.set_spi_channel_impl(setting)
    }

    fn refresh_spi_channel_presence(
        &mut self,
        chip: Option<&ChipSpec>,
    ) -> Result<Option<SpiChannelState>> {
        self.query_channel_presence(chip)
    }

    fn supports_vcc_override(&self) -> bool {
        true
    }

    fn set_vcc_override(&mut self, chip: Option<&ChipSpec>, vcc: Option<SpiVcc>) -> Result<()> {
        self.set_vcc_override_impl(chip, vcc)
    }

    fn supports_spi_training(&self) -> bool {
        true
    }

    fn train_spi_speed(
        &mut self,
        chip: &ChipSpec,
        cancel: &CancelToken,
        log: &mut dyn FnMut(String),
        _progress: &mut dyn FnMut(Progress),
    ) -> Result<SpiTrainingResult> {
        Xtw5Programmer::train_spi_speed(self, chip, cancel, log)
    }

    fn supports_write_boost(&self) -> bool {
        self.write_boost_supported
    }

    fn set_write_boost(&mut self, enabled: bool) -> Result<()> {
        Xtw5Programmer::set_write_boost(self, enabled)
    }

    fn supports_read_boost(&self) -> bool {
        self.read_boost_supported
    }

    fn set_read_boost(&mut self, enabled: bool) -> Result<()> {
        Xtw5Programmer::set_read_boost(self, enabled)
    }

    fn supports_fast_verify(&self) -> bool {
        self.fast_verify_supported
    }

    fn supports_fast_verify_chip(&self, chip: &ChipSpec) -> bool {
        self.fast_verify_supported
            && matches!(chip.geometry, ChipGeometry::SpiNor { .. })
            && (self.channel_extensions_supported || self.active_channel() == 0)
    }

    fn verify_memory_crc32(
        &mut self,
        chip: &ChipSpec,
        range: ByteRange,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<u32> {
        self.fast_verify_crc32(chip, range, cancel, progress)
    }

    fn supports_fast_blank_check(&self) -> bool {
        self.fast_blank_check_supported
    }

    fn supports_fast_blank_check_chip(&self, chip: &ChipSpec) -> bool {
        self.fast_blank_check_supported
            && matches!(chip.geometry, ChipGeometry::SpiNor { .. })
            && (self.channel_extensions_supported || self.active_channel() == 0)
    }

    fn blank_check_memory(
        &mut self,
        chip: &ChipSpec,
        range: ByteRange,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<FastBlankCheckResult> {
        self.fast_blank_check(chip, range, cancel, progress)
    }

    fn supports_fast_pattern_check(&self) -> bool {
        self.fast_pattern_check_supported
    }

    fn supports_fast_pattern_check_chip(&self, chip: &ChipSpec) -> bool {
        self.fast_pattern_check_supported && matches!(chip.geometry, ChipGeometry::SpiNor { .. })
    }

    fn check_memory_pattern(
        &mut self,
        chip: &ChipSpec,
        range: ByteRange,
        pattern: MemoryPattern,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<MemoryPatternCheckResult> {
        self.fast_pattern_check(chip, range, pattern, cancel, progress)
    }

    fn detect_memory(&mut self) -> Result<MemoryDetection> {
        let response = self.command(CMD_DETECT_ID, &[])?;
        if response.payload.is_empty() {
            self.spi_channel = None;
            self.available_channels.clear();
            return Ok(MemoryDetection {
                family: ChipFamily::SpiNor,
                id: None,
                notes: vec!["未检测到芯片（0x31 返回空）".into()],
            });
        }
        if response.payload.len() != 6 {
            return Err(Error::Protocol(format!(
                "XTW-5 detect returned {} payload bytes, expected 6",
                response.payload.len()
            )));
        }
        let bytes = &response.payload;
        let flags = parse_detect_channel_flags(bytes);
        let mut channel_notes = Vec::new();
        if let Some(channel) = self.update_channel_from_detect_payload(bytes) {
            if self.available_channels.len() == 2 {
                channel_notes.push("检测到通道 0 与通道 1 均有芯片（双通道）".into());
            } else if channel == 1 {
                channel_notes.push("芯片位于 XTW-5 通道 1（SPI2）".into());
            }
        }
        if let Some(flags) = flags {
            let active = self.active_channel();
            if !flags[usize::from(active)] {
                return Ok(MemoryDetection {
                    family: ChipFamily::SpiNor,
                    id: None,
                    notes: vec![format!(
                        "XTW-5 {} 未检测到芯片（请检查显式通道选择与接线）",
                        spi_channel_label(active)
                    )],
                });
            }
            if matches!(self.spi_channel_setting, SpiChannelSetting::Fixed(_)) {
                channel_notes.push(format!("正在使用显式选择的 {}", spi_channel_label(active)));
            }
        }
        if bytes[0] == 0x24 {
            let mut notes = vec!["检测到 24 EEPROM（无标准 ID，请手动选择型号）".into()];
            notes.extend(channel_notes);
            return Ok(MemoryDetection {
                family: ChipFamily::I2cEeprom,
                id: None,
                notes,
            });
        }
        Ok(MemoryDetection {
            family: ChipFamily::SpiNor,
            id: Some(bytes[1..4].to_vec()),
            notes: channel_notes,
        })
    }

    fn read_memory(
        &mut self,
        chip: &ChipSpec,
        range: ByteRange,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<Vec<u8>> {
        if range.len == 0 {
            return Ok(Vec::new());
        }
        self.read_range(chip, range, cancel, progress)
    }

    fn write_memory(
        &mut self,
        chip: &ChipSpec,
        range: ByteRange,
        data: &[u8],
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<()> {
        if range.len == 0 {
            return Ok(());
        }
        self.write_range(chip, range, data, cancel, Phase::Programming, progress)
    }

    fn erase_memory(
        &mut self,
        chip: &ChipSpec,
        range: ByteRange,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<()> {
        if range.len == 0 {
            return Ok(());
        }
        let params = self.configure(chip)?;
        if params.family == FAMILY_SPI_NOR {
            if range.offset == 0 && range.len == chip.size_bytes {
                self.control(1)?;
                let result =
                    self.poll_erase(params.family, cancel, progress, chip, params.erase_time_ms);
                return self.finish_flow(result);
            }
            if !self.sector_erase_supported {
                return self.erase_spi_nor_partial_fallback(chip, params, range, cancel, progress);
            }
            return self.erase_spi_nor_units(chip, range, cancel, progress);
        }
        if range.offset != 0 || range.len != chip.size_bytes {
            return Err(Error::Unsupported(format!(
                "XTW-5 擦除命令只支持整片擦除（请将范围设为 0x0..0x{:X}）",
                chip.size_bytes
            )));
        }
        match params.family {
            FAMILY_I2C_EEPROM => {
                let data = vec![0xFFu8; chip.size_bytes as usize];
                self.write_range(chip, range, &data, cancel, Phase::Erasing, progress)
            }
            _ => Err(Error::Unsupported(format!(
                "{}: XTW-5 擦除暂不支持该芯片家族 {}",
                chip.name, params.family
            ))),
        }
    }

    fn now(&mut self) -> Duration {
        self.started.elapsed()
    }

    fn delay(&mut self, duration: Duration) {
        if duration.is_zero() {
            return;
        }
        std::thread::sleep(duration);
        self.stats.delay_us += duration.as_micros() as u64;
    }

    fn stats(&self) -> BusStats {
        self.stats
    }

    fn reset_stats(&mut self) {
        self.stats = BusStats::default();
    }

    fn close(&mut self) -> Result<()> {
        let _ = &self.interface;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omniprog_core::database::ChipDatabase;

    #[test]
    fn frame_layout_and_crc() {
        let frame = encode_frame(0x10, &[]).unwrap();
        assert_eq!(&frame[..6], &[0x02, 0x10, 0x00, 0x01, 0x00, 0x00]);
        let crc = crc16_modbus(&frame[1..6]);
        assert_eq!(&frame[6..8], &crc.to_be_bytes());

        let frame = encode_frame(0x39, &[1, 0, 0, 0, 0x01, 0x00, 0x00, 0x10, 0x00, 0x00]).unwrap();
        assert_eq!(frame.len(), 18);
        assert_eq!(frame[0], 0x02);
        assert_eq!(frame[1], 0x39);
        assert_eq!(&frame[4..6], &[0x00, 0x0A]);
        let crc = crc16_modbus(&frame[1..16]);
        assert_eq!(&frame[16..18], &crc.to_be_bytes());
    }

    #[test]
    fn transfer_header_uses_exclusive_end_address() {
        assert_eq!(
            Xtw5Programmer::check_u32_range(ByteRange::new(0, 0x2000)).unwrap(),
            (0, 0x2000)
        );
        assert_eq!(
            Xtw5Programmer::check_u32_range(ByteRange::new(0x10_0000, 0x1000)).unwrap(),
            (0x10_0000, 0x10_1000)
        );
        assert!(Xtw5Programmer::check_u32_range(ByteRange::new(u64::from(u32::MAX), 1)).is_err());
        let header = encode_transfer_header(0, FAMILY_SPI_NOR, 0x10_0000, 0x10_1000, 0x1000);
        assert_eq!(
            header,
            [
                0x00, 0x01, 0x00, 0x10, 0x00, 0x00, 0x00, 0x10, 0x10, 0x00, 0x10, 0x00,
            ]
        );
        let header = encode_transfer_header(1, FAMILY_SPI_NOR, 0x10_0000, 0x10_1000, 0x1000);
        assert_eq!(header[0], 0x01);
    }

    #[test]
    fn sector_erase_capability_payload_and_size_codes() {
        assert!(firmware_supports_sector_erase("XTW5F-1.1.3.8S"));
        assert!(firmware_supports_sector_erase("XTW5F-1.1.3.8R"));
        assert!(firmware_supports_sector_erase("XTW5F-1.1.3.8C"));
        assert!(firmware_supports_sector_erase("XTW5F-1.1.3.8K"));
        assert!(firmware_supports_sector_erase("XTW5F-1.1.3.8P"));
        assert!(!firmware_supports_sector_erase("XTW5F-1.1.3.8B"));
        assert!(!firmware_supports_sector_erase("XTW5F-1.1.3.8W"));
        assert_eq!(erase_size_code(4096), Some(0));
        assert_eq!(erase_size_code(32 * 1024), Some(1));
        assert_eq!(erase_size_code(64 * 1024), Some(2));
        assert_eq!(erase_size_code(128 * 1024), None);
        assert_eq!(
            encode_sector_erase_payload(2, 0x1234_0000),
            [2, 0x12, 0x34, 0x00, 0x00]
        );
        assert_eq!(
            encode_sector_erase_payload_ext(2, 0x1234_0000, 1),
            [2, 0x12, 0x34, 0x00, 0x00, 0x01]
        );
        let response = Response {
            kind: CMD_SECTOR_ERASE,
            payload: vec![0x00],
        };
        assert!(validate_command_response(CMD_SECTOR_ERASE, &response).is_ok());
    }

    #[test]
    fn encodes_spi_speed_command_and_validates_echo() {
        let frame = encode_frame(CMD_SET_SPI_SPEED, &[SpiSpeed::Mhz18.code()]).unwrap();
        assert_eq!(&frame[..7], &[0x02, 0x3A, 0x00, 0x01, 0x00, 0x01, 0x01]);
        let crc = crc16_modbus(&frame[1..7]);
        assert_eq!(&frame[7..9], &crc.to_be_bytes());

        let response = Response {
            kind: CMD_SET_SPI_SPEED,
            payload: vec![5],
        };
        assert!(validate_command_response(CMD_SET_SPI_SPEED, &response).is_ok());
        assert!(validate_spi_speed_response(SpiSpeed::Mhz1_125, &response).is_ok());
        assert!(validate_spi_speed_response(SpiSpeed::Mhz9, &response).is_err());

        let high_bit = Response {
            kind: CMD_SET_SPI_SPEED | 0x80,
            payload: vec![2],
        };
        assert!(validate_command_response(CMD_SET_SPI_SPEED, &high_bit).is_ok());
        assert!(validate_spi_speed_response(SpiSpeed::Mhz9, &high_bit).is_ok());
        let empty = Response {
            kind: CMD_SET_SPI_SPEED,
            payload: Vec::new(),
        };
        assert!(validate_spi_speed_response(SpiSpeed::Mhz9, &empty).is_err());
        assert_eq!(SpiSpeed::from_code(3), Some(SpiSpeed::Mhz4_5));
        assert_eq!(SpiSpeed::Mhz2_25.hz(), 2_250_000);
    }

    #[test]
    fn low_speed_steps_need_a_firmware_that_takes_codes_6_and_7() {
        // No known marker qualifies, including the newest custom build.
        for firmware in [
            "XTW5F-1.1.3.R0",
            "XTW5F-1.1.3.8B",
            "XTW5F-1.1.3.8S",
            "XTW5F-1.1.3.8R",
            "XTW5F-1.1.3.8C",
            "XTW5F-1.1.3.8K",
            "XTW5F-1.1.3.8P",
            "XTW5F-1.1.3.8X",
            "XTW5F-1.1.3.8N",
            "BOOT-1.0",
        ] {
            assert!(!firmware_supports_low_spi_speed(firmware), "{firmware}");
        }
        assert!(firmware_supports_low_spi_speed("XTW5F-1.1.3.8L"));
        assert!(firmware_supports_low_spi_speed("XTW5F-1.1.3.8D"));

        let steps = spi_speed_steps_for(false);
        assert_eq!(steps.len(), SpiSpeed::XTW5_UNIVERSAL_STEPS);
        assert_eq!(steps, &SpiSpeed::ALL[..5]);
        assert_eq!(spi_speed_steps_for(true), &SpiSpeed::ALL[..]);

        // Codes 1..=5 always go out; 6/7 are refused before touching the bus.
        assert_eq!(spi_speed_code_for(SpiSpeed::Mhz18, false).unwrap(), 1);
        assert_eq!(spi_speed_code_for(SpiSpeed::Mhz1_125, false).unwrap(), 5);
        assert!(matches!(
            spi_speed_code_for(SpiSpeed::Khz562_5, false),
            Err(Error::Unsupported(_))
        ));
        assert!(spi_speed_code_for(SpiSpeed::Khz281_25, false).is_err());
        assert_eq!(spi_speed_code_for(SpiSpeed::Khz562_5, true).unwrap(), 6);
        assert_eq!(spi_speed_code_for(SpiSpeed::Khz281_25, true).unwrap(), 7);

        // The frame for the low steps carries the new codes.
        let frame = encode_frame(CMD_SET_SPI_SPEED, &[SpiSpeed::Khz562_5.code()]).unwrap();
        assert_eq!(&frame[..7], &[0x02, 0x3A, 0x00, 0x01, 0x00, 0x01, 0x06]);
        let frame = encode_frame(CMD_SET_SPI_SPEED, &[SpiSpeed::Khz281_25.code()]).unwrap();
        assert_eq!(&frame[..7], &[0x02, 0x3A, 0x00, 0x01, 0x00, 0x01, 0x07]);

        // Even on a qualifying firmware the echo check still rejects a device
        // that keeps the previous code instead of silently using the wrong clock.
        let stale = Response {
            kind: CMD_SET_SPI_SPEED,
            payload: vec![5],
        };
        assert!(validate_spi_speed_response(SpiSpeed::Khz562_5, &stale).is_err());
        let echoed = Response {
            kind: CMD_SET_SPI_SPEED,
            payload: vec![6],
        };
        assert!(validate_spi_speed_response(SpiSpeed::Khz562_5, &echoed).is_ok());
        assert!(validate_spi_speed_response(SpiSpeed::Khz281_25, &echoed).is_err());
    }

    #[test]
    fn raw_spi_payload_and_response_validation() {
        assert!(firmware_supports_raw_spi("XTW5F-1.1.3.8X"));
        assert!(firmware_supports_raw_spi("XTW5F-1.1.3.8N"));
        assert!(firmware_supports_raw_spi("XTW5F-1.1.3.8L"));
        assert!(!firmware_supports_raw_spi("XTW5F-1.1.3.8P"));
        assert!(firmware_supports_raw_spi_large("XTW5F-1.1.3.8N"));
        assert!(firmware_supports_raw_spi_large("XTW5F-1.1.3.8L"));
        assert_eq!(firmware_spi_read_chunk("XTW5F-1.1.3.8L"), 8192);
        assert_eq!(firmware_spi_write_chunk("XTW5F-1.1.3.8L"), 7936);
        assert!(firmware_supports_write_boost("XTW5F-1.1.3.8L"));
        assert!(firmware_supports_sector_erase("XTW5F-1.1.3.8L"));
        assert!(firmware_supports_read_boost("XTW5F-1.1.3.8L"));
        assert!(firmware_supports_fast_blank_check("XTW5F-1.1.3.8L"));
        assert!(firmware_supports_fast_pattern_check("XTW5F-1.1.3.8L"));
        assert!(!firmware_supports_raw_spi_large("XTW5F-1.1.3.8X"));
        assert!(firmware_supports_channel_extensions("XTW5F-1.1.3.8X"));
        assert!(firmware_supports_channel_extensions("XTW5F-1.1.3.8N"));
        assert!(firmware_supports_fast_verify("XTW5F-1.1.3.8X"));
        assert!(firmware_supports_fast_verify("XTW5F-1.1.3.8N"));
        assert!(firmware_supports_write_status("XTW5F-1.1.3.8X"));
        assert!(firmware_supports_write_status("XTW5F-1.1.3.8N"));
        assert_eq!(firmware_spi_read_chunk("XTW5F-1.1.3.8X"), 8192);
        assert_eq!(firmware_spi_read_chunk("XTW5F-1.1.3.8N"), 8192);
        assert_eq!(firmware_spi_write_chunk("XTW5F-1.1.3.8X"), 7936);
        assert_eq!(firmware_spi_write_chunk("XTW5F-1.1.3.8N"), 7936);

        let payload = encode_raw_spi_payload(1, &[0x48, 0x00, 0x10, 0x00, 0x00], 4).unwrap();
        assert_eq!(payload, [1, 0, 5, 0, 4, 0x48, 0x00, 0x10, 0x00, 0x00]);
        assert!(encode_raw_spi_payload(2, &[0x05], 1).is_err());
        assert!(encode_raw_spi_payload(0, &[], 0).is_err());
        assert_eq!(
            encode_raw_spi_payload(0, &vec![0; 7936], 0).unwrap().len(),
            5 + 7936
        );
        assert!(encode_raw_spi_payload(0, &vec![0; 7937], 0).is_err());
        assert!(encode_raw_spi_payload(0, &[0x05], 8185).is_err());
        assert!(encode_raw_spi_payload_limited(0, &vec![0; 513], 0, 512, 256).is_err());
        assert!(encode_raw_spi_payload_limited(0, &[0x05], 257, 512, 256).is_err());

        let ok = Response {
            kind: CMD_RAW_SPI,
            payload: vec![0x11, 0x22, 0x33, 0x44],
        };
        assert_eq!(
            parse_raw_spi_response(&ok, 4).unwrap(),
            vec![0x11, 0x22, 0x33, 0x44]
        );
        assert!(parse_raw_spi_response(&ok, 3).is_err());
        let invalid = Response {
            kind: CMD_RAW_SPI | 0x80,
            payload: vec![0xFF],
        };
        assert!(parse_raw_spi_response(&invalid, 1).is_err());
    }

    #[test]
    fn selects_large_read_chunks_only_for_marked_firmware() {
        assert_eq!(firmware_spi_read_chunk("XTW5F-1.1.3.8C"), 8192);
        assert_eq!(firmware_spi_read_chunk("XTW5F-1.1.3.8R"), 8192);
        assert_eq!(firmware_spi_read_chunk("XTW5F-1.1.3.8S"), 8192);
        assert_eq!(firmware_spi_read_chunk("XTW5F-1.1.3.8B"), 8192);
        assert_eq!(firmware_spi_read_chunk("XTW5F-1.1.3.8W"), 8192);
        assert_eq!(firmware_spi_read_chunk("XTW5F-1.1.3.8K"), 8192);
        assert_eq!(firmware_spi_read_chunk("XTW5F-1.1.3.8P"), 8192);
        assert_eq!(firmware_spi_read_chunk("XTW5F-1.1.3.8D"), 8192);
        assert_eq!(firmware_spi_read_chunk("XTW5F-1.1.3.6K"), 6144);
        assert_eq!(firmware_spi_read_chunk("XTW5F-1.1.3.R0"), 4096);
        assert_eq!(firmware_spi_read_chunk("XTW5F-1.1.5.R1"), 4096);
        assert_eq!(firmware_spi_read_chunk("BOOT-0.1.2-XTW5"), 4096);
    }

    #[test]
    fn selects_wide_write_chunks_only_for_8w_or_8b_firmware() {
        assert_eq!(firmware_spi_write_chunk("XTW5F-1.1.3.8C"), 7936);
        assert_eq!(firmware_spi_write_chunk("XTW5F-1.1.3.8R"), 7936);
        assert_eq!(firmware_spi_write_chunk("XTW5F-1.1.3.8S"), 7936);
        assert_eq!(firmware_spi_write_chunk("XTW5F-1.1.3.8B"), 7936);
        assert_eq!(firmware_spi_write_chunk("XTW5F-1.1.3.8W"), 7936);
        assert_eq!(firmware_spi_write_chunk("XTW5F-1.1.3.8K"), 7936);
        assert_eq!(firmware_spi_write_chunk("XTW5F-1.1.3.8P"), 7936);
        assert_eq!(firmware_spi_write_chunk("XTW5F-1.1.3.8D"), 7936);
        assert_eq!(firmware_spi_write_chunk("XTW5F-1.1.3.6K"), 1024);
        assert_eq!(firmware_spi_write_chunk("XTW5F-1.1.3.R0"), 1024);
        assert_eq!(firmware_spi_write_chunk("BOOT-0.1.2-XTW5"), 1024);
        // Sanity: 7936 data bytes + 12-byte 0x35 header + 8-byte frame overhead.
        assert_eq!(12 + 7936 + 8, 7956);
        assert_eq!(7936 % 256, 0);
    }

    #[test]
    fn selects_write_boost_only_for_8b_firmware() {
        assert!(firmware_supports_write_boost("XTW5F-1.1.3.8C"));
        assert!(firmware_supports_write_boost("XTW5F-1.1.3.8R"));
        assert!(firmware_supports_write_boost("XTW5F-1.1.3.8S"));
        assert!(firmware_supports_write_boost("XTW5F-1.1.3.8B"));
        assert!(firmware_supports_write_boost("XTW5F-1.1.3.8K"));
        assert!(firmware_supports_write_boost("XTW5F-1.1.3.8P"));
        assert!(firmware_supports_write_boost("XTW5F-1.1.3.8D"));
        assert!(!firmware_supports_write_boost("XTW5F-1.1.3.8W"));
        assert!(!firmware_supports_write_boost("XTW5F-1.1.3.R0"));
        assert!(!firmware_supports_write_boost("BOOT-0.1.2-XTW5"));

        let frame = encode_frame(CMD_SET_WRITE_BOOST, &[1]).unwrap();
        assert_eq!(&frame[..7], &[0x02, 0x3B, 0x00, 0x01, 0x00, 0x01, 0x01]);
        let crc = crc16_modbus(&frame[1..7]);
        assert_eq!(&frame[7..9], &crc.to_be_bytes());
        let ack = Response {
            kind: 0,
            payload: Vec::new(),
        };
        assert!(validate_command_response(CMD_SET_WRITE_BOOST, &ack).is_ok());
    }

    #[test]
    fn selects_read_boost_only_for_8r_firmware() {
        assert!(firmware_supports_read_boost("XTW5F-1.1.3.8C"));
        assert!(firmware_supports_read_boost("XTW5F-1.1.3.8R"));
        assert!(firmware_supports_read_boost("XTW5F-1.1.3.8K"));
        assert!(firmware_supports_read_boost("XTW5F-1.1.3.8P"));
        assert!(firmware_supports_read_boost("XTW5F-1.1.3.8D"));
        assert!(!firmware_supports_read_boost("XTW5F-1.1.3.8S"));
        assert!(!firmware_supports_read_boost("XTW5F-1.1.3.8B"));
        assert!(!firmware_supports_read_boost("XTW5F-1.1.3.8W"));
        assert!(!firmware_supports_read_boost("XTW5F-1.1.3.R0"));
        assert!(!firmware_supports_read_boost("BOOT-0.1.2-XTW5"));

        let frame = encode_frame(CMD_SET_READ_BOOST, &[1]).unwrap();
        assert_eq!(&frame[..7], &[0x02, 0x3D, 0x00, 0x01, 0x00, 0x01, 0x01]);
        let crc = crc16_modbus(&frame[1..7]);
        assert_eq!(&frame[7..9], &crc.to_be_bytes());
        let ack = Response {
            kind: 0,
            payload: Vec::new(),
        };
        assert!(validate_command_response(CMD_SET_READ_BOOST, &ack).is_ok());
    }

    #[test]
    fn fast_verify_capability_payload_and_response() {
        assert!(firmware_supports_fast_verify("XTW5F-1.1.3.8C"));
        assert!(firmware_supports_fast_verify("XTW5F-1.1.3.8K"));
        assert!(firmware_supports_fast_verify("XTW5F-1.1.3.8P"));
        assert!(!firmware_supports_fast_verify("XTW5F-1.1.3.8R"));
        assert!(!firmware_supports_fast_verify("XTW5F-1.1.3.8S"));
        assert!(!firmware_supports_fast_verify("XTW5F-1.1.3.8B"));
        assert!(!firmware_supports_fast_verify("XTW5F-1.1.3.8W"));
        assert!(!firmware_supports_fast_verify("XTW5F-1.1.3.R0"));

        let payload = encode_fast_verify_payload(0x0012_3456, 0x0000_1000, 0x1234_5678);
        assert_eq!(
            payload,
            [
                0x01, 0x00, 0x12, 0x34, 0x56, 0x00, 0x00, 0x10, 0x00, 0x12, 0x34, 0x56, 0x78
            ]
        );
        let ext = encode_fast_verify_payload_ext(0x0012_3456, 0x0000_1000, 0x1234_5678, 1);
        assert_eq!(
            ext,
            [
                0x01, 0x01, 0x00, 0x12, 0x34, 0x56, 0x00, 0x00, 0x10, 0x00, 0x12, 0x34, 0x56, 0x78
            ]
        );
        let ok = Response {
            kind: CMD_FAST_VERIFY,
            payload: vec![0x00, 0xDE, 0xAD, 0xBE, 0xEF],
        };
        assert_eq!(parse_fast_verify_response(&ok).unwrap(), 0xDEAD_BEEF);
        let high = Response {
            kind: CMD_FAST_VERIFY | 0x80,
            payload: vec![0x00, 0x00, 0x00, 0x00, 0x01],
        };
        assert_eq!(parse_fast_verify_response(&high).unwrap(), 1);
        let bad_status = Response {
            kind: CMD_FAST_VERIFY,
            payload: vec![0x01, 0, 0, 0, 0],
        };
        assert!(parse_fast_verify_response(&bad_status).is_err());
        let short = Response {
            kind: CMD_FAST_VERIFY,
            payload: vec![0x00, 1, 2],
        };
        assert!(parse_fast_verify_response(&short).is_err());
        let wrong_kind = Response {
            kind: 0,
            payload: vec![0x00, 0, 0, 0, 1],
        };
        assert!(parse_fast_verify_response(&wrong_kind).is_err());
    }

    #[test]
    fn fast_blank_check_capability_payload_and_response() {
        assert!(firmware_supports_fast_blank_check("XTW5F-1.1.3.8K"));
        assert!(firmware_supports_fast_blank_check("XTW5F-1.1.3.8P"));
        assert!(firmware_supports_channel_extensions("XTW5F-1.1.3.8P"));
        assert!(!firmware_supports_channel_extensions("XTW5F-1.1.3.8K"));
        assert!(firmware_supports_fast_pattern_check("XTW5F-1.1.3.8P"));
        assert!(!firmware_supports_fast_pattern_check("XTW5F-1.1.3.8K"));
        assert!(firmware_supports_write_status("XTW5F-1.1.3.8P"));
        assert!(!firmware_supports_write_status("XTW5F-1.1.3.8K"));
        assert!(!firmware_supports_fast_blank_check("XTW5F-1.1.3.8C"));
        assert!(!firmware_supports_fast_blank_check("XTW5F-1.1.3.8R"));
        assert!(!firmware_supports_fast_blank_check("XTW5F-1.1.3.R0"));

        let payload = encode_fast_blank_check_payload(0x0012_3456, 0x0004_0000);
        assert_eq!(
            payload,
            [0x01, 0x00, 0x12, 0x34, 0x56, 0x00, 0x04, 0x00, 0x00]
        );
        let pattern = encode_pattern_check_payload(
            0x0012_3456,
            0x0004_0000,
            MemoryPattern::Dword(0x1234_5678),
            1,
        );
        assert_eq!(
            pattern,
            [
                0x01, 0x01, 0x00, 0x12, 0x34, 0x56, 0x00, 0x04, 0x00, 0x00, 0x01, 0x12, 0x34, 0x56,
                0x78
            ]
        );
        let pattern = encode_pattern_check_payload(0, 16, MemoryPattern::Byte(0xAA), 0);
        assert_eq!(
            pattern,
            [
                0x01, 0x00, 0, 0, 0, 0, 0, 0, 0, 0x10, 0x00, 0xAA, 0xAA, 0xAA, 0xAA
            ]
        );
        let blank = Response {
            kind: CMD_FAST_BLANK_CHECK,
            payload: vec![0x00, 0, 0, 0, 0],
        };
        assert_eq!(
            parse_fast_blank_check_response(&blank).unwrap(),
            FastBlankCheckResult {
                blank: true,
                first_non_ff: None
            }
        );
        let dirty = Response {
            kind: CMD_FAST_BLANK_CHECK | 0x80,
            payload: vec![0x01, 0x00, 0x12, 0x34, 0x56],
        };
        assert_eq!(
            parse_fast_blank_check_response(&dirty).unwrap(),
            FastBlankCheckResult {
                blank: false,
                first_non_ff: Some(0x0012_3456)
            }
        );
        let invalid = Response {
            kind: CMD_FAST_BLANK_CHECK,
            payload: vec![0x02, 0, 0, 0, 0],
        };
        assert!(parse_fast_blank_check_response(&invalid).is_err());
        let unknown_status = Response {
            kind: CMD_FAST_BLANK_CHECK,
            payload: vec![0x03, 0, 0, 0, 0],
        };
        assert!(parse_fast_blank_check_response(&unknown_status).is_err());
        let short = Response {
            kind: CMD_FAST_BLANK_CHECK,
            payload: vec![0x00, 1, 2],
        };
        assert!(parse_fast_blank_check_response(&short).is_err());
        let short_dirty = Response {
            kind: CMD_FAST_BLANK_CHECK,
            payload: vec![0x01, 1, 2],
        };
        assert!(parse_fast_blank_check_response(&short_dirty).is_err());
        let wrong_kind = Response {
            kind: CMD_FAST_VERIFY,
            payload: vec![0x00, 0, 0, 0, 1],
        };
        assert!(parse_fast_blank_check_response(&wrong_kind).is_err());
    }

    #[test]
    fn decodes_delayed_read_boost_chunks() {
        let straight = [0x00, 0x55, 0xAA, 0xFF, 0x12, 0x34, 0x56, 0xF0];
        let mut raw = Vec::new();
        for (index, &byte) in straight.iter().enumerate() {
            let carry = if index == 0 {
                0x80
            } else {
                (straight[index - 1] & 1) << 7
            };
            raw.push(carry | (byte >> 1));
        }
        assert!(read_boost_is_one_bit_delayed(&straight, &raw));
        assert!(!read_boost_is_one_bit_delayed(&straight, &straight));

        let mut raw_long = raw;
        raw_long.push(0x00);
        assert_eq!(
            decode_read_boost_delayed_chunk(&raw_long, 8).unwrap(),
            straight
        );
        assert!(decode_read_boost_delayed_chunk(&raw_long, 9).is_err());
    }

    #[test]
    fn rejects_read_boost_detection_for_all_ff_or_wrong_pattern() {
        let all_ff = vec![0xFF; READ_BOOST_PROBE_LEN];
        assert!(read_boost_is_one_bit_delayed(&all_ff, &all_ff));
        let straight = [0x00, 0x55, 0xAA, 0xFF];
        let wrong = [0x00, 0x00, 0x00, 0x00];
        assert!(!read_boost_is_one_bit_delayed(&straight, &wrong));
    }

    #[test]
    fn parses_live_query_response() {
        let bytes = [
            0x02, 0x10, 0x00, 0x01, 0x00, 0x0F, 0x42, 0x4F, 0x4F, 0x54, 0x2D, 0x30, 0x2E, 0x31,
            0x2E, 0x32, 0x2D, 0x58, 0x54, 0x57, 0x35, 0x00, 0x00,
        ];
        let response = parse_response(&bytes).unwrap();
        assert_eq!(response.kind, 0x10);
        assert_eq!(trim_nul(&response.payload), "BOOT-0.1.2-XTW5");
        let ack = parse_response(&[0x02, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00]).unwrap();
        assert_eq!(ack.kind, 0);
        assert!(ack.payload.is_empty());
    }

    #[test]
    fn validates_command_responses_and_generic_ack() {
        let ack = Response {
            kind: 0,
            payload: Vec::new(),
        };
        assert!(validate_command_response(CMD_CONFIGURE, &ack).is_ok());
        assert!(validate_command_response(CMD_FLOW_CONTROL, &ack).is_ok());
        assert!(validate_command_response(CMD_ERASE_STATUS, &ack).is_err());
        assert!(validate_command_response(CMD_DETECT_ID, &ack).is_ok());
        assert!(validate_command_response(CMD_GET_HARDWARE, &ack).is_ok());
        assert!(validate_command_response(CMD_CHANNEL_PRESENCE, &ack).is_ok());

        let wrong = Response {
            kind: 0x32,
            payload: vec![0x00],
        };
        assert!(validate_command_response(CMD_DETECT_ID, &wrong).is_err());
        let echoed = Response {
            kind: CMD_DETECT_ID,
            payload: vec![0; 6],
        };
        assert!(validate_command_response(CMD_DETECT_ID, &echoed).is_ok());
        let high_bit = Response {
            kind: CMD_ERASE_STATUS | 0x80,
            payload: vec![0x55],
        };
        assert!(validate_command_response(CMD_ERASE_STATUS, &high_bit).is_ok());
        let ack_with_payload = Response {
            kind: 0,
            payload: vec![0x00],
        };
        assert!(validate_command_response(CMD_FLOW_CONTROL, &ack_with_payload).is_err());
    }

    #[test]
    fn resolves_auto_and_fixed_spi_channels() {
        assert_eq!(
            resolve_active_channel(SpiChannelSetting::Auto, None, &[1]),
            Some(1)
        );
        assert_eq!(
            resolve_active_channel(SpiChannelSetting::Auto, Some(0), &[0, 1]),
            Some(0)
        );
        assert_eq!(
            resolve_active_channel(SpiChannelSetting::Auto, Some(1), &[0]),
            Some(0)
        );
        assert_eq!(
            resolve_active_channel(SpiChannelSetting::Auto, None, &[]),
            None
        );
        assert_eq!(
            resolve_active_channel(SpiChannelSetting::Fixed(1), Some(0), &[0]),
            Some(1)
        );
        assert_eq!(
            resolve_active_channel(SpiChannelSetting::Fixed(0), Some(1), &[1]),
            Some(0)
        );
    }

    #[test]
    fn parses_detect_channel_flags_and_write_statuses() {
        assert_eq!(
            parse_detect_channel_flags(&[0x25, 0xEF, 0x40, 0x19, 0xFF, 0x00]),
            Some([false, true])
        );
        assert_eq!(
            parse_detect_channel_flags(&[0x25, 0xEF, 0x40, 0x19, 0x00, 0xFF]),
            Some([true, false])
        );
        assert_eq!(
            parse_detect_channel_flags(&[0x25, 0xEF, 0x40, 0x19, 0x00, 0x00]),
            Some([true, true])
        );
        assert_eq!(parse_detect_channel_flags(&[0x25, 0xEF, 0x40, 0x19]), None);
        let status = parse_write_status_response(&Response {
            kind: CMD_WRITE_STATUS,
            payload: vec![1, 0x02, 0x01],
        })
        .unwrap();
        assert_eq!(
            status,
            Xtw5WriteStatus {
                busy: true,
                error: 0x02,
                error_src_reg: 0x01
            }
        );
        assert!(
            parse_write_status_response(&Response {
                kind: CMD_WRITE_STATUS,
                payload: vec![2, 0, 0],
            })
            .is_err()
        );
        assert!(
            parse_write_status_response(&Response {
                kind: CMD_WRITE_STATUS,
                payload: vec![0, 0],
            })
            .is_err()
        );
    }

    #[test]
    fn erase_stage_maps_status_register_fault() {
        let response = Response {
            kind: CMD_ERASE_STATUS,
            payload: vec![0xE2],
        };
        let err = Xtw5Programmer::check_erase_stage("prepare", &response)
            .unwrap_err()
            .to_string();
        assert!(err.contains("SR1=0xFF"), "{err}");
        assert!(err.contains("0xE2"), "{err}");
    }

    #[test]
    fn validates_erase_prepare_start_and_poll_stages() {
        let response = |status: u8| Response {
            kind: CMD_ERASE_STATUS,
            payload: vec![status],
        };
        assert!(Xtw5Programmer::check_erase_stage("prepare", &response(0x00)).is_ok());
        assert!(Xtw5Programmer::check_erase_stage("start", &response(0x55)).is_ok());
        assert!(Xtw5Programmer::check_erase_stage("prepare", &response(0x55)).is_ok());
        assert!(Xtw5Programmer::check_erase_stage("poll", &response(0x01)).is_err());
        let empty = Response {
            kind: CMD_ERASE_STATUS,
            payload: Vec::new(),
        };
        assert!(Xtw5Programmer::check_erase_stage("prepare", &empty).is_err());
    }

    #[test]
    fn maps_xtw5_metadata_for_nor_and_eeprom() {
        let db = ChipDatabase::bundled().unwrap();
        let nor = db.search("MX25L6473F", Some(ChipFamily::SpiNor));
        assert_eq!(nor.len(), 1);
        let params = Xtw5ChipParams::from_chip(nor[0], None).unwrap();
        assert_eq!(
            params,
            Xtw5ChipParams {
                family: FAMILY_SPI_NOR,
                voltage_code: 0,
                chip_para: 0,
                chip_para1: 0,
                page_size: 256,
                capacity: 8 * 1024 * 1024,
                erase_time_ms: 120_000,
            }
        );

        let eeprom = db.search("24C64", Some(ChipFamily::I2cEeprom));
        let chip = eeprom
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case("24C64"))
            .expect("24C64 in database");
        let params = Xtw5ChipParams::from_chip(chip, None).unwrap();
        assert_eq!(params.family, FAMILY_I2C_EEPROM);
        assert_eq!(params.chip_para, 1);
        assert_eq!(params.page_size, 32);
        assert_eq!(params.capacity, 8192);
        assert!((1_000..=600_000).contains(&params.erase_time_ms));
        assert_eq!(
            params.configure_payload(),
            vec![2, 0, 1, 0, 0x00, 0x20, 0x00, 0x00, 0x20, 0x00]
        );
    }

    #[test]
    fn vcc_override_replaces_only_the_039_voltage_byte() {
        let db = ChipDatabase::bundled().unwrap();
        let nor = db.search("MX25L6473F", Some(ChipFamily::SpiNor));
        let mut chip = nor[0].clone();
        let baseline = Xtw5ChipParams::from_chip(&chip, None).unwrap();
        assert_eq!(baseline.voltage_code, 0);

        for (vcc, code) in [(SpiVcc::V1_8, 1u8), (SpiVcc::V3_3, 0u8)] {
            let overridden = Xtw5ChipParams::from_chip(&chip, Some(vcc)).unwrap();
            assert_eq!(overridden.voltage_code, code);
            let mut payload = baseline.configure_payload();
            payload[1] = code;
            assert_eq!(overridden.configure_payload(), payload);
        }

        // An override must also work for a chip whose database voltage has no
        // direct XTW-5 code (debugging unsupported/misdetected chips).
        chip.voltage = Voltage::V2_5;
        chip.metadata.retain(|line| !line.starts_with("XTW5: "));
        assert!(Xtw5ChipParams::from_chip(&chip, None).is_err());
        assert_eq!(
            Xtw5ChipParams::from_chip(&chip, Some(SpiVcc::V1_8))
                .unwrap()
                .voltage_code,
            1
        );
        assert_eq!(SpiVcc::ALL, [SpiVcc::V1_8, SpiVcc::V3_3]);
    }

    #[test]
    fn md5_matches_known_vector() {
        let digest = md5(b"abc");
        assert_eq!(
            digest
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>(),
            "900150983cd24fb0d6963f7d28e17f72"
        );
    }

    #[test]
    fn extracts_iap_bin_from_container_and_pads_blocks() {
        let data_offset = 0x800usize;
        let data_len = 0x401usize;
        let mut container = vec![0u8; data_offset + data_len];
        container[0] = 0x03;
        container[1] = 0x69;
        container[6] = 2;
        container[7] = 1;
        container[0x80..0x87].copy_from_slice(b"iap.bin");
        container[0x80 + 26..0x80 + 29].copy_from_slice(&[0x00, 0x08, 0x00]);
        container[0x80 + 29..0x80 + 32].copy_from_slice(&[0x00, 0x04, 0x01]);
        for (i, byte) in container[data_offset..].iter_mut().enumerate() {
            *byte = (i & 0xff) as u8;
        }
        let payload = extract_iap_payload(&container).unwrap();
        assert_eq!(payload.len(), 0x800);
        assert_eq!(&payload[..data_len], &container[data_offset..]);
        assert!(payload[data_len..].iter().all(|&b| b == 0xFF));

        let mut bad = container.clone();
        bad[1] = 0;
        assert!(extract_iap_payload(&bad).is_err());

        let mut missing = container;
        missing[0x80..0x87].copy_from_slice(b"ver.bin");
        assert!(extract_iap_payload(&missing).is_err());
    }
}
