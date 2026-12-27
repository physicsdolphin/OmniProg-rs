// SPDX-License-Identifier: GPL-3.0-or-later
//! XTW100 / XTW100PRO programmer (Yaojie, 2014; STM32F103C8T6) over
//! libusb-win32 (`libusb0.dll`).
//!
//! The firmware runs the 25-series SPI and 24-series I2C protocols itself.
//! The host sends 64-byte command packets to bulk OUT 0x04, streams write
//! data to bulk OUT 0x05 and receives read data plus exactly one 64-byte
//! response packet per command (including END) on bulk IN 0x85. Two rules
//! were established on hardware and are enforced here: every command's
//! response is collected before the next command, and bulk IN request
//! lengths are always positive multiples of 64 bytes.
//!
//! Each operation follows the reference software's session:
//! configure → set address → data → END (0x01/0x08). The claimed interface
//! stays open between sessions.

use crate::ch341a::DeviceEntry;
use crate::libusb0::{LIBUSB0_ERROR_TIMEDOUT, Libusb0Api, map_bulk_error};
use crate::yaojie::{Layout, PID_YAOJIE, VID_YAOJIE, layout_of};
use omniprog_core::bus::{
    BusStats, MemoryDetection, Programmer, ProgrammerCapabilities, ProgrammerInfo, SpiSpeed,
    SpiTrainingResult,
};
use omniprog_core::control::{CancelToken, Phase, Progress};
use omniprog_core::error::{Error, Result};
use omniprog_core::model::{ChipFamily, ChipGeometry, ChipSpec};
use omniprog_core::range::ByteRange;
use omniprog_core::training::host_train_spi_speed;
use std::ffi::{c_int, c_void};
use std::time::{Duration, Instant};

const VID_XTW100: u16 = VID_YAOJIE;
const PID_XTW100: u16 = PID_YAOJIE;
/// Command packets.
const EP_CMD: u8 = 0x04;
/// Write data stream.
const EP_DATA_OUT: u8 = 0x05;
/// Read data stream and command responses.
const EP_IN: u8 = 0x85;

const PACKET_LEN: usize = 64;
/// Bulk IN request size while streaming.
const READ_CHUNK: usize = 4096;
const TRANSFER_TIMEOUT_MS: u64 = 3_000;
const RECOVER_TIMEOUT_MS: u64 = 1_000;

const CMD_SET_ADDRESS: [u8; 2] = [0x00, 0x05];
const CMD_CONFIGURE: [u8; 2] = [0x00, 0x07];
const CMD_DETECT: [u8; 2] = [0x00, 0x09];
const CMD_STATUS: [u8; 2] = [0x00, 0x0A];
const CMD_ERASE: [u8; 2] = [0x01, 0x02];
const CMD_END: [u8; 2] = [0x01, 0x08];

/// Packet type byte: 0 = 25-series SPI, 1 = 24-series I2C EEPROM.
const TYPE_SPI: u8 = 0;
const TYPE_I2C: u8 = 1;
/// Erase argument for a whole-chip SPI erase.
const SPI_CHIP_ERASE_ARG: u16 = 0x8000;
/// Reference values of the packet delay field (SPI / I2C).
const SPI_DELAY: u16 = 1000;
const I2C_DELAY: u16 = 4000;
const NAME_MAX_LEN: usize = PACKET_LEN - 17 - 1;

/// `resp[3]` of a detect response.
const DETECT_SPI: u8 = 1;
const DETECT_I2C: u8 = 2;
/// Chip answered, but its ID is not a 25-series part the firmware knows.
const DETECT_UNKNOWN: u8 = 3;
const WIP_BIT: u8 = 0x01;

const ERASE_POLL_INTERVAL: Duration = Duration::from_millis(50);
const ERASE_MIN_NOMINAL_MS: u64 = 10_000;
const ERASE_MAX_NOMINAL_MS: u64 = 600_000;
const ERASE_TIMEOUT_MAX_MS: u64 = 900_000;
/// WIP wait after the last programmed page, before END.
const WRITE_SETTLE_MAX: Duration = Duration::from_secs(3);
const WRITE_SETTLE_POLL: Duration = Duration::from_millis(2);
/// Match the reference host's 100 ms settle after a 24-series write so slow
/// EEPROMs finish their internal write cycle before END closes the session.
const I2C_WRITE_SETTLE: Duration = Duration::from_millis(100);

/// Host-side SPI speed training: start from the safe 1.125 MHz baseline and
/// test the XTW100 steps fastest-first, stopping at the first passing rate.
const XTW100_TRAINING_BASELINE: SpiSpeed = SpiSpeed::Mhz1_125;
const XTW100_TRAINING_CANDIDATES: [SpiSpeed; 5] = [
    SpiSpeed::Mhz2_25,
    SpiSpeed::Mhz4_5,
    SpiSpeed::Mhz9,
    SpiSpeed::Mhz18,
    SpiSpeed::Mhz36,
];

