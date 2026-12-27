// SPDX-License-Identifier: GPL-3.0-or-later
//! Minpro-I programmer (Yaojie CH552G) over libusb-win32 (`libusb0.dll`).
//!
//! Minpro-I shares XTW100's `1fc8:300b` USB ID, strings and libusb-win32
//! driver, but uses a different endpoint layout and a big-endian command
//! packet layout. The endpoint layout is read from libusb-win32's cached
//! configuration descriptor, so no extra control traffic is sent while
//! identifying the device.
//!
//! Protocol notes from the vendor host (`MinproI.exe`, local reference only):
//! command packets are 64 bytes written to the command OUT endpoint; every
//! command produces one 64-byte response on the IN endpoint. The
//! `WinUSBComm` variant (IN `0x82`) sends multi-byte fields big-endian; the
//! `WinUSB1` variant (IN `0x81`) sends them little-endian. Read data streams
//! from the IN endpoint after `set address`; write data streams to the data
//! OUT endpoint in page chunks (minimum 64 bytes). SPI erase uses argument
//! `0x8000` at offset 26 and reports WIP in response byte 0; detect returns
//! `[0]=1` (SPI) with the JEDEC ID in bytes 1..4 or `[0]=2` for 24-series
//! EEPROM. RAW SPI command `00/0B` carries `B7h` (enter 4-byte address mode)
//! for chips larger than 16 MiB; hardware info `00/0C` returns fixed-width
//! fields at bytes 42..46 (hardware), 46..51 (firmware) and 51..64 (serial).
//!
//! The reference host's bootloader trigger `00/0D` followed by GD32 USB DFU
//! (`.xpro` files) is deliberately not implemented: the CH552G board uses
//! its own hardware-invoked WCH bootloader instead.

use crate::ch341a::DeviceEntry;
use crate::libusb0::{LIBUSB0_ERROR_TIMEDOUT, Libusb0Api, map_bulk_error};
use crate::yaojie::{ByteOrder, Layout, PID_YAOJIE, VID_YAOJIE, layout_of};
use omniprog_core::bus::{
    BusStats, MemoryDetection, Programmer, ProgrammerCapabilities, ProgrammerInfo,
};
use omniprog_core::control::{CancelToken, Phase, Progress};
use omniprog_core::error::{Error, Result};
use omniprog_core::model::{ChipFamily, ChipGeometry, ChipSpec};
use omniprog_core::range::ByteRange;
use std::ffi::{c_int, c_void};
use std::time::{Duration, Instant};

const PACKET_LEN: usize = 64;
const TRANSFER_TIMEOUT_MS: u64 = 5_000;
const RECOVER_TIMEOUT_MS: u64 = 1_000;

const CMD_SET_ADDRESS: [u8; 2] = [0x00, 0x05];
const CMD_CONFIGURE: [u8; 2] = [0x00, 0x07];
const CMD_DETECT: [u8; 2] = [0x00, 0x09];
const CMD_STATUS: [u8; 2] = [0x00, 0x0A];
const CMD_RAW_SPI: [u8; 2] = [0x00, 0x0B];
const CMD_HARDWARE_INFO: [u8; 2] = [0x00, 0x0C];
const CMD_ERASE: [u8; 2] = [0x01, 0x02];
const CMD_END: [u8; 2] = [0x01, 0x08];

/// Packet type byte: 0 = 25-series SPI, 1 = 24-series I2C EEPROM.
const TYPE_SPI: u8 = 0;
const TYPE_I2C: u8 = 1;
/// Raw SPI command packet marker at byte 2 (reference host uses `3`).
const RAW_SPI_PACKET_KIND: u8 = 3;
/// Enter 4-byte SPI address mode; sent via `00/0B` after configure for
/// chips larger than 16 MiB.
const SPI_ENTER_FOUR_BYTE_MODE: u8 = 0xB7;
/// Chips strictly larger than 16 MiB need 4-byte addressing.
const FOUR_BYTE_ADDRESS_THRESHOLD: u64 = 0x0100_0000;
/// Hardware-info response fields (reference TFORM6 offsets).
const HW_INFO_HARDWARE_RANGE: std::ops::Range<usize> = 42..46;
const HW_INFO_FIRMWARE_RANGE: std::ops::Range<usize> = 46..51;
const HW_INFO_SERIAL_RANGE: std::ops::Range<usize> = 51..64;
/// Erase argument for a whole-chip SPI erase (big-endian at offset 26).
const SPI_CHIP_ERASE_ARG: u16 = 0x8000;
/// 16-bit erase argument offset used by Minpro-I.
const ERASE_ARG_OFFSET: usize = 26;
/// Default firmware timing fields carried in configure/detect packets.
const SPI_DELAY: u16 = 1000;
const I2C_DELAY: u16 = 4000;
/// The vendor host defaults to speed index 0 from MinproI.ini.
const DEFAULT_SPEED_INDEX: u8 = 0;

/// Detect response byte 0.
const DETECT_SPI: u8 = 1;
const DETECT_I2C: u8 = 2;
const DETECT_UNKNOWN: u8 = 3;
const WIP_BIT: u8 = 0x01;

const ERASE_POLL_INTERVAL: Duration = Duration::from_millis(50);
const ERASE_MIN_NOMINAL_MS: u64 = 10_000;
const ERASE_MAX_NOMINAL_MS: u64 = 600_000;
const ERASE_TIMEOUT_MAX_MS: u64 = 900_000;
/// Match the reference host's 100 ms settle after 24-series writes.
const I2C_WRITE_SETTLE: Duration = Duration::from_millis(100);

/// 64-byte command packet; multi-byte fields use the layout's byte order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CommandPacket {
    bytes: [u8; PACKET_LEN],
    byte_order: ByteOrder,
}

impl CommandPacket {
    fn new(cmd: [u8; 2], byte_order: ByteOrder) -> Self {
        let mut bytes = [0u8; PACKET_LEN];
        bytes[0] = cmd[0];
        bytes[1] = cmd[1];
        Self { bytes, byte_order }
    }

    fn put_u16(&mut self, offset: usize, value: u16) {
        let encoded = match self.byte_order {
            ByteOrder::Big => value.to_be_bytes(),
            ByteOrder::Little => value.to_le_bytes(),
        };
        self.bytes[offset..offset + 2].copy_from_slice(&encoded);
    }

    fn put_u32(&mut self, offset: usize, value: u32) {
        let encoded = match self.byte_order {
            ByteOrder::Big => value.to_be_bytes(),
            ByteOrder::Little => value.to_le_bytes(),
        };
        self.bytes[offset..offset + 4].copy_from_slice(&encoded);
    }