/// 64-byte command packet; every multi-byte field is little endian.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CommandPacket {
    bytes: [u8; PACKET_LEN],
}

impl CommandPacket {
    fn new(cmd: [u8; 2]) -> Self {
        let mut bytes = [0u8; PACKET_LEN];
        bytes[0] = cmd[0];
        bytes[1] = cmd[1];
        Self { bytes }
    }

    /// Fill the chip parameters the way every reference command does.
    fn chip(mut self, params: &Xtw100ChipParams, speed: SpiSpeed) -> Self {
        self.bytes[2] = params.kind;
        self.bytes[3] = params.subtype;
        self.bytes[4..6].copy_from_slice(&params.page_size.to_le_bytes());
        self.bytes[6..8].copy_from_slice(&params.delay.to_le_bytes());
        self.bytes[8..12].copy_from_slice(&params.size.to_le_bytes());
        self.bytes[12..16].copy_from_slice(&params.jedec_id.to_le_bytes());
        self.bytes[16] = speed.xtw100_index();
        let name = params.packet_name();
        self.bytes[17..17 + name.len()].copy_from_slice(name);
        self
    }

    /// Override the packet's size field with a start address.
    fn address(mut self, address: u32) -> Self {
        self.bytes[8..12].copy_from_slice(&address.to_le_bytes());
        self
    }

    /// 16-bit erase argument at offset 17.
    fn erase_arg(mut self, arg: u16) -> Self {
        self.bytes[17..19].copy_from_slice(&arg.to_le_bytes());
        self
    }
}

/// The reference database marks SST25/SST26 and the old ST M25P parts with
/// subtype 1, which selects the firmware's legacy program/erase algorithm.
fn legacy_subtype(name: &str) -> u8 {
    let upper = name.trim().to_ascii_uppercase();
    let legacy = upper.starts_with("SST25")
        || upper.starts_with("SST26")
        || ["M25P05A", "M25P10A", "M25P20", "M25P40", "M25P040"]
            .iter()
            .any(|base| upper.starts_with(base));
    u8::from(legacy)
}

/// Chip parameters encoded into every command packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Xtw100ChipParams {
    kind: u8,
    /// SPI: legacy algorithm flag; I2C: 1 = two-byte word address.
    subtype: u8,
    page_size: u16,
    delay: u16,
    size: u32,
    /// SPI JEDEC ID (manufacturer in bits 16..24); 0 for I2C.
    jedec_id: u32,
    name: [u8; NAME_MAX_LEN],
    name_len: usize,
}

impl Xtw100ChipParams {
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
                    "{}: XTW100 仅支持 25 系列 SPI 与 24 系列 I2C EEPROM",
                    chip.name
                )));
            }
            ChipGeometry::SpiNand { .. } => {
                return Err(Error::Unsupported(format!(
                    "{}: XTW100 不支持 SPI NAND",
                    chip.name
                )));
            }
            ChipGeometry::SpiEeprom25 { .. }
            | ChipGeometry::SpiEeprom95 { .. }
            | ChipGeometry::DataFlash45 { .. }
            | ChipGeometry::SwdArm { .. } => {
                return Err(Error::Unsupported(format!(
                    "{}: XTW100 暂不支持 {}",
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
                "{}: XTW100 页大小 {page_size} 超出 65535",
                chip.name
            ))
        })?;
        if page_size == 0 {
            return Err(Error::Unsupported(format!(
                "{}: XTW100 无法确定页大小",
                chip.name
            )));
        }
        let size = u32::try_from(chip.size_bytes).map_err(|_| {
            Error::Unsupported(format!("{}: XTW100 协议容量超出 32 位地址空间", chip.name))
        })?;
        let jedec_id = match (kind, chip.jedec_id) {
            (TYPE_SPI, Some([maker, device, capacity])) => {
                (u32::from(maker) << 16) | (u32::from(device) << 8) | u32::from(capacity)
            }
            _ => 0,
        };
        let mut name = [0u8; NAME_MAX_LEN];
        // The firmware treats the name as an opaque C string.
        for (dst, src) in name.iter_mut().zip(chip.name.bytes()) {
            *dst = if src.is_ascii() { src } else { b'?' };
        }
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
            name,
            name_len: chip.name.len().min(NAME_MAX_LEN),
        })
    }

    /// Name bytes actually sent; the packet stays NUL-terminated.
    fn packet_name(&self) -> &[u8] {
        &self.name[..self.name_len]
    }
}

/// Parameters for a detection probe. The firmware only derives the bus and
/// addressing style from them.
fn probe_params(
    kind: u8,
    subtype: u8,
    page_size: u16,
    delay: u16,
    size: u32,
    name: &str,
) -> Xtw100ChipParams {
    let name_len = name.len().min(NAME_MAX_LEN);
    let mut params = Xtw100ChipParams {
        kind,
        subtype,
        page_size,
        delay,
        size,
        jedec_id: 0,
        name: [0u8; NAME_MAX_LEN],
        name_len,
    };
    params.name[..name_len].copy_from_slice(&name.as_bytes()[..name_len]);
    params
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
    /// 24-series capacity: little-endian 24-bit byte count.
    fn i2c_capacity(&self) -> u32 {
        u32::from(self.bytes[0])
            | (u32::from(self.bytes[1]) << 8)
            | (u32::from(self.bytes[2]) << 16)
    }

    fn raw_head(&self) -> String {
        hex_bytes(&self.bytes[..4])
    }
}

/// What one detect response says about the socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DetectOutcome {
    Spi([u8; 3]),
    I2c(u32),
    Unknown,
    None,
}

fn parse_detect(response: &Response) -> DetectOutcome {
    match response.bytes[3] {
        DETECT_SPI => DetectOutcome::Spi([response.bytes[0], response.bytes[1], response.bytes[2]]),
        DETECT_I2C => DetectOutcome::I2c(response.i2c_capacity()),
        DETECT_UNKNOWN => DetectOutcome::Unknown,
        _ => DetectOutcome::None,
    }
}