    /// Fill the chip parameters the way configure/detect commands do.
    fn chip(mut self, params: &MinproIChipParams, speed_index: u8) -> Self {
        self.bytes[2] = params.kind;
        self.bytes[3] = params.subtype;
        self.put_u16(4, params.page_size);
        self.put_u16(6, params.delay);
        self.put_u32(8, params.size);
        self.put_u32(12, params.jedec_id);
        self.bytes[16] = speed_index;
        self.bytes[28] = params.special;
        self
    }

    /// Override the packet's size field with a start address.
    fn address(mut self, address: u32) -> Self {
        self.put_u32(8, address);
        self
    }

    /// 16-bit erase argument at packet offset 26.
    fn erase_arg(mut self, arg: u16) -> Self {
        self.put_u16(ERASE_ARG_OFFSET, arg);
        self
    }

    /// Reference raw SPI command (`00/0B`): byte 2 is fixed `3`, byte 3 is
    /// the TX length, bytes 4.. carry the SPI bytes.
    fn raw_spi(tx: &[u8], byte_order: ByteOrder) -> Result<Self> {
        if tx.is_empty() || tx.len() > PACKET_LEN - 4 {
            return Err(Error::InvalidArgument(format!(
                "Minpro-I raw SPI length {} is outside 1..={}",
                tx.len(),
                PACKET_LEN - 4
            )));
        }
        let mut packet = Self::new(CMD_RAW_SPI, byte_order);
        packet.bytes[2] = RAW_SPI_PACKET_KIND;
        packet.bytes[3] = tx.len() as u8;
        packet.bytes[4..4 + tx.len()].copy_from_slice(tx);
        Ok(packet)
    }
}

/// The reference database marks only EN25LF40 with the special byte at
/// packet offset 28.
fn special_flag(chip: &ChipSpec) -> u8 {
    u8::from(chip.name.trim().eq_ignore_ascii_case("EN25LF40"))
}

/// The Minpro-I database uses the same legacy SPI algorithm marker as
/// XTW100: SST25/SST26 and the old ST M25P parts are subtype 1.
fn legacy_subtype(name: &str) -> u8 {
    let upper = name.trim().to_ascii_uppercase();
    let legacy = upper.starts_with("SST25")
        || upper.starts_with("SST26")
        || ["M25P05A", "M25P10A", "M25P20", "M25P40", "M25P040"]
            .iter()
            .any(|base| upper.starts_with(base));
    u8::from(legacy)
}

/// Chip parameters encoded into configure/detect packets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MinproIChipParams {
    kind: u8,
    /// SPI: legacy algorithm flag; I2C: 1 = two-byte word address.
    subtype: u8,
    page_size: u16,
    delay: u16,
    size: u32,
    /// SPI JEDEC ID (manufacturer in bits 16..24); 0 for I2C.
    jedec_id: u32,
    /// Reference database special byte copied to packet offset 28.
    special: u8,
}

impl MinproIChipParams {
    fn from_chip(chip: &ChipSpec) -> Result<Self> {
        let (kind, subtype, page_size) = match &chip.geometry {
            ChipGeometry::SpiNor { page_size, .. } => {
                (TYPE_SPI, legacy_subtype(&chip.name), *page_size)
            }
            ChipGeometry::I2cEeprom {
                address_bytes,
                page_size,
                ..
            } => (TYPE_I2C, u8::from(*address_bytes > 1), *page_size),
            ChipGeometry::Microwire { .. } => {
                return Err(Error::Unsupported(format!(
                    "{}: Minpro-I 仅支持 25 系列 SPI 与 24 系列 I2C EEPROM",
                    chip.name
                )));
            }
            ChipGeometry::SpiNand { .. } => {
                return Err(Error::Unsupported(format!(
                    "{}: Minpro-I 不支持 SPI NAND",
                    chip.name
                )));
            }
            ChipGeometry::SpiEeprom25 { .. }
            | ChipGeometry::SpiEeprom95 { .. }
            | ChipGeometry::DataFlash45 { .. }
            | ChipGeometry::SwdArm { .. } => {
                return Err(Error::Unsupported(format!(
                    "{}: Minpro-I 暂不支持 {}",
                    chip.name,
                    chip.family.label()
                )));
            }
            ChipGeometry::Unsupported { reason } => {
                return Err(Error::Unsupported(reason.clone()));
            }
        };
        let page_size = u16::try_from(page_size).map_err(|_| {
            Error::Unsupported(format!(
                "{}: Minpro-I 页大小 {page_size} 超出 65535",
                chip.name
            ))
        })?;
        if page_size == 0 {
            return Err(Error::Unsupported(format!(
                "{}: Minpro-I 无法确定页大小",
                chip.name
            )));
        }
        // The reference database tops out at 256-byte pages for both SPI
        // NOR and 24-series EEPROM, and the CH552G firmware wedges when
        // configure receives a larger page size.
        const MAX_PAGE_SIZE: u16 = 256;
        if page_size > MAX_PAGE_SIZE {
            return Err(Error::Unsupported(format!(
                "{}: Minpro-I 固件页大小上限为 {MAX_PAGE_SIZE} 字节，当前为 {page_size}",
                chip.name
            )));
        }
        let size = u32::try_from(chip.size_bytes).map_err(|_| {
            Error::Unsupported(format!(
                "{}: Minpro-I 协议容量超出 32 位地址空间",
                chip.name
            ))
        })?;
        let jedec_id = match (kind, chip.jedec_id) {
            (TYPE_SPI, Some([maker, device, capacity])) => {
                (u32::from(maker) << 16) | (u32::from(device) << 8) | u32::from(capacity)
            }
            _ => 0,
        };
        Ok(Self {
            kind,
            subtype,
            page_size,
            delay: if kind == TYPE_SPI {
                SPI_DELAY
            } else {
                I2C_DELAY
            },
            size,
            jedec_id,
            special: if kind == TYPE_SPI {
                special_flag(chip)
            } else {
                0
            },
        })
    }

    fn io_chunk(&self) -> usize {
        usize::from(self.page_size).max(PACKET_LEN)
    }
}

fn probe_params(kind: u8, subtype: u8, page_size: u16, delay: u16, size: u32) -> MinproIChipParams {
    MinproIChipParams {
        kind,
        subtype,
        page_size,
        delay,
        size,
        jedec_id: 0,
        special: 0,
    }
}

/// The reference host enters 4-byte SPI address mode after configure when
/// the selected chip size is strictly larger than 16 MiB.
fn needs_four_byte_mode(params: &MinproIChipParams, chip: &ChipSpec) -> bool {
    params.kind == TYPE_SPI && chip.size_bytes > FOUR_BYTE_ADDRESS_THRESHOLD
}