fn i2c_detection(capacity: u32, raw: &str) -> MemoryDetection {
    MemoryDetection {
        family: ChipFamily::I2cEeprom,
        id: None,
        notes: vec![format!(
            "检测到 24 系列 EEPROM（固件报告容量 {capacity} 字节，原始响应 {raw}）；24 系列无标准 ID，请手动选择型号"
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

/// Enumerate XTW100 devices bound to libusb-win32.
pub fn list_devices() -> Result<Vec<DeviceEntry>> {
    let api = Libusb0Api::load("XTW100")?;
    let matches = api.collect_matches(VID_XTW100, PID_XTW100)?;
    // Minpro-I shares VID/PID 1fc8:300b but uses a different endpoint layout;
    // only present devices matching the XTW100 layout to this backend.
    let matches: Vec<_> = matches
        .into_iter()
        .filter(|matched| layout_of(matched) == Layout::Xtw100)
        .collect();
    let mut out = Vec::with_capacity(matches.len());
    for (index, matched) in matches.iter().enumerate() {
        out.push(DeviceEntry {
            index,
            id: matched.id.clone(),
            name: "XTW100".into(),
            detail: format!(
                "VID {:04x}:PID {:04x} via libusb0 (libusb-win32/libusb0.sys)",
                matched.descriptor.id_vendor, matched.descriptor.id_product
            ),
        });
    }
    Ok(out)
}

/// Open and claim the first (or the indexed) XTW100. Opening only resets
/// the endpoints and runs a status probe; nothing is written to a chip.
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
                // Hotplug enumeration can become visible before the device
                // endpoints answer; give it a moment and reopen fresh.
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
    Err(last_err.unwrap_or_else(|| Error::Internal("XTW100 open made no attempt".into())))
}

fn open_once(wanted: usize) -> Result<Box<dyn Programmer>> {
    let api = Libusb0Api::load("XTW100")?;
    let matches = api.collect_matches(VID_XTW100, PID_XTW100)?;
    let matches: Vec<_> = matches
        .into_iter()
        .filter(|matched| layout_of(matched) == Layout::Xtw100)
        .collect();
    let Some(matched) = matches.get(wanted) else {
        return Err(Error::DeviceNotFound(
            "XTW100 (1fc8:300b, endpoints 04/05/85) not found via libusb0.sys".into(),
        ));
    };
    // Match the vendor host: plain usb_open + usb_claim_interface(0) without
    // reconfiguring, clearing halts, or sending an END probe. Extra USB control
    // traffic on hotplug/early enumeration can leave the XTW100 endpoints in a
    // non-functioning state until the next physical replug.
    let handle = api.open_claimed(matched)?;
    let product = api
        .string_simple(handle, matched.descriptor.i_product)
        .unwrap_or_default();
    let mut detail = "XTW100 via libusb0/libusb-win32".to_string();
    if !product.is_empty() {
        detail.push_str(" · ");
        detail.push_str(&product);
    }
    let mut programmer = Xtw100Programmer {
        info: ProgrammerInfo {
            id: "xtw100".into(),
            name: "XTW100".into(),
            detail,
            capabilities: ProgrammerCapabilities::XTW100,
        },
        api,
        handle,
        started: Instant::now(),
        stats: BusStats::default(),
        spi_speed: SpiSpeed::Mhz18,
        fault: None,
    };
    programmer.resync();
    Ok(Box::new(programmer))
}

/// XTW100 session holding the claimed libusb-win32 interface.
pub struct Xtw100Programmer {
    info: ProgrammerInfo,
    api: Libusb0Api,
    handle: *mut c_void,
    started: Instant,
    stats: BusStats,
    spi_speed: SpiSpeed,
    /// Set when the device stopped answering END even after recovery.
    fault: Option<String>,
}

impl Xtw100Programmer {
    fn ensure_ready(&self) -> Result<()> {
        if self.fault.is_some() {
            return Err(self.fault_error());
        }
        if self.handle.is_null() {
            return Err(Error::DeviceNotFound("XTW100 已断开连接".into()));
        }
        Ok(())
    }

    fn fault_error(&self) -> Error {
        let reason = self.fault.as_deref().unwrap_or("设备无响应");
        Error::Usb(format!(
            "XTW100 会话已失效（{reason}）；请重新插拔编程器后重新连接"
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
            .map_err(|_| Error::InvalidArgument("XTW100 传输长度超出上限".into()))?;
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
            return Err(self.transfer_error("XTW100 USB 批量输出", rc, timeout_ms));
        }
        self.stats.usb_transfers += 1;
        self.stats.bytes_out += rc as u64;
        Ok(rc as usize)
    }

    /// Bulk IN transfer; `buf.len()` must be a positive multiple of 64.
    fn bulk_in(&mut self, buf: &mut [u8], timeout_ms: u64) -> Result<usize> {
        debug_assert!(!buf.is_empty() && buf.len().is_multiple_of(PACKET_LEN));
        let len = c_int::try_from(buf.len())
            .map_err(|_| Error::InvalidArgument("XTW100 传输长度超出上限".into()))?;
        let rc = unsafe {
            (self.api.bulk_read)(
                self.handle,
                c_int::from(EP_IN),
                buf.as_mut_ptr().cast(),
                len,
                timeout_ms as c_int,
            )
        };
        if rc < 0 {
            return Err(self.transfer_error("XTW100 USB 批量输入", rc, timeout_ms));
        }
        self.stats.usb_transfers += 1;
        self.stats.bytes_in += rc as u64;
        Ok(rc as usize)
    }

    /// Send one command packet and collect its single 64-byte response.
    fn command(&mut self, packet: CommandPacket, timeout_ms: u64) -> Result<Response> {
        let written = self.bulk_out(EP_CMD, &packet.bytes, timeout_ms)?;
        if written != PACKET_LEN {
            return Err(Error::Usb(format!(
                "XTW100 命令只写出 {written} 字节（应为 {PACKET_LEN}）"
            )));
        }
        let mut bytes = [0u8; PACKET_LEN];
        let read = self.bulk_in(&mut bytes, timeout_ms)?;
        if read != PACKET_LEN {
            return Err(Error::Protocol(format!(
                "XTW100 命令响应只有 {read} 字节（应为 {PACKET_LEN}）"
            )));
        }
        self.stats.transactions += 1;
        Ok(Response { bytes })
    }

    fn configure(&mut self, params: &Xtw100ChipParams) -> Result<()> {
        self.command(
            CommandPacket::new(CMD_CONFIGURE).chip(params, self.spi_speed),
            TRANSFER_TIMEOUT_MS,
        )
        .map(|_| ())
    }

    fn set_address(&mut self, params: &Xtw100ChipParams, address: u32) -> Result<()> {
        self.command(
            CommandPacket::new(CMD_SET_ADDRESS)
                .chip(params, self.spi_speed)
                .address(address),
            TRANSFER_TIMEOUT_MS,
        )
        .map(|_| ())
    }

    fn chip_status(&mut self, params: &Xtw100ChipParams) -> Result<u8> {
        let response = self.command(
            CommandPacket::new(CMD_STATUS).chip(params, self.spi_speed),
            TRANSFER_TIMEOUT_MS,
        )?;
        Ok(response.bytes[0])
    }

    fn end_session(&mut self, params: &Xtw100ChipParams) -> Result<()> {
        self.command(
            CommandPacket::new(CMD_END).chip(params, self.spi_speed),
            TRANSFER_TIMEOUT_MS,
        )
        .map(|_| ())
    }

    /// Clear a wedged pipe: reset the three endpoints, drop stale packets
    /// and make sure END is answered again.
    ///
    /// `usb_clear_halt` is best-effort: some XTW100 firmware/libusb0 states
    /// reject the clear-halt IOCTL even though bulk transfers and END still
    /// work, and the vendor host opens the device without clearing halts at
    /// all. Only a failed END probe marks the session unusable.
    fn recover(&mut self) -> Result<()> {
        let mut notes = Vec::new();
        for endpoint in [EP_IN, EP_CMD, EP_DATA_OUT] {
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
        // END only looks at its command bytes.
        if let Err(err) = self.command(CommandPacket::new(CMD_END), RECOVER_TIMEOUT_MS) {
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

    /// Drop stale response packets left by an earlier host session. A timeout
    /// is normal when nothing is queued. Deliberately avoids clear_halt or an
    /// END probe on open: the vendor host only does usb_open + claim and
    /// hotplug endpoints can be left unusable by extra early control traffic.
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
    fn finish<T>(&mut self, params: &Xtw100ChipParams, result: Result<T>) -> Result<T> {
        let ended = self.end_session(params);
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
        let params = Xtw100ChipParams::from_chip(chip)?;
        range.validate(chip.size_bytes, "XTW100 read")?;
        let start = u32::try_from(range.offset)
            .map_err(|_| Error::InvalidArgument("XTW100 读取起始地址超出 32 位".into()))?;
        let result = (|| -> Result<Vec<u8>> {
            self.configure(&params)?;
            self.set_address(&params, start)?;
            let mut out = Vec::with_capacity(range.len as usize);
            let mut done = 0u64;
            while done < range.len {
                cancel.checkpoint()?;
                let wanted = (range.len - done).min(READ_CHUNK as u64) as usize;
                // The firmware streams by whole USB packets; asking for a
                // partial packet stalls the pipe. Accumulate short reads in
                // case the host controller completes one transfer per packet.
                let mut collected = Vec::with_capacity(wanted);
                while collected.len() < wanted {
                    let remaining = wanted - collected.len();
                    let mut buf = vec![0u8; packet_aligned(remaining)];
                    let got = self.bulk_in(&mut buf, TRANSFER_TIMEOUT_MS)?;
                    if got == 0 {
                        let at = range.offset + done + collected.len() as u64;
                        return Err(Error::Protocol(format!(
                            "XTW100 读取 0x{at:X} 处未收到数据"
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
        self.finish(&params, result)
    }

    /// Wait until the last programmed page leaves the WIP state.
    fn wait_write_complete(&mut self, params: &Xtw100ChipParams, name: &str) -> Result<()> {
        let started = Instant::now();
        loop {
            if self.chip_status(params)? & WIP_BIT == 0 {
                return Ok(());
            }
            if started.elapsed() >= WRITE_SETTLE_MAX {
                return Err(Error::Protocol(format!(
                    "{name}: XTW100 写入后芯片持续忙（WIP 未清零）"
                )));
            }
            self.delay(WRITE_SETTLE_POLL);
        }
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
                "XTW100 write data length {} does not match range length {}",
                data.len(),
                range.len
            )));
        }
        if range.len == 0 {
            return Ok(());
        }
        let params = Xtw100ChipParams::from_chip(chip)?;
        range.validate(chip.size_bytes, "XTW100 write")?;
        let page_size = u64::from(params.page_size);
        let aligned_start = range.offset / page_size * page_size;
        let target_end = range.end().ok_or_else(|| {
            Error::InvalidArgument("XTW100 range offset + length overflows u64".into())
        })?;
        let aligned_end = target_end.div_ceil(page_size) * page_size;
        if aligned_end > chip.size_bytes {
            return Err(Error::InvalidArgument(format!(
                "XTW100 page-aligned write ends at 0x{aligned_end:X}, beyond chip size 0x{:X}",
                chip.size_bytes
            )));
        }
        let aligned_len = aligned_end - aligned_start;
        let aligned_range = ByteRange::new(aligned_start, aligned_len);
        let start = u32::try_from(aligned_start)
            .map_err(|_| Error::InvalidArgument("XTW100 写入起始地址超出 32 位".into()))?;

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
        // One page per USB write, or 64 bytes when the page is smaller.
        let chunk = usize::from(params.page_size).max(PACKET_LEN);

        let result = (|| -> Result<()> {
            self.configure(&params)?;
            self.set_address(&params, start)?;
            let mut done = 0usize;
            while done < aligned_data.len() {
                cancel.check()?;
                let end = (done + chunk).min(aligned_data.len());
                let wanted = end - done;
                let mut written = 0usize;
                while written < wanted {
                    // Complete a partial page so END is not left waiting for
                    // the rest of the data stream.
                    let count = self.bulk_out(
                        EP_DATA_OUT,
                        &aligned_data[done + written..end],
                        TRANSFER_TIMEOUT_MS,
                    )?;
                    if count == 0 {
                        let at = aligned_start + (done + written) as u64;
                        return Err(Error::Protocol(format!(
                            "XTW100 写入 0x{at:X} 处无法继续写出数据"
                        )));
                    }
                    written += count;
                }
                done = end;
                self.stats.transactions += 1;
                let target_done = ((done as u64) * range.len / aligned_len).min(range.len);
                progress(Progress::new(phase, target_done, range.len));
            }
            if params.kind == TYPE_SPI {
                self.wait_write_complete(&params, &chip.name)?;
            } else {
                self.delay(I2C_WRITE_SETTLE);
            }
            Ok(())
        })();
        self.finish(&params, result)
    }

    fn erase_spi_chip(
        &mut self,
        chip: &ChipSpec,
        params: &Xtw100ChipParams,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<()> {
        let nominal_ms = erase_nominal_ms(chip.size_bytes);
        let timeout_ms = erase_timeout_ms(nominal_ms);
        let result = (|| -> Result<()> {
            self.configure(params)?;
            self.command(
                CommandPacket::new(CMD_ERASE)
                    .chip(params, self.spi_speed)
                    .erase_arg(SPI_CHIP_ERASE_ARG),
                TRANSFER_TIMEOUT_MS,
            )?;
            // The firmware only reports busy/ready, so map elapsed time
            // onto the estimated erase duration; hold at 99% until ready.
            let total = chip.size_bytes;
            let started = Instant::now();
            loop {
                cancel.check()?;
                if self.chip_status(params)? & WIP_BIT == 0 {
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
                        phase: "XTW100 erase poll",
                        timeout_ms,
                    });
                }
                self.delay(ERASE_POLL_INTERVAL);
            }
        })();
        self.finish(params, result)
    }

    /// One detection probe followed by END, like the reference detect
    /// button.
    fn detect_probe(&mut self, probe: &Xtw100ChipParams) -> Result<Response> {
        let packet = CommandPacket::new(CMD_DETECT).chip(probe, self.spi_speed);
        let result = self.command(packet, TRANSFER_TIMEOUT_MS);
        self.finish(probe, result)
    }

    fn detect(&mut self) -> Result<MemoryDetection> {
        // 25-series probe first.
        let spi = probe_params(TYPE_SPI, 0, 256, SPI_DELAY, 16 << 20, "DETECT");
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
                return Ok(MemoryDetection {
                    family: ChipFamily::SpiNor,
                    id: None,
                    notes: vec![format!(
                        "芯片返回未知 ID 状态（检测状态 3，原始响应 {raw}），请手动选择型号"
                    )],
                });
            }
            DetectOutcome::I2c(capacity) => return Ok(i2c_detection(capacity, &raw)),
            DetectOutcome::None => {}
        }
        // 24-series probe: one-byte word address first, then two-byte.
        for (subtype, page_size, size) in [(0u8, 8u16, 2_048u32), (1, 32, 65_536)] {
            let probe = probe_params(TYPE_I2C, subtype, page_size, I2C_DELAY, size, "DETECT24");
            let response = self.detect_probe(&probe)?;
            let raw = response.raw_head();
            match parse_detect(&response) {
                DetectOutcome::I2c(capacity) => return Ok(i2c_detection(capacity, &raw)),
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

impl Drop for Xtw100Programmer {
    fn drop(&mut self) {
        self.close_handle();
    }
}

impl Programmer for Xtw100Programmer {
    fn info(&self) -> &ProgrammerInfo {
        &self.info
    }

    fn supports_spi_speed(&self) -> bool {
        true
    }

    fn spi_speed_steps(&self) -> &'static [SpiSpeed] {
        &SpiSpeed::XTW100_STEPS
    }

    fn set_spi_speed(&mut self, speed: SpiSpeed) -> Result<()> {
        if !SpiSpeed::XTW100_STEPS.contains(&speed) {
            return Err(Error::Unsupported(format!(
                "XTW100 不支持 SPI 速率 {}",
                speed.label()
            )));
        }
        // The index travels in every command packet.
        self.spi_speed = speed;
        Ok(())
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
        self.ensure_ready()?;
        let original_speed = self.spi_speed;
        let result = host_train_spi_speed(
            self,
            chip,
            XTW100_TRAINING_BASELINE,
            &XTW100_TRAINING_CANDIDATES,
            cancel,
            log,
        );
        match result {
            Ok(outcome) => Ok(outcome),
            Err(err) => match self.set_spi_speed(original_speed) {
                Ok(()) => Err(err),
                Err(restore_err) => Err(Error::Protocol(format!(
                    "SPI 自动训练失败: {err}；恢复原 SPI 速率 {} 也失败: {restore_err}",
                    original_speed.label()
                ))),
            },
        }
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
        let params = Xtw100ChipParams::from_chip(chip)?;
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
            let start = usize::try_from(range.offset)
                .map_err(|_| Error::InvalidArgument("XTW100 erase range offset overflow".into()))?;
            let end = usize::try_from(range.offset + range.len)
                .map_err(|_| Error::InvalidArgument("XTW100 erase range end overflow".into()))?;
            if end > image.len() {
                return Err(Error::InvalidArgument(
                    "XTW100 erase range exceeds chip size".into(),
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
        // 24-series erase is a page write of 0xFF, which the normal write
        // path already does for any range.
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
    use omniprog_core::model::{EraseMap, I2cHighAddress, NorAddressing, Voltage};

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

    fn response(head: [u8; 4]) -> Response {
        let mut bytes = [0u8; PACKET_LEN];
        bytes[..4].copy_from_slice(&head);
        Response { bytes }
    }

    #[test]
    fn spi_packet_layout_matches_reference() {
        let chip = nor_chip("W25Q128", 0x100_0000, [0xEF, 0x40, 0x18]);
        let params = Xtw100ChipParams::from_chip(&chip).unwrap();
        assert_eq!(
            (params.kind, params.subtype, params.page_size, params.delay),
            (TYPE_SPI, 0, 256, SPI_DELAY)
        );
        assert_eq!(params.jedec_id, 0xEF4018);
        let packet = CommandPacket::new(CMD_CONFIGURE).chip(&params, SpiSpeed::Mhz18);
        assert_eq!(
            &packet.bytes[..17],
            &[
                0x00, 0x07, 0x00, 0x00, 0x00, 0x01, 0xE8, 0x03, 0x00, 0x00, 0x00, 0x01, 0x18, 0x40,
                0xEF, 0x00, 0x01
            ]
        );
        assert_eq!(&packet.bytes[17..25], b"W25Q128\0");
        assert!(packet.bytes[24..].iter().all(|&byte| byte == 0));
    }

    #[test]
    fn i2c_packet_uses_address_mode_subtype() {
        let chip = test_chip(
            "AT24C256",
            32 * 1024,
            None,
            ChipGeometry::I2cEeprom {
                address_bytes: 2,
                page_size: 64,
                device_address_mask: 0,
                high_address: I2cHighAddress::None,
            },
        );
        let params = Xtw100ChipParams::from_chip(&chip).unwrap();
        assert_eq!(params.jedec_id, 0);
        let packet = CommandPacket::new(CMD_SET_ADDRESS)
            .chip(&params, SpiSpeed::Khz281_25)
            .address(0x1234);
        assert_eq!((packet.bytes[2], packet.bytes[3]), (TYPE_I2C, 1));
        assert_eq!(&packet.bytes[4..8], &[64, 0, 0xA0, 0x0F]);
        assert_eq!(&packet.bytes[8..16], &[0x34, 0x12, 0x00, 0x00, 0, 0, 0, 0]);
        assert_eq!(packet.bytes[16], 7);

        let small = test_chip(
            "AT24C02",
            256,
            None,
            ChipGeometry::I2cEeprom {
                address_bytes: 1,
                page_size: 8,
                device_address_mask: 0,
                high_address: I2cHighAddress::None,
            },
        );
        assert_eq!(Xtw100ChipParams::from_chip(&small).unwrap().subtype, 0);
    }

    #[test]
    fn erase_argument_and_speed_index() {
        let chip = nor_chip("SST25VF032B", 0x400_000, [0xBF, 0x25, 0x4A]);
        let params = Xtw100ChipParams::from_chip(&chip).unwrap();
        assert_eq!(params.subtype, 1);
        let packet = CommandPacket::new(CMD_ERASE)
            .chip(&params, SpiSpeed::Mhz36)
            .erase_arg(SPI_CHIP_ERASE_ARG);
        assert_eq!(&packet.bytes[..2], &[0x01, 0x02]);
        assert_eq!(&packet.bytes[17..19], &[0x00, 0x80]);
        assert_eq!(packet.bytes[16], 0);
    }

    #[test]
    fn legacy_subtype_follows_reference_database() {
        for name in [
            "SST25VF032B",
            "sst26vf016b",
            "M25P05A",
            "M25P10A",
            "M25P20",
            "M25P40",
            "M25P040",
        ] {
            assert_eq!(legacy_subtype(name), 1, "{name}");
        }
        for name in ["W25Q128", "M25PE40", "MX25L3206E", "M25P128", "AT25F512A"] {
            assert_eq!(legacy_subtype(name), 0, "{name}");
        }
    }

    #[test]
    fn name_is_truncated_to_fit_the_packet() {
        let chip = nor_chip(&"X".repeat(80), 0x100_0000, [0xEF, 0x40, 0x18]);
        let params = Xtw100ChipParams::from_chip(&chip).unwrap();
        assert_eq!(params.name_len, NAME_MAX_LEN);
        let packet = CommandPacket::new(CMD_CONFIGURE).chip(&params, SpiSpeed::Mhz18);
        assert!(
            packet.bytes[17..17 + NAME_MAX_LEN]
                .iter()
                .all(|&byte| byte == b'X')
        );
        assert_eq!(packet.bytes[PACKET_LEN - 1], 0);
    }

    #[test]
    fn rejects_unsupported_families_and_sizes() {
        let microwire = test_chip(
            "93C46",
            128,
            None,
            ChipGeometry::Microwire {
                org_bits: 16,
                address_bits: 6,
            },
        );
        assert!(matches!(
            Xtw100ChipParams::from_chip(&microwire),
            Err(Error::Unsupported(_))
        ));
        let huge = nor_chip("HUGE", u64::from(u32::MAX) + 1, [0xEF, 0x40, 0x18]);
        assert!(Xtw100ChipParams::from_chip(&huge).is_err());
    }

    #[test]
    fn detect_response_decoding() {
        assert_eq!(
            parse_detect(&response([0xEF, 0x40, 0x18, DETECT_SPI])),
            DetectOutcome::Spi([0xEF, 0x40, 0x18])
        );
        assert_eq!(
            parse_detect(&response([0x00, 0x08, 0x00, DETECT_I2C])),
            DetectOutcome::I2c(2_048)
        );
        assert_eq!(
            parse_detect(&response([0xFF, 0xFF, 0xFF, DETECT_I2C])),
            DetectOutcome::I2c(0xFF_FFFF)
        );
        assert_eq!(
            parse_detect(&response([0xF3, 0xFF, 0xFF, 0])),
            DetectOutcome::None
        );
        assert_eq!(
            parse_detect(&response([0x1F, 0x60, 0x01, DETECT_UNKNOWN])),
            DetectOutcome::Unknown
        );
    }

    #[test]
    fn erase_timing_and_packet_alignment() {
        assert_eq!(erase_nominal_ms(64 * 1024), 10_000);
        assert_eq!(erase_timeout_ms(10_000), 35_000);
        assert_eq!(erase_nominal_ms(16 << 20), 100_664);
        assert_eq!(erase_timeout_ms(100_664), 261_660);
        assert_eq!(erase_nominal_ms(u64::MAX), ERASE_MAX_NOMINAL_MS);
        assert_eq!(erase_timeout_ms(ERASE_MAX_NOMINAL_MS), ERASE_TIMEOUT_MAX_MS);
        assert_eq!(
            (
                packet_aligned(1),
                packet_aligned(64),
                packet_aligned(65),
                packet_aligned(4096)
            ),
            (64, 64, 128, 4096)
        );
    }

    /// No-chip hardware smoke test. Only the reference software's own
    /// commands are used, so nothing can be harmed without a chip. Run it
    /// explicitly:
    /// `cargo test -p omniprog-transport xtw100_hardware -- --ignored --nocapture`
    #[test]
    #[ignore = "needs an XTW100 bound to libusb-win32"]
    fn xtw100_hardware_no_chip_smoke() {
        let mut prog = open(None).expect("open XTW100");
        eprintln!("info: {} · {}", prog.info().name, prog.info().detail);
        assert_eq!(prog.spi_speed_steps().len(), SpiSpeed::XTW100_STEPS.len());
        prog.set_spi_speed(SpiSpeed::Mhz18).unwrap();
        let cancel = CancelToken::new();

        let started = Instant::now();
        let detection = prog.detect_memory().unwrap();
        eprintln!(
            "detect ({:?}): {:?} {:?}",
            started.elapsed(),
            detection.family,
            detection.notes
        );

        let nor = nor_chip("W25Q128", 64 * 1024, [0xEF, 0x40, 0x18]);
        let started = Instant::now();
        let data = prog
            .read_memory(&nor, ByteRange::new(0x40, 0x100), &cancel, &mut |_| {})
            .unwrap();
        eprintln!(
            "nor read 0x100 B @0x40 ({:?}): {} bytes, head {:02X?}",
            started.elapsed(),
            data.len(),
            &data[..8]
        );
        assert_eq!(data.len(), 0x100);

        let started = Instant::now();
        let payload: Vec<u8> = (0..512u32).map(|value| value as u8).collect();
        prog.write_memory(
            &nor,
            ByteRange::new(0x100, 512),
            &payload,
            &cancel,
            &mut |_| {},
        )
        .unwrap();
        eprintln!("nor write 512 B @0x100 ({:?})", started.elapsed());

        // Offset 5 with an 8-byte page takes the read-merge path.
        let eeprom = test_chip(
            "AT24C02",
            256,
            None,
            ChipGeometry::I2cEeprom {
                address_bytes: 1,
                page_size: 8,
                device_address_mask: 0,
                high_address: I2cHighAddress::None,
            },
        );
        let started = Instant::now();
        let data = prog
            .read_memory(&eeprom, ByteRange::new(0, 64), &cancel, &mut |_| {})
            .unwrap();
        eprintln!(
            "i2c read 64 B ({:?}): head {:02X?}",
            started.elapsed(),
            &data[..8]
        );
        let started = Instant::now();
        prog.write_memory(
            &eeprom,
            ByteRange::new(5, 16),
            &[0x5A; 16],
            &cancel,
            &mut |_| {},
        )
        .unwrap();
        eprintln!("i2c write 16 B @5 ({:?})", started.elapsed());

        // Without a chip the status byte is noise, so the erase either ends
        // at once or times out; both leave the session in sync.
        let tiny = nor_chip("SST25VF040", 64 * 1024, [0xBF, 0x25, 0x8D]);
        let started = Instant::now();
        match prog.erase_memory(&tiny, ByteRange::full(64 * 1024), &cancel, &mut |_| {}) {
            Ok(()) => eprintln!("erase 64 KiB completed ({:?})", started.elapsed()),
            Err(Error::Timeout { .. }) => eprintln!(
                "erase poll timed out with no chip ({:?})",
                started.elapsed()
            ),
            Err(err) => panic!("erase: {err}"),
        }

        let started = Instant::now();
        let detection = prog.detect_memory().unwrap();
        eprintln!(
            "detect again ({:?}): {:?}",
            started.elapsed(),
            detection.notes
        );
        eprintln!("stats: {:?}", prog.stats());
        prog.close().unwrap();
    }
}