fn hex_bytes(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Rough whole-chip erase duration: about 6 µs per byte, clamped to
/// 10 s … 10 min. Only used for progress and the poll timeout.
fn erase_nominal_ms(size_bytes: u64) -> u64 {
    size_bytes
        .saturating_mul(6)
        .div_ceil(1000)
        .clamp(ERASE_MIN_NOMINAL_MS, ERASE_MAX_NOMINAL_MS)
}

fn erase_timeout_ms(nominal_ms: u64) -> u64 {
    nominal_ms
        .saturating_mul(5)
        .div_ceil(2)
        .saturating_add(10_000)
        .min(ERASE_TIMEOUT_MAX_MS)
}

/// Round a byte count up to a whole USB packet.
fn packet_aligned(len: usize) -> usize {
    len.div_ceil(PACKET_LEN) * PACKET_LEN
}

struct Response {
    bytes: [u8; PACKET_LEN],
}

impl Response {
    fn raw_head(&self) -> String {
        hex_bytes(&self.bytes[..4])
    }
}

/// Fixed-width strings returned by command `00/0C`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct MinproIHardwareInfo {
    hardware_version: String,
    firmware_version: String,
    serial_number: String,
}

fn parse_info_field(bytes: &[u8]) -> String {
    // The reference host copies these as NUL-terminated C strings. Some
    // firmware leaves uninitialised bytes here, so reject a field containing
    // non-printable data instead of showing mojibake (or a bogus prefix such
    // as the "me" that happens to precede the garbage in one response).
    let end = bytes
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(bytes.len());
    let text = &bytes[..end];
    if !text.iter().all(|&byte| (0x20..=0x7e).contains(&byte)) {
        return String::new();
    }
    String::from_utf8_lossy(text).trim().to_string()
}

fn parse_hardware_info(response: &Response) -> MinproIHardwareInfo {
    MinproIHardwareInfo {
        hardware_version: parse_info_field(&response.bytes[HW_INFO_HARDWARE_RANGE]),
        firmware_version: parse_info_field(&response.bytes[HW_INFO_FIRMWARE_RANGE]),
        serial_number: parse_info_field(&response.bytes[HW_INFO_SERIAL_RANGE]),
    }
}

/// What one detect response says about the socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DetectOutcome {
    Spi([u8; 3]),
    I2c,
    Unknown,
    None,
}

fn parse_detect(response: &Response) -> DetectOutcome {
    match response.bytes[0] {
        DETECT_SPI => DetectOutcome::Spi([response.bytes[1], response.bytes[2], response.bytes[3]]),
        DETECT_I2C => DetectOutcome::I2c,
        DETECT_UNKNOWN => DetectOutcome::Unknown,
        _ => DetectOutcome::None,
    }
}

fn i2c_detection(raw: &str) -> MemoryDetection {
    MemoryDetection {
        family: ChipFamily::I2cEeprom,
        id: None,
        notes: vec![format!(
            "检测到 24 系列 EEPROM（原始响应 {raw}）；24 系列无标准 ID，请手动选择型号"
        )],
    }
}

fn no_chip_detection() -> MemoryDetection {
    MemoryDetection {
        family: ChipFamily::SpiNor,
        id: None,
        notes: vec!["未检测到芯片".into()],
    }
}

/// Enumerate Minpro-I devices bound to libusb-win32, excluding XTW100
/// devices that share the same VID/PID but have a different endpoint layout.
pub fn list_devices() -> Result<Vec<DeviceEntry>> {
    let api = Libusb0Api::load("Minpro-I")?;
    let matches = api.collect_matches(VID_YAOJIE, PID_YAOJIE)?;
    let matches: Vec<_> = matches
        .into_iter()
        .filter(|matched| matches!(layout_of(matched), Layout::MinproI { .. }))
        .collect();
    let mut out = Vec::with_capacity(matches.len());
    for (index, matched) in matches.iter().enumerate() {
        let layout = layout_of(matched);
        let endpoints = match layout {
            Layout::MinproI {
                cmd_out,
                data_out,
                in_ep,
                byte_order,
            } => format!(
                "cmd 0x{cmd_out:02X} / data 0x{data_out:02X} / in 0x{in_ep:02X} ({})",
                match byte_order {
                    ByteOrder::Big => "big-endian",
                    ByteOrder::Little => "little-endian",
                }
            ),
            _ => "unknown".into(),
        };
        out.push(DeviceEntry {
            index,
            id: matched.id.clone(),
            name: "Minpro-I".into(),
            detail: format!(
                "VID {:04x}:PID {:04x} via libusb0 (libusb-win32/libusb0.sys) · {endpoints}",
                matched.descriptor.id_vendor, matched.descriptor.id_product
            ),
        });
    }
    Ok(out)
}

/// Open and claim the first (or the indexed) Minpro-I.
pub fn open(index: Option<usize>) -> Result<Box<dyn Programmer>> {
    let wanted = index.unwrap_or(0);
    let mut last_err = None;
    for attempt in 0..3 {
        match open_once(wanted) {
            Ok(programmer) => return Ok(programmer),
            Err(err) => {
                let retryable = matches!(
                    err,
                    Error::Usb(_)
                        | Error::Timeout { .. }
                        | Error::Protocol(_)
                        | Error::DriverUnavailable { .. }
                );
                last_err = Some(err);
                if !retryable || attempt >= 2 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
    Err(last_err.unwrap_or_else(|| Error::Internal("Minpro-I open made no attempt".into())))
}

fn open_once(wanted: usize) -> Result<Box<dyn Programmer>> {
    let api = Libusb0Api::load("Minpro-I")?;
    let matches = api.collect_matches(VID_YAOJIE, PID_YAOJIE)?;
    let matches: Vec<_> = matches
        .into_iter()
        .filter(|matched| matches!(layout_of(matched), Layout::MinproI { .. }))
        .collect();
    let Some(matched) = matches.get(wanted) else {
        return Err(Error::DeviceNotFound(
            "Minpro-I (1fc8:300b, endpoints 82/02/01 or 81/01/02) not found via libusb0.sys".into(),
        ));
    };
    let Layout::MinproI {
        cmd_out,
        data_out,
        in_ep,
        byte_order,
    } = layout_of(matched)
    else {
        return Err(Error::DeviceNotFound(
            "1fc8:300b device is not in the Minpro-I endpoint layout".into(),
        ));
    };
    let handle = api.open_claimed(matched)?;
    let product = api
        .string_simple(handle, matched.descriptor.i_product)
        .unwrap_or_default();
    let mut detail = format!(
        "Minpro-I via libusb0/libusb-win32 · cmd 0x{cmd_out:02X} / data 0x{data_out:02X} / in 0x{in_ep:02X}"
    );
    if !product.is_empty() {
        detail.push_str(" · ");
        detail.push_str(&product);
    }
    let mut programmer = MinproIProgrammer {
        info: ProgrammerInfo {
            id: "minproi".into(),
            name: "Minpro-I".into(),
            detail,
            capabilities: ProgrammerCapabilities::MINPROI,
        },
        api,
        handle,
        cmd_out,
        data_out,
        in_ep,
        byte_order,
        started: Instant::now(),
        stats: BusStats::default(),
        fault: None,
    };
    programmer.resync();
    if let Ok(hardware) = programmer.query_hardware_info() {
        for (label, value) in [
            (" · 硬件 ", hardware.hardware_version),
            (" · 固件 ", hardware.firmware_version),
            (" · 序列号 ", hardware.serial_number),
        ] {
            if !value.is_empty() {
                programmer.info.detail.push_str(label);
                programmer.info.detail.push_str(&value);
            }
        }
    }
    Ok(Box::new(programmer))
}

/// Minpro-I session holding the claimed libusb-win32 interface.
pub struct MinproIProgrammer {
    info: ProgrammerInfo,
    api: Libusb0Api,
    handle: *mut c_void,
    cmd_out: u8,
    data_out: u8,
    in_ep: u8,
    byte_order: ByteOrder,
    started: Instant,
    stats: BusStats,
    /// Set when the device stopped answering END even after recovery.
    fault: Option<String>,
}

impl MinproIProgrammer {
    fn ensure_ready(&self) -> Result<()> {
        if self.fault.is_some() {
            return Err(self.fault_error());
        }
        if self.handle.is_null() {
            return Err(Error::DeviceNotFound("Minpro-I 已断开连接".into()));
        }
        Ok(())
    }

    fn fault_error(&self) -> Error {
        let reason = self.fault.as_deref().unwrap_or("设备无响应");
        Error::Usb(format!(
            "Minpro-I 会话已失效（{reason}）；请重新插拔编程器后重新连接"
        ))
    }

    fn set_fault(&mut self, reason: String) {
        if self.fault.is_none() {
            self.fault = Some(reason);
        }
    }

    fn close_handle(&mut self) {
        if !self.handle.is_null() {
            self.api.release_close(self.handle);
            self.handle = std::ptr::null_mut();
        }
    }

    fn transfer_error(&self, action: &'static str, code: c_int, timeout_ms: u64) -> Error {
        if code == LIBUSB0_ERROR_TIMEDOUT {
            Error::Timeout {
                phase: action,
                timeout_ms,
            }
        } else {
            map_bulk_error(&self.api, code)
        }
    }

    fn bulk_out(&mut self, endpoint: u8, data: &[u8], timeout_ms: u64) -> Result<usize> {
        let len = c_int::try_from(data.len())
            .map_err(|_| Error::InvalidArgument("Minpro-I 传输长度超出上限".into()))?;
        let rc = unsafe {
            (self.api.bulk_write)(
                self.handle,
                c_int::from(endpoint),
                data.as_ptr().cast_mut().cast(),
                len,
                timeout_ms as c_int,
            )
        };
        if rc < 0 {
            return Err(self.transfer_error("Minpro-I USB 批量输出", rc, timeout_ms));
        }
        self.stats.usb_transfers += 1;
        self.stats.bytes_out += rc as u64;
        Ok(rc as usize)
    }

    /// Bulk IN transfer; `buf.len()` must be a positive multiple of 64.
    fn bulk_in(&mut self, buf: &mut [u8], timeout_ms: u64) -> Result<usize> {
        debug_assert!(!buf.is_empty() && buf.len().is_multiple_of(PACKET_LEN));
        let len = c_int::try_from(buf.len())
            .map_err(|_| Error::InvalidArgument("Minpro-I 传输长度超出上限".into()))?;
        let rc = unsafe {
            (self.api.bulk_read)(
                self.handle,
                c_int::from(self.in_ep),
                buf.as_mut_ptr().cast(),
                len,
                timeout_ms as c_int,
            )
        };
        if rc < 0 {
            return Err(self.transfer_error("Minpro-I USB 批量输入", rc, timeout_ms));
        }
        self.stats.usb_transfers += 1;
        self.stats.bytes_in += rc as u64;
        Ok(rc as usize)
    }

    /// Send one command packet and collect its single 64-byte response.
    fn command(&mut self, packet: CommandPacket, timeout_ms: u64) -> Result<Response> {
        let written = self.bulk_out(self.cmd_out, &packet.bytes, timeout_ms)?;
        if written != PACKET_LEN {
            return Err(Error::Usb(format!(
                "Minpro-I 命令只写出 {written} 字节（应为 {PACKET_LEN}）"
            )));
        }
        let mut bytes = [0u8; PACKET_LEN];
        let read = self.bulk_in(&mut bytes, timeout_ms)?;
        if read != PACKET_LEN {
            return Err(Error::Protocol(format!(
                "Minpro-I 命令响应只有 {read} 字节（应为 {PACKET_LEN}）"
            )));
        }
        self.stats.transactions += 1;
        Ok(Response { bytes })
    }

    fn configure(&mut self, params: &MinproIChipParams) -> Result<()> {
        self.command(
            CommandPacket::new(CMD_CONFIGURE, self.byte_order).chip(params, DEFAULT_SPEED_INDEX),
            TRANSFER_TIMEOUT_MS,
        )
        .map(|_| ())
    }

    fn set_address(&mut self, address: u32) -> Result<()> {
        self.command(
            CommandPacket::new(CMD_SET_ADDRESS, self.byte_order).address(address),
            TRANSFER_TIMEOUT_MS,
        )
        .map(|_| ())
    }

    fn chip_status(&mut self) -> Result<u8> {
        let response = self.command(
            CommandPacket::new(CMD_STATUS, self.byte_order),
            TRANSFER_TIMEOUT_MS,
        )?;
        Ok(response.bytes[0])
    }

    fn end_session(&mut self) -> Result<()> {
        self.command(
            CommandPacket::new(CMD_END, self.byte_order),
            TRANSFER_TIMEOUT_MS,
        )
        .map(|_| ())
    }

    /// Send `00/0B` raw SPI command with 1..=60 TX bytes.
    fn raw_spi_command(&mut self, tx: &[u8]) -> Result<Response> {
        let packet = CommandPacket::raw_spi(tx, self.byte_order)?;
        self.command(packet, TRANSFER_TIMEOUT_MS)
    }

    /// Send the SPI `B7h` command to switch a >16 MiB chip into 4-byte
    /// address mode, matching the reference host's read/write/verify/blank
    /// paths.
    fn enter_four_byte_mode(&mut self) -> Result<()> {
        self.raw_spi_command(&[SPI_ENTER_FOUR_BYTE_MODE])
            .map(|_| ())
    }

    /// Query hardware/firmware/serial fields via `00/0C`.
    fn query_hardware_info(&mut self) -> Result<MinproIHardwareInfo> {
        let response = self.command(
            CommandPacket::new(CMD_HARDWARE_INFO, self.byte_order),
            TRANSFER_TIMEOUT_MS,
        )?;
        Ok(parse_hardware_info(&response))
    }

    /// Clear a wedged pipe: reset the three endpoints, drop stale packets
    /// and make sure END is answered again.
    fn recover(&mut self) -> Result<()> {
        let mut notes = Vec::new();
        for endpoint in [self.in_ep, self.cmd_out, self.data_out] {
            let rc = unsafe { (self.api.clear_halt)(self.handle, c_int::from(endpoint)) };
            if rc != 0 {
                let detail = self.api.error_text();
                let note = if detail.is_empty() {
                    format!("端点 0x{endpoint:02X} 复位失败（错误码 {rc}）")
                } else {
                    format!("端点 0x{endpoint:02X} 复位失败（错误码 {rc}）：{detail}")
                };
                notes.push(note);
            }
        }
        let mut stale = [0u8; PACKET_LEN];
        for _ in 0..16 {
            match self.bulk_in(&mut stale, 100) {
                Ok(_) => continue,
                Err(Error::Timeout { .. }) => break,
                Err(err) => {
                    notes.push(format!("残留数据读取失败：{err}"));
                    break;
                }
            }
        }
        if let Err(err) = self.command(
            CommandPacket::new(CMD_END, self.byte_order),
            RECOVER_TIMEOUT_MS,
        ) {
            let reason = if notes.is_empty() {
                format!("END 命令无响应：{err}")
            } else {
                format!("{}；END 命令无响应：{err}", notes.join("；"))
            };
            self.set_fault(reason);
            return Err(self.fault_error());
        }
        self.fault = None;
        Ok(())
    }

    /// Drop stale response packets left by an earlier host session.
    fn resync(&mut self) {
        let mut stale = [0u8; PACKET_LEN];
        for _ in 0..16 {
            if self.bulk_in(&mut stale, 50).is_err() {
                break;
            }
        }
        self.fault = None;
    }

    /// End the session after `result`. A failed END triggers pipe recovery.
    fn finish<T>(&mut self, result: Result<T>) -> Result<T> {
        let ended = self.end_session();
        match (result, ended) {
            (Ok(value), Ok(())) => Ok(value),
            (Ok(value), Err(_)) => self.recover().map(|_| value),
            (Err(err), ended) => {
                if ended.is_err() {
                    let _ = self.recover();
                }
                Err(err)
            }
        }
    }

    fn read_range(
        &mut self,
        chip: &ChipSpec,
        range: ByteRange,
        cancel: &CancelToken,
        phase: Phase,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<Vec<u8>> {
        let params = MinproIChipParams::from_chip(chip)?;
        range.validate(chip.size_bytes, "Minpro-I read")?;
        let start = u32::try_from(range.offset)
            .map_err(|_| Error::InvalidArgument("Minpro-I 读取起始地址超出 32 位".into()))?;
        let chunk = params.io_chunk();
        let result = (|| -> Result<Vec<u8>> {
            self.configure(&params)?;
            if needs_four_byte_mode(&params, chip) {
                self.enter_four_byte_mode()?;
            }
            self.set_address(start)?;
            let mut out = Vec::with_capacity(range.len as usize);
            let mut done = 0u64;
            while done < range.len {
                cancel.checkpoint()?;
                let wanted = (range.len - done).min(chunk as u64) as usize;
                let mut collected = Vec::with_capacity(wanted);
                while collected.len() < wanted {
                    let remaining = wanted - collected.len();
                    let mut buf = vec![0u8; packet_aligned(remaining)];
                    let got = self.bulk_in(&mut buf, TRANSFER_TIMEOUT_MS)?;
                    if got == 0 {
                        let at = range.offset + done + collected.len() as u64;
                        return Err(Error::Protocol(format!(
                            "Minpro-I 读取 0x{at:X} 处未收到数据"
                        )));
                    }
                    let take = got.min(remaining);
                    collected.extend_from_slice(&buf[..take]);
                }
                out.extend_from_slice(&collected);
                done += wanted as u64;
                progress(Progress::new(phase, done, range.len));
            }
            Ok(out)
        })();
        self.finish(result)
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
                "Minpro-I write data length {} does not match range length {}",
                data.len(),
                range.len
            )));
        }
        if range.len == 0 {
            return Ok(());
        }
        let params = MinproIChipParams::from_chip(chip)?;
        range.validate(chip.size_bytes, "Minpro-I write")?;
        let page_size = u64::from(params.page_size);
        let aligned_start = range.offset / page_size * page_size;
        let target_end = range.end().ok_or_else(|| {
            Error::InvalidArgument("Minpro-I range offset + length overflows u64".into())
        })?;
        let aligned_end = target_end.div_ceil(page_size) * page_size;
        if aligned_end > chip.size_bytes {
            return Err(Error::InvalidArgument(format!(
                "Minpro-I page-aligned write ends at 0x{aligned_end:X}, beyond chip size 0x{:X}",
                chip.size_bytes
            )));
        }
        let aligned_len = aligned_end - aligned_start;
        let aligned_range = ByteRange::new(aligned_start, aligned_len);
        let start = u32::try_from(aligned_start)
            .map_err(|_| Error::InvalidArgument("Minpro-I 写入起始地址超出 32 位".into()))?;

        // The firmware programs whole pages. For SPI NOR, expanding the
        // write to page boundaries with 0xFF is harmless (programming only
        // clears 1 bits); for I2C EEPROM, preserve bytes outside `range` by
        // reading the aligned pages back and merging before programming.
        let aligned_data = if params.kind == TYPE_SPI {
            let mut buf = vec![0xFFu8; aligned_len as usize];
            let dst = (range.offset - aligned_start) as usize;
            buf[dst..dst + data.len()].copy_from_slice(data);
            buf
        } else if aligned_range == range {
            data.to_vec()
        } else {
            cancel.checkpoint()?;
            let mut existing =
                self.read_range(chip, aligned_range, cancel, phase, &mut |_progress| {})?;
            let dst = (range.offset - aligned_start) as usize;
            existing[dst..dst + data.len()].copy_from_slice(data);
            existing
        };
        let chunk = params.io_chunk();

        let result = (|| -> Result<()> {
            self.configure(&params)?;
            if needs_four_byte_mode(&params, chip) {
                self.enter_four_byte_mode()?;
            }
            self.set_address(start)?;
            let mut done = 0usize;
            while done < aligned_data.len() {
                cancel.check()?;
                let end = (done + chunk).min(aligned_data.len());
                let wanted = end - done;
                let mut written = 0usize;
                while written < wanted {
                    let count = self.bulk_out(
                        self.data_out,
                        &aligned_data[done + written..end],
                        TRANSFER_TIMEOUT_MS,
                    )?;
                    if count == 0 {
                        let at = aligned_start + (done + written) as u64;
                        return Err(Error::Protocol(format!(
                            "Minpro-I 写入 0x{at:X} 处无法继续写出数据"
                        )));
                    }
                    written += count;
                }
                done = end;
                self.stats.transactions += 1;
                let target_done = ((done as u64) * range.len / aligned_len).min(range.len);
                progress(Progress::new(phase, target_done, range.len));
            }
            if params.kind == TYPE_I2C {
                self.delay(I2C_WRITE_SETTLE);
            }
            Ok(())
        })();
        self.finish(result)
    }

    fn erase_spi_chip(
        &mut self,
        chip: &ChipSpec,
        params: &MinproIChipParams,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<()> {
        let nominal_ms = erase_nominal_ms(chip.size_bytes);
        let timeout_ms = erase_timeout_ms(nominal_ms);
        let result = (|| -> Result<()> {
            self.configure(params)?;
            self.command(
                CommandPacket::new(CMD_ERASE, self.byte_order).erase_arg(SPI_CHIP_ERASE_ARG),
                TRANSFER_TIMEOUT_MS,
            )?;
            let total = chip.size_bytes;
            let started = Instant::now();
            loop {
                cancel.check()?;
                self.delay(ERASE_POLL_INTERVAL);
                if self.chip_status()? & WIP_BIT == 0 {
                    progress(Progress::new(Phase::Erasing, total, total));
                    return Ok(());
                }
                let elapsed_ms = started.elapsed().as_millis() as u64;
                let estimated_ms = elapsed_ms.min(nominal_ms.saturating_sub(1));
                let done = total
                    .saturating_mul(estimated_ms)
                    .checked_div(nominal_ms)
                    .unwrap_or(0)
                    .min(total.saturating_sub(1));
                progress(Progress {
                    phase: Phase::Erasing,
                    done,
                    total,
                    message: Some("按芯片容量估算擦除进度".into()),
                    offset: None,
                    segment: None,
                });
                if started.elapsed() >= Duration::from_millis(timeout_ms) {
                    return Err(Error::Timeout {
                        phase: "Minpro-I erase poll",
                        timeout_ms,
                    });
                }
            }
        })();
        self.finish(result)
    }

    /// The reference host erases 24-series EEPROMs by sending one erase
    /// command per page with the page start address in the 16-bit argument.
    fn erase_i2c(
        &mut self,
        chip: &ChipSpec,
        params: &MinproIChipParams,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<()> {
        let page = u64::from(params.page_size);
        let total = chip.size_bytes;
        if total > 0x1_0000 {
            return Err(Error::Unsupported(format!(
                "{}: Minpro-I 24 系列整片擦除参数为 16 位，容量 0x{total:X} 超过 64 KiB；请使用范围擦除",
                chip.name
            )));
        }
        let result = (|| -> Result<()> {
            self.configure(params)?;
            let mut address = 0u64;
            while address < total {
                cancel.checkpoint()?;
                self.command(
                    CommandPacket::new(CMD_ERASE, self.byte_order).erase_arg(address as u16),
                    TRANSFER_TIMEOUT_MS,
                )?;
                address = address.saturating_add(page);
                progress(Progress::new(Phase::Erasing, address.min(total), total));
            }
            Ok(())
        })();
        self.finish(result)
    }

    /// One detection probe followed by END, like the reference detect
    /// button.
    fn detect_probe(&mut self, probe: &MinproIChipParams) -> Result<Response> {
        let packet =
            CommandPacket::new(CMD_DETECT, self.byte_order).chip(probe, DEFAULT_SPEED_INDEX);
        let result = self.command(packet, TRANSFER_TIMEOUT_MS);
        self.finish(result)
    }

    fn detect(&mut self) -> Result<MemoryDetection> {
        // 25-series probe first: modern algorithm, then the legacy
        // SST25/SST26/M25P subtype used by the reference database.
        let mut unknown_raw = None;
        for subtype in [0u8, 1] {
            let spi = probe_params(TYPE_SPI, subtype, 256, SPI_DELAY, 16 << 20);
            let response = self.detect_probe(&spi)?;
            let raw = response.raw_head();
            match parse_detect(&response) {
                DetectOutcome::Spi(id) => {
                    return Ok(MemoryDetection {
                        family: ChipFamily::SpiNor,
                        id: Some(id.to_vec()),
                        notes: Vec::new(),
                    });
                }
                DetectOutcome::Unknown => {
                    if unknown_raw.is_none() {
                        unknown_raw = Some(raw);
                    }
                }
                DetectOutcome::I2c => return Ok(i2c_detection(&raw)),
                DetectOutcome::None => {}
            }
        }
        if let Some(raw) = unknown_raw {
            return Ok(MemoryDetection {
                family: ChipFamily::SpiNor,
                id: None,
                notes: vec![format!(
                    "芯片返回未知 ID 状态（检测状态 3，原始响应 {raw}），请手动选择型号"
                )],
            });
        }
        // 24-series probe: one-byte word address first, then two-byte.
        for (subtype, page_size, size) in [(0u8, 8u16, 2_048u32), (1, 32, 65_536)] {
            let probe = probe_params(TYPE_I2C, subtype, page_size, I2C_DELAY, size);
            let response = self.detect_probe(&probe)?;
            let raw = response.raw_head();
            match parse_detect(&response) {
                DetectOutcome::I2c => return Ok(i2c_detection(&raw)),
                DetectOutcome::Spi(_) | DetectOutcome::Unknown => {
                    return Ok(MemoryDetection {
                        family: ChipFamily::SpiNor,
                        id: None,
                        notes: vec![format!(
                            "检测状态异常（24 系列探测返回 {raw}），请手动选择型号"
                        )],
                    });
                }
                DetectOutcome::None => {}
            }
        }
        Ok(no_chip_detection())
    }
}

impl Drop for MinproIProgrammer {
    fn drop(&mut self) {
        self.close_handle();
    }
}

impl Programmer for MinproIProgrammer {
    fn info(&self) -> &ProgrammerInfo {
        &self.info
    }

    fn supports_memory_ops(&self) -> bool {
        true
    }

    fn detect_memory(&mut self) -> Result<MemoryDetection> {
        self.ensure_ready()?;
        self.detect()
    }

    fn read_memory(
        &mut self,
        chip: &ChipSpec,
        range: ByteRange,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<Vec<u8>> {
        self.ensure_ready()?;
        if range.len == 0 {
            return Ok(Vec::new());
        }
        self.read_range(chip, range, cancel, Phase::Reading, progress)
    }

    fn write_memory(
        &mut self,
        chip: &ChipSpec,
        range: ByteRange,
        data: &[u8],
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<()> {
        self.ensure_ready()?;
        self.write_range(chip, range, data, cancel, Phase::Programming, progress)
    }

    fn erase_memory(
        &mut self,
        chip: &ChipSpec,
        range: ByteRange,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<()> {
        self.ensure_ready()?;
        if range.len == 0 {
            return Ok(());
        }
        let params = MinproIChipParams::from_chip(chip)?;
        if params.kind == TYPE_SPI {
            if range.offset == 0 && range.len == chip.size_bytes {
                return self.erase_spi_chip(chip, &params, cancel, progress);
            }
            // The firmware only exposes whole-chip erase. Fall back to
            // writing 0xFF over the requested range with a whole-chip RMW:
            // keep the rest of the chip in host memory, erase the chip, then
            // program back every non-0xFF page run. Page alignment preserves
            // bytes outside the requested range.
            let full = ByteRange::new(0, chip.size_bytes);
            let mut image = self.read_range(chip, full, cancel, Phase::Reading, &mut |_| {})?;
            let start = usize::try_from(range.offset).map_err(|_| {
                Error::InvalidArgument("Minpro-I erase range offset overflow".into())
            })?;
            let end = usize::try_from(range.offset + range.len)
                .map_err(|_| Error::InvalidArgument("Minpro-I erase range end overflow".into()))?;
            if end > image.len() {
                return Err(Error::InvalidArgument(
                    "Minpro-I erase range exceeds chip size".into(),
                ));
            }
            image[start..end].fill(0xFF);
            self.erase_spi_chip(chip, &params, cancel, &mut |_| {})?;
            let page = usize::from(params.page_size);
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
            return Ok(());
        }
        if range.offset == 0 && range.len == chip.size_bytes {
            return self.erase_i2c(chip, &params, cancel, progress);
        }
        // The firmware erase command takes a page address, so a partial
        // 24-series erase writes 0xFF over the range instead; write_range
        // page-aligns and read-modify-writes boundary pages so bytes outside
        // the requested range are preserved.
        let blank = vec![0xFFu8; range.len as usize];
        self.write_range(chip, range, &blank, cancel, Phase::Erasing, progress)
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
        self.close_handle();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omniprog_core::model::{EraseMap, FourByteStyle, I2cHighAddress, NorAddressing, Voltage};

    fn test_chip(
        name: &str,
        size_bytes: u64,
        jedec_id: Option<[u8; 3]>,
        geometry: ChipGeometry,
    ) -> ChipSpec {
        ChipSpec {
            id: 0,
            family: ChipFamily::SpiNor,
            manufacturer: "TEST".into(),
            name: name.into(),
            size_bytes,
            voltage: Voltage::V3_3,
            jedec_id,
            raw_algorithm: 0,
            speed_factor: 0,
            geometry,
            writable: true,
            source: "test".into(),
            metadata: Vec::new(),
        }
    }

    fn nor_chip(name: &str, size_bytes: u64, jedec_id: [u8; 3]) -> ChipSpec {
        test_chip(
            name,
            size_bytes,
            Some(jedec_id),
            ChipGeometry::SpiNor {
                page_size: 256,
                addressing: NorAddressing::ThreeByte,
                erase_map: EraseMap::uniform(size_bytes, 4096).unwrap(),
                erase_ops: Vec::new(),
                chip_erase: true,
            },
        )
    }

    #[test]
    fn spi_packet_fields_are_big_endian() {
        let chip = nor_chip("W25Q16", 2 * 1024 * 1024, [0xEF, 0x40, 0x15]);
        let params = MinproIChipParams::from_chip(&chip).unwrap();
        let packet = CommandPacket::new(CMD_CONFIGURE, ByteOrder::Big).chip(&params, 0);
        assert_eq!(&packet.bytes[0..2], &[0x00, 0x07]);
        assert_eq!(packet.bytes[2], 0);
        assert_eq!(packet.bytes[3], 0);
        assert_eq!(&packet.bytes[4..6], &[0x01, 0x00]); // page 256
        assert_eq!(&packet.bytes[6..8], &[0x03, 0xE8]); // delay 1000
        assert_eq!(&packet.bytes[8..12], &[0x00, 0x20, 0x00, 0x00]); // size
        assert_eq!(&packet.bytes[12..16], &[0x00, 0xEF, 0x40, 0x15]); // JEDEC
        assert_eq!(packet.bytes[16], 0);
        assert_eq!(packet.bytes[28], 0);
        assert!(packet.bytes[17..].iter().all(|&b| b == 0));
    }

    #[test]
    fn packet_fields_follow_layout_byte_order() {
        let chip = nor_chip("W25Q16", 2 * 1024 * 1024, [0xEF, 0x40, 0x15]);
        let params = MinproIChipParams::from_chip(&chip).unwrap();
        let packet = CommandPacket::new(CMD_CONFIGURE, ByteOrder::Little).chip(&params, 0);
        assert_eq!(&packet.bytes[4..6], &[0x00, 0x01]); // page 256 LE
        assert_eq!(&packet.bytes[6..8], &[0xE8, 0x03]); // delay 1000 LE
        assert_eq!(&packet.bytes[8..12], &[0x00, 0x00, 0x20, 0x00]); // size
        assert_eq!(&packet.bytes[12..16], &[0x15, 0x40, 0xEF, 0x00]); // JEDEC
        let set = CommandPacket::new(CMD_SET_ADDRESS, ByteOrder::Little).address(0x00123456);
        assert_eq!(&set.bytes[8..12], &[0x56, 0x34, 0x12, 0x00]);
        let erase = CommandPacket::new(CMD_ERASE, ByteOrder::Little).erase_arg(SPI_CHIP_ERASE_ARG);
        assert_eq!(&erase.bytes[26..28], &[0x00, 0x80]);
    }

    #[test]
    fn set_address_and_erase_argument_are_big_endian() {
        let set = CommandPacket::new(CMD_SET_ADDRESS, ByteOrder::Big).address(0x00123456);
        assert_eq!(&set.bytes[8..12], &[0x00, 0x12, 0x34, 0x56]);
        let erase = CommandPacket::new(CMD_ERASE, ByteOrder::Big).erase_arg(SPI_CHIP_ERASE_ARG);
        assert_eq!(&erase.bytes[26..28], &[0x80, 0x00]);
    }

    #[test]
    fn special_flag_marks_en25lf40_at_offset_28() {
        let special = nor_chip("EN25LF40", 512 * 1024, [0x1C, 0x31, 0x13]);
        let params = MinproIChipParams::from_chip(&special).unwrap();
        assert_eq!(params.special, 1);
        let packet = CommandPacket::new(CMD_CONFIGURE, ByteOrder::Big).chip(&params, 0);
        assert_eq!(packet.bytes[28], 1);
        let normal = nor_chip("EN25Q40", 512 * 1024, [0x1C, 0x30, 0x13]);
        assert_eq!(MinproIChipParams::from_chip(&normal).unwrap().special, 0);
    }

    #[test]
    fn raw_spi_packet_uses_reference_layout() {
        let enter = CommandPacket::raw_spi(&[SPI_ENTER_FOUR_BYTE_MODE], ByteOrder::Big).unwrap();
        assert_eq!(&enter.bytes[..5], &[0x00, 0x0B, 3, 1, 0xB7]);
        assert!(enter.bytes[5..].iter().all(|&b| b == 0));
        let id = CommandPacket::raw_spi(&[0x9F, 0xFF, 0xFF, 0xFF], ByteOrder::Little).unwrap();
        assert_eq!(&id.bytes[..8], &[0x00, 0x0B, 3, 4, 0x9F, 0xFF, 0xFF, 0xFF]);
        assert!(CommandPacket::raw_spi(&[], ByteOrder::Big).is_err());
        assert!(CommandPacket::raw_spi(&[0u8; 61], ByteOrder::Big).is_err());
    }

    #[test]
    fn hardware_info_parsing_uses_fixed_field_ranges() {
        let mut resp = Response { bytes: [0; 64] };
        resp.bytes[42..46].copy_from_slice(b"V1.0");
        resp.bytes[46..51].copy_from_slice(b"V1.00");
        resp.bytes[51..62].copy_from_slice(b"A0123456789");
        assert_eq!(
            parse_hardware_info(&resp),
            MinproIHardwareInfo {
                hardware_version: "V1.0".into(),
                firmware_version: "V1.00".into(),
                serial_number: "A0123456789".into(),
            }
        );
        let mut spaced = Response { bytes: [0; 64] };
        spaced.bytes[42..46].copy_from_slice(b"V1.1");
        spaced.bytes[46..51].copy_from_slice(b"V2.0 ");
        spaced.bytes[51..64].copy_from_slice(b"SN-1234\0xxxxx");
        let info = parse_hardware_info(&spaced);
        assert_eq!(info.hardware_version, "V1.1");
        assert_eq!(info.firmware_version, "V2.0");
        assert_eq!(info.serial_number, "SN-1234");

        // Observed from stock Minpro-I firmware: 0x0C returns uninitialised
        // bytes in all three fields rather than empty strings.
        let mut garbage = Response { bytes: [0; 64] };
        garbage.bytes[42..46].copy_from_slice(&[0x7f, 0x7f, 0x7f, 0x57]);
        garbage.bytes[46..51].copy_from_slice(&[0xff, 0x7d, 0x7f, 0x7f, 0x77]);
        garbage.bytes[51..64].copy_from_slice(&[
            0x6d, 0x65, 0x7f, 0x77, 0x7b, 0x7f, 0x7d, 0x7f, 0x75, 0x55, 0x07, 0x07, 0xbd,
        ]);
        assert_eq!(
            parse_hardware_info(&garbage),
            MinproIHardwareInfo::default()
        );
    }

    #[test]
    fn four_byte_mode_only_for_spi_over_16_mib() {
        let sp = probe_params(TYPE_SPI, 0, 256, SPI_DELAY, 0);
        let i2c = probe_params(TYPE_I2C, 1, 64, I2C_DELAY, 0);
        let chip_16 = test_chip(
            "BIG16",
            0x0100_0000,
            Some([0xEF, 0x40, 0x19]),
            ChipGeometry::SpiNor {
                page_size: 256,
                addressing: NorAddressing::FourByte(FourByteStyle::Standard),
                erase_map: EraseMap::uniform(0x0100_0000, 0x0100_0000).unwrap(),
                erase_ops: Vec::new(),
                chip_erase: true,
            },
        );
        let chip_32 = test_chip(
            "BIG32",
            0x0200_0000,
            Some([0xEF, 0x40, 0x20]),
            ChipGeometry::SpiNor {
                page_size: 256,
                addressing: NorAddressing::FourByte(FourByteStyle::Standard),
                erase_map: EraseMap::uniform(0x0200_0000, 0x0200_0000).unwrap(),
                erase_ops: Vec::new(),
                chip_erase: true,
            },
        );
        assert!(!needs_four_byte_mode(&sp, &chip_16));
        assert!(needs_four_byte_mode(&sp, &chip_32));
        assert!(!needs_four_byte_mode(&i2c, &chip_32));
    }

    #[test]
    fn i2c_packet_uses_address_mode_subtype() {
        let chip = test_chip(
            "AT24C256",
            32768,
            None,
            ChipGeometry::I2cEeprom {
                address_bytes: 2,
                page_size: 64,
                device_address_mask: 0,
                high_address: I2cHighAddress::None,
            },
        );
        let params = MinproIChipParams::from_chip(&chip).unwrap();
        assert_eq!(params.kind, TYPE_I2C);
        assert_eq!(params.subtype, 1);
        assert_eq!(params.jedec_id, 0);
        assert_eq!(params.special, 0);
        assert_eq!(&params.page_size.to_be_bytes(), &[0x00, 0x40]);
        assert_eq!(&params.delay.to_be_bytes(), &[0x0F, 0xA0]);
    }

    #[test]
    fn legacy_subtype_follows_reference_database() {
        assert_eq!(legacy_subtype("SST25VF016B"), 1);
        assert_eq!(legacy_subtype("SST26VF032"), 1);
        assert_eq!(legacy_subtype("M25P40"), 1);
        assert_eq!(legacy_subtype("W25Q16"), 0);
        assert_eq!(legacy_subtype("AT25DF081A"), 0);
    }

    #[test]
    fn detect_response_decoding_uses_status_byte_zero() {
        let mut resp = Response { bytes: [0; 64] };
        resp.bytes[..4].copy_from_slice(&[1, 0xEF, 0x40, 0x15]);
        assert_eq!(parse_detect(&resp), DetectOutcome::Spi([0xEF, 0x40, 0x15]));
        resp.bytes[0] = 2;
        assert_eq!(parse_detect(&resp), DetectOutcome::I2c);
        resp.bytes[0] = 3;
        assert_eq!(parse_detect(&resp), DetectOutcome::Unknown);
        resp.bytes[0] = 0;
        assert_eq!(parse_detect(&resp), DetectOutcome::None);
    }

    #[test]
    fn chunks_are_at_least_one_usb_packet() {
        let spi = probe_params(TYPE_SPI, 0, 256, SPI_DELAY, 1 << 20);
        assert_eq!(spi.io_chunk(), 256);
        let small = probe_params(TYPE_I2C, 0, 8, I2C_DELAY, 128);
        assert_eq!(small.io_chunk(), 64);
    }
}
