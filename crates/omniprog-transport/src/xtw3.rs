// SPDX-License-Identifier: GPL-3.0-or-later
//! XTW-3 programmer (CH32V USB mass-storage bridge, VID 1A86 / PID 5722).
//!
//! The device enumerates as a small removable FAT volume (`YGSDTR`, exact
//! total size 18,944 bytes) and exposes two 4 KiB mailbox files:
//! `Write.Temp` (host -> device) and `Read.Temp` (device -> host). Commands
//! are framed with CRC-16/MODBUS and exchanged through those files with
//! sector-aligned, unbuffered I/O. Block read/write/erase requests are
//! executed by the device firmware; the host supplies chip geometry through
//! command `0x39` and streams 0x34/0x35 block transactions.
//!
//! Firmware-update commands (`0xF0`..`0xF3`) are encapsulated at the bottom of
//! this file and are only reachable through an explicit, user-confirmed
//! firmware-update action in the app. They are never called by normal
//! operations and must not be invoked without a verified local firmware image
//! and a recovery path.

use crate::ch341a::DeviceEntry;
use omniprog_core::bus::{
    BusStats, MemoryDetection, Programmer, ProgrammerCapabilities, ProgrammerInfo, SocketMode,
    SocketState,
};
use omniprog_core::control::{CancelToken, Phase, Progress};
use omniprog_core::error::{Error, Result};
use omniprog_core::model::{
    ChipFamily, ChipGeometry, ChipSpec, FourByteStyle, NorAddressing, Voltage,
};
use omniprog_core::range::ByteRange;
use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::ffi::CString;
use std::ptr::{self, NonNull};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    CloseHandle, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileA, FILE_ATTRIBUTE_NORMAL, FILE_BEGIN, FILE_FLAG_NO_BUFFERING, FILE_SHARE_READ,
    FILE_SHARE_WRITE, GetDiskFreeSpaceA, GetDriveTypeA, GetLogicalDrives, GetVolumeInformationA,
    OPEN_ALWAYS, ReadFile, SetFilePointer, WriteFile,
};

const VOLUME_TOTAL_BYTES: u64 = 0x4A00;
const MAILBOX_BYTES: usize = 0x1000;
const SECTOR_BYTES: usize = 512;
const DRIVE_REMOVABLE: u32 = 2;
const MAILBOX_WRITE_NAME: &str = "Write.Temp";
const MAILBOX_READ_NAME: &str = "Read.Temp";

const FRAME_START: u8 = 0x02;
const FRAME_HEADER_LEN: usize = 6;
const CMD_INFO_VERSION: u8 = 0x10;
const CMD_INFO_BUNDLE: u8 = 0x11;
const CMD_INFO_SERIAL: u8 = 0x12;
const CMD_INFO_NAME: u8 = 0x13;
const CMD_TOKEN: u8 = 0x20;
const CMD_DETECT: u8 = 0x31;
const CMD_ERASE_STATUS: u8 = 0x32;
const CMD_BLOCK_READ: u8 = 0x34;
const CMD_BLOCK_WRITE: u8 = 0x35;
const CMD_SOCKET_STATUS: u8 = 0x38;
const CMD_CONFIGURE: u8 = 0x39;
const CMD_PROJECT_CONFIG: u8 = 0x44;

/// XTW-3 onboard (offline-project) storage is addressed through channel 1,
/// chip type 1 (SPI FLASH 25) on the internal bridge flash.
pub const OFFLINE_MAX_BYTES: u32 = 0x0100_0000;
/// Maximum configuration blob accepted by the vendor 0x44 command.
pub const OFFLINE_CONFIG_MAX_BYTES: usize = 512;
const OFFLINE_CHANNEL: u8 = 1;
const OFFLINE_CHIP_TYPE: u8 = CHIP_TYPE_SPI_FLASH_25;
const OFFLINE_WRITE_CHUNK: usize = 0x800;
const OFFLINE_READ_BLOCK: usize = 0x1000;

// Firmware-update command numbers. Only sent by the explicit firmware-update
// flow after user confirmation; never sent by normal operations.
const CMD_FW_BOOT_ENTRY: u8 = 0xF0;
const CMD_FW_IAP: u8 = 0xF1;
const CMD_FW_REBOOT: u8 = 0xF2;
const CMD_FW_VERIFY: u8 = 0xF3;

const CHIP_TYPE_SPI_FLASH_25: u8 = 1;
const CHIP_TYPE_EEPROM_24: u8 = 2;
const CHIP_TYPE_EEPROM_25: u8 = 3;
const CHIP_TYPE_DATAFLASH_45: u8 = 4;
const CHIP_TYPE_MICROWIRE_93: u8 = 5;
const CHIP_TYPE_EEPROM_95: u8 = 6;
const CHIP_TYPE_SWD_ARM: u8 = 7;

const IO_TIMEOUT: Duration = Duration::from_millis(1_500);
const EXCHANGE_DELAY: Duration = Duration::from_millis(10);
const FRAME_RETRIES: usize = 8;

/// 512-byte-aligned buffer required by `FILE_FLAG_NO_BUFFERING`.
struct AlignedBuf {
    ptr: NonNull<u8>,
    layout: Layout,
}

impl AlignedBuf {
    fn zeroed(len: usize) -> Result<Self> {
        let len = len.max(SECTOR_BYTES);
        let layout = Layout::from_size_align(len, SECTOR_BYTES)
            .map_err(|_| Error::Internal("XTW-3 buffer layout overflow".into()))?;
        // SAFETY: layout has non-zero size.
        let raw = unsafe { alloc_zeroed(layout) };
        let Some(ptr) = NonNull::new(raw) else {
            return Err(Error::Internal(format!(
                "XTW-3 无法分配 {len} 字节对齐缓冲区"
            )));
        };
        Ok(Self { ptr, layout })
    }

    fn as_slice(&self) -> &[u8] {
        // SAFETY: allocation is valid for layout.size() bytes.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.layout.size()) }
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: allocation is valid for layout.size() bytes.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.layout.size()) }
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        // SAFETY: pointer/layout came from alloc_zeroed with the same layout.
        unsafe { dealloc(self.ptr.as_ptr(), self.layout) };
    }
}

fn round_up_sector(len: usize) -> usize {
    len.div_ceil(SECTOR_BYTES) * SECTOR_BYTES
}

fn win_error(action: &str, path: &str, code: u32) -> Error {
    Error::Usb(format!(
        "XTW-3 {action} {} 失败（Win32 错误 {code}）；请关闭占用该盘符的程序并确认设备仍连接",
        path
    ))
}

#[derive(Debug, Clone)]
struct Xtw3Volume {
    root: String,
    write_path: String,
    read_path: String,
    label: String,
}

fn discover_volumes() -> Vec<Xtw3Volume> {
    let mask = unsafe { GetLogicalDrives() };
    let mut out = Vec::new();
    for index in 0..24u32 {
        if mask & (1 << index) == 0 {
            continue;
        }
        let letter = (b'A' + index as u8) as char;
        let root = format!("{letter}:\\");
        let Ok(croot) = CString::new(root.as_str()) else {
            continue;
        };
        if unsafe { GetDriveTypeA(croot.as_ptr().cast()) } != DRIVE_REMOVABLE {
            continue;
        }
        let (mut spc, mut bps, mut free, mut total) = (0u32, 0u32, 0u32, 0u32);
        if unsafe {
            GetDiskFreeSpaceA(
                croot.as_ptr().cast(),
                &mut spc,
                &mut bps,
                &mut free,
                &mut total,
            )
        } == 0
        {
            continue;
        }
        let total_bytes = u64::from(spc)
            .saturating_mul(u64::from(bps))
            .saturating_mul(u64::from(total));
        if total_bytes != VOLUME_TOTAL_BYTES {
            continue;
        }
        let mut label_buf = [0u8; 64];
        let mut serial = 0u32;
        let mut max_component = 0u32;
        let mut flags = 0u32;
        let mut fs_buf = [0u8; 32];
        let ok = unsafe {
            GetVolumeInformationA(
                croot.as_ptr().cast(),
                label_buf.as_mut_ptr(),
                label_buf.len() as u32,
                &mut serial,
                &mut max_component,
                &mut flags,
                fs_buf.as_mut_ptr(),
                fs_buf.len() as u32,
            )
        };
        let label = if ok != 0 {
            let len = label_buf
                .iter()
                .position(|b| *b == 0)
                .unwrap_or(label_buf.len());
            String::from_utf8_lossy(&label_buf[..len])
                .trim()
                .to_string()
        } else {
            String::new()
        };
        out.push(Xtw3Volume {
            write_path: format!("{root}{MAILBOX_WRITE_NAME}"),
            read_path: format!("{root}{MAILBOX_READ_NAME}"),
            label,
            root,
        });
    }
    out
}

pub fn list_devices() -> Result<Vec<DeviceEntry>> {
    Ok(discover_volumes()
        .into_iter()
        .enumerate()
        .map(|(index, volume)| {
            let detail = if volume.label.is_empty() {
                format!("USB 大容量存储 · {}", volume.root)
            } else {
                format!("USB 大容量存储 · {} ({})", volume.root, volume.label)
            };
            DeviceEntry {
                index,
                id: format!("xtw3:{}", volume.root.trim_end_matches('\\')),
                name: "XTW-3".into(),
                detail,
            }
        })
        .collect())
}

fn pre_size_mailbox(path: &str) -> Result<()> {
    // The device expects both mailbox files to be 4 KiB. Windows can create
    // Read.Temp as a zero-length file; extend it once before opening the
    // unbuffered handles.
    use std::io::{Seek, SeekFrom, Write};
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|err| Error::DriverUnavailable {
            device: "XTW-3 (USB 大容量存储)".into(),
            hint: format!(
                "无法打开 XTW-3 邮箱文件 {path}：{err}。请确认 XTW-3 已作为可移动磁盘出现，关闭占用该盘符的官方上位机，必要时重新插拔。"
            ),
        })?;
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if len < MAILBOX_BYTES as u64 {
        file.seek(SeekFrom::Start(0)).map_err(Error::Io)?;
        file.write_all(&vec![0u8; MAILBOX_BYTES])
            .map_err(Error::Io)?;
        file.flush().map_err(Error::Io)?;
    }
    Ok(())
}

fn open_unbuffered(path: &str, access: u32, label: &str) -> Result<HANDLE> {
    let cpath = CString::new(path)
        .map_err(|_| Error::Internal("XTW-3 mailbox path contains NUL".into()))?;
    let handle = unsafe {
        CreateFileA(
            cpath.as_ptr().cast(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            ptr::null(),
            OPEN_ALWAYS,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_NO_BUFFERING,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        let err = unsafe { GetLastError() };
        return Err(Error::DriverUnavailable {
            device: "XTW-3 (USB 大容量存储)".into(),
            hint: format!(
                "无法以无缓冲模式打开 XTW-3 {label} ({path})：Win32 错误 {err}。请关闭占用该盘符的官方上位机并重新插拔。"
            ),
        });
    }
    Ok(handle)
}

fn close_handle(handle: &mut HANDLE) {
    if *handle != INVALID_HANDLE_VALUE && !handle.is_null() {
        unsafe {
            CloseHandle(*handle);
        }
        *handle = INVALID_HANDLE_VALUE;
    }
}

fn crc16_modbus(data: &[u8]) -> u16 {
    let mut crc = 0xFFFFu16;
    for byte in data {
        crc ^= u16::from(*byte);
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xA001;
            } else {
                crc >>= 1;
            }
        }
    }
    crc
}

fn build_frame(cmd: u8, params: &[u8]) -> Result<Vec<u8>> {
    let plen = u16::try_from(params.len())
        .map_err(|_| Error::InvalidArgument("XTW-3 command payload too long".into()))?;
    let total = FRAME_HEADER_LEN + params.len() + 2;
    if total > MAILBOX_BYTES {
        return Err(Error::InvalidArgument(format!(
            "XTW-3 command frame {total} bytes exceeds mailbox"
        )));
    }
    let mut frame = Vec::with_capacity(total);
    frame.push(FRAME_START);
    frame.push(cmd);
    frame.extend_from_slice(&[0x00, 0x01]);
    frame.extend_from_slice(&plen.to_be_bytes());
    frame.extend_from_slice(params);
    let crc = crc16_modbus(&frame[1..FRAME_HEADER_LEN + params.len()]);
    frame.extend_from_slice(&crc.to_be_bytes());
    Ok(frame)
}

#[derive(Debug, Clone)]
pub(crate) struct FrameResponse {
    pub(crate) kind: u8,
    pub(crate) payload: Vec<u8>,
    pub(crate) status: u8,
}

fn parse_response(resp: &[u8]) -> Option<FrameResponse> {
    if resp.len() < FRAME_HEADER_LEN + 1 || resp[0] != FRAME_START {
        return None;
    }
    let plen = u16::from_be_bytes([resp[4], resp[5]]) as usize;
    if plen > resp.len().saturating_sub(FRAME_HEADER_LEN + 1) {
        return None;
    }
    let payload_end = FRAME_HEADER_LEN + plen;
    Some(FrameResponse {
        kind: resp[1],
        payload: resp[FRAME_HEADER_LEN..payload_end].to_vec(),
        status: resp[payload_end],
    })
}

fn read_block_size(chip_type: u8, page_size: u16) -> usize {
    match chip_type {
        4 => usize::from(page_size).saturating_mul(6),
        3 | 5 | 6 => 0x200,
        _ => 0x1000,
    }
}

fn write_chunk_size(chip_type: u8, chip_size: u64, page_size: u16) -> usize {
    match chip_type {
        4 => usize::from(page_size),
        7 => 0x400,
        _ => (chip_size.min(0x800) as usize).max(1),
    }
}

fn erase_chunk_size(chip_type: u8, chip_size: u64, _page_size: u16) -> usize {
    if chip_type == 4 {
        0x108
    } else {
        (chip_size.min(0x800) as usize).max(1)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Xtw3ChipParams {
    chip_type: u8,
    voltage: u8,
    chip_para: u8,
    chip_para1: u8,
    page_size: u16,
    capacity: u32,
}

impl Xtw3ChipParams {
    fn from_chip(chip: &ChipSpec) -> Result<Self> {
        let (chip_type, default_para, page_size) = match &chip.geometry {
            ChipGeometry::SpiNor {
                page_size,
                addressing,
                ..
            } => {
                let para = match addressing {
                    NorAddressing::ThreeByte => 0,
                    NorAddressing::FourByte(FourByteStyle::Spansion) => 8,
                    NorAddressing::FourByte(_) => 4,
                };
                (CHIP_TYPE_SPI_FLASH_25, para, *page_size)
            }
            ChipGeometry::I2cEeprom {
                address_bytes,
                page_size,
                ..
            } => (
                CHIP_TYPE_EEPROM_24,
                u8::from(*address_bytes > 1),
                *page_size,
            ),
            ChipGeometry::SpiEeprom25 {
                page_size,
                address_bytes,
                a8_command,
                chip_erase,
            } => {
                if !(1..=3).contains(address_bytes) {
                    return Err(Error::Unsupported(format!(
                        "{}: XTW-3 25 EEPROM 地址宽度 {address_bytes} 无效",
                        chip.name
                    )));
                }
                let para = (address_bytes - 1)
                    | if *a8_command { 0x10 } else { 0 }
                    | if *chip_erase { 0x20 } else { 0 };
                (CHIP_TYPE_EEPROM_25, para, *page_size)
            }
            ChipGeometry::SpiEeprom95 {
                page_size,
                address_bytes,
                a8_command,
            } => {
                if !(1..=3).contains(address_bytes) {
                    return Err(Error::Unsupported(format!(
                        "{}: XTW-3 95 EEPROM 地址宽度 {address_bytes} 无效",
                        chip.name
                    )));
                }
                let para = (address_bytes - 1) | if *a8_command { 0x10 } else { 0 };
                (CHIP_TYPE_EEPROM_95, para, *page_size)
            }
            ChipGeometry::DataFlash45 {
                page_size,
                page_address_bits,
                full_erase,
            } => {
                if !(8..=16).contains(page_address_bits) {
                    return Err(Error::Unsupported(format!(
                        "{}: XTW-3 DataFlash 页地址位宽 {page_address_bits} 无效",
                        chip.name
                    )));
                }
                let para = (page_address_bits & 0x0F) | if *full_erase { 0x10 } else { 0 };
                (CHIP_TYPE_DATAFLASH_45, para, *page_size)
            }
            ChipGeometry::SwdArm { page_size } => (CHIP_TYPE_SWD_ARM, 0, *page_size),
            ChipGeometry::Microwire { org_bits, .. } => {
                let word_bits = match org_bits {
                    8 | 16 => *org_bits,
                    other => {
                        return Err(Error::Unsupported(format!(
                            "{}: XTW-3 Microwire 字宽 {other} 位无效（仅支持 8/16 位）",
                            chip.name
                        )));
                    }
                };
                (CHIP_TYPE_MICROWIRE_93, 0, u32::from(word_bits / 8))
            }
            ChipGeometry::SpiNand { .. } => {
                return Err(Error::Unsupported(format!(
                    "{}: XTW-3 不支持 SPI NAND",
                    chip.name
                )));
            }
            ChipGeometry::Unsupported { reason } => {
                return Err(Error::Unsupported(reason.clone()));
            }
        };
        let voltage = match chip.voltage {
            Voltage::V3_3 => 0,
            Voltage::V1_8 => 1,
            Voltage::V5_0 => 2,
            other => {
                return Err(Error::Unsupported(format!(
                    "{}: XTW-3 不支持电压 {}",
                    chip.name,
                    other.label()
                )));
            }
        };
        let page_size = u16::try_from(page_size).map_err(|_| {
            Error::Unsupported(format!(
                "{}: XTW-3 页大小 {page_size} 超出 65535",
                chip.name
            ))
        })?;
        if page_size == 0 {
            return Err(Error::Unsupported(format!(
                "{}: XTW-3 无法确定页大小",
                chip.name
            )));
        }
        let capacity = u32::try_from(chip.size_bytes).map_err(|_| {
            Error::Unsupported(format!("{}: XTW-3 容量超出 32 位地址空间", chip.name))
        })?;
        Ok(Self {
            chip_type,
            voltage,
            chip_para: default_para,
            chip_para1: 0,
            page_size,
            capacity,
        })
    }

    fn configure_payload(self) -> [u8; 6] {
        [
            self.chip_type,
            self.voltage,
            self.chip_para,
            self.chip_para1,
            (self.page_size >> 8) as u8,
            self.page_size as u8,
        ]
    }
}

fn no_chip_detection(note: &str) -> MemoryDetection {
    MemoryDetection {
        family: ChipFamily::SpiNor,
        id: None,
        notes: vec![note.into()],
    }
}

fn block_has_busy_sentinel(block: &[u8]) -> bool {
    block
        .chunks(SECTOR_BYTES)
        .any(|sector| sector.starts_with(&[0x55, 0x53, 0x42, 0xFF]))
}

fn parse_ascii_field(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).trim().to_string()
}

/// Split the NUL-separated 0x11 hardware-info bundle into trimmed ASCII
/// fields. The live XTW-3 returns `XV-010\0XTW-0.1.2.3\0<serial>\0XTW-3\0`.
fn parse_info_fields(payload: &[u8]) -> Vec<String> {
    payload
        .split(|b| *b == 0)
        .map(|field| {
            String::from_utf8_lossy(field)
                .trim_matches(|c: char| c == '\u{fffd}' || c.is_control())
                .trim()
                .to_string()
        })
        .filter(|field| !field.is_empty())
        .collect()
}

struct WriteChunks<'a> {
    addr: u32,
    data: &'a [u8],
    chunk_size: usize,
    cancel: &'a CancelToken,
    phase: Phase,
}

/// Build the 516-byte payload of the vendor offline-project configuration
/// command (`0x44`): big-endian `u32` length followed by up to 512 bytes of
/// configuration data, padded with `0xFF`.
pub fn encode_project_config(config: &[u8]) -> Result<Vec<u8>> {
    if config.len() > OFFLINE_CONFIG_MAX_BYTES {
        return Err(Error::InvalidArgument(format!(
            "XTW-3 离线工程配置 {} 字节超出 512 字节上限",
            config.len()
        )));
    }
    let mut payload = Vec::with_capacity(4 + OFFLINE_CONFIG_MAX_BYTES);
    payload.extend_from_slice(&(config.len() as u32).to_be_bytes());
    payload.extend_from_slice(config);
    payload.resize(4 + OFFLINE_CONFIG_MAX_BYTES, 0xFF);
    Ok(payload)
}

/// XTW-3 programmer session backed by the USB mass-storage mailbox volume.
pub struct Xtw3Programmer {
    info: ProgrammerInfo,
    write_path: String,
    read_path: String,
    write_handle: HANDLE,
    read_handle: HANDLE,
    started: Instant,
    stats: BusStats,
    fault: Option<String>,
    socket_mode: SocketMode,
    socket_status: Option<[bool; 2]>,
    last_chip_type: u8,
}

impl Xtw3Programmer {
    fn ensure_ready(&self) -> Result<()> {
        if let Some(reason) = &self.fault {
            return Err(Error::Usb(format!(
                "XTW-3 会话已失效（{reason}）；请重新插拔设备后重新连接"
            )));
        }
        if self.write_handle == INVALID_HANDLE_VALUE || self.read_handle == INVALID_HANDLE_VALUE {
            return Err(Error::DeviceNotFound("XTW-3 已断开连接".into()));
        }
        Ok(())
    }

    fn note_fault(&mut self, reason: String) {
        if self.fault.is_none() {
            self.fault = Some(reason);
        }
    }

    fn close_handles(&mut self) {
        close_handle(&mut self.write_handle);
        close_handle(&mut self.read_handle);
    }

    fn write_raw(&mut self, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let rounded = round_up_sector(data.len());
        if rounded > MAILBOX_BYTES {
            return Err(Error::InvalidArgument(format!(
                "XTW-3 邮箱写入 {rounded} 字节超出 4 KiB"
            )));
        }
        let mut buf = AlignedBuf::zeroed(rounded)?;
        buf.as_mut_slice()[..data.len()].copy_from_slice(data);
        let pos = unsafe { SetFilePointer(self.write_handle, 0, ptr::null_mut(), FILE_BEGIN) };
        if pos == u32::MAX {
            let err = unsafe { GetLastError() };
            let reason = format!("写指针复位失败（Win32 错误 {err}）");
            self.note_fault(reason.clone());
            return Err(win_error("写", &self.write_path, err));
        }
        let mut written = 0u32;
        let ok = unsafe {
            WriteFile(
                self.write_handle,
                buf.as_slice().as_ptr(),
                rounded as u32,
                &mut written,
                ptr::null_mut(),
            )
        };
        if ok == 0 || written as usize != rounded {
            let err = unsafe { GetLastError() };
            let reason = format!("写入 {written}/{rounded} 字节，Win32 错误 {err}");
            self.note_fault(reason);
            return Err(win_error("写", &self.write_path, err));
        }
        self.stats.usb_transfers += 1;
        self.stats.bytes_out += data.len() as u64;
        Ok(())
    }

    fn read_raw(&mut self, len: usize) -> Result<Vec<u8>> {
        let rounded = round_up_sector(len.max(1));
        if rounded > MAILBOX_BYTES {
            return Err(Error::InvalidArgument(format!(
                "XTW-3 邮箱读取 {rounded} 字节超出 4 KiB"
            )));
        }
        let mut buf = AlignedBuf::zeroed(rounded)?;
        let pos = unsafe { SetFilePointer(self.read_handle, 0, ptr::null_mut(), FILE_BEGIN) };
        if pos == u32::MAX {
            let err = unsafe { GetLastError() };
            let reason = format!("读指针复位失败（Win32 错误 {err}）");
            self.note_fault(reason.clone());
            return Err(win_error("读", &self.read_path, err));
        }
        let mut read = 0u32;
        let ok = unsafe {
            ReadFile(
                self.read_handle,
                buf.as_mut_slice().as_mut_ptr(),
                rounded as u32,
                &mut read,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            let reason = format!("读取失败，Win32 错误 {err}");
            self.note_fault(reason);
            return Err(win_error("读", &self.read_path, err));
        }
        self.stats.usb_transfers += 1;
        self.stats.bytes_in += read as u64;
        Ok(buf.as_slice()[..read as usize].to_vec())
    }

    fn exchange(&mut self, cmd: u8, params: &[u8]) -> Result<FrameResponse> {
        let frame = build_frame(cmd, params)?;
        self.write_raw(&frame)?;
        let deadline = Instant::now() + IO_TIMEOUT;
        loop {
            std::thread::sleep(EXCHANGE_DELAY);
            let raw = self.read_raw(SECTOR_BYTES)?;
            if let Some(response) = parse_response(&raw) {
                self.stats.transactions += 1;
                return Ok(response);
            }
            if Instant::now() >= deadline {
                return Err(Error::Protocol(format!(
                    "XTW-3 命令 0x{cmd:02X} 无有效响应（Read.Temp 前 12 字节: {}）",
                    raw.iter()
                        .take(12)
                        .map(|b| format!("{b:02X}"))
                        .collect::<Vec<_>>()
                        .join(" ")
                )));
            }
        }
    }

    fn send_token(&mut self, value: u16) -> Result<()> {
        let frame = build_frame(CMD_TOKEN, &value.to_be_bytes())?;
        self.write_raw(&frame)?;
        std::thread::sleep(EXCHANGE_DELAY);
        Ok(())
    }

    fn query_text(&mut self, cmd: u8) -> Result<String> {
        let resp = self.exchange(cmd, &[])?;
        if resp.status != 0 {
            return Err(Error::Protocol(format!(
                "XTW-3 信息命令 0x{cmd:02X} 返回状态 0x{:02X}",
                resp.status
            )));
        }
        Ok(parse_ascii_field(&resp.payload))
    }

    fn query_bundle_fields(&mut self) -> Vec<String> {
        match self.exchange(CMD_INFO_BUNDLE, &[]) {
            Ok(resp) if resp.status == 0 => parse_info_fields(&resp.payload),
            _ => Vec::new(),
        }
    }

    /// Upload the offline-project configuration blob through command `0x44`.
    /// This only sends the 516-byte configuration frame; image data and the
    /// project file format are handled by the caller.
    pub fn upload_offline_config(&mut self, config: &[u8]) -> Result<()> {
        self.ensure_ready()?;
        let payload = encode_project_config(config)?;
        let resp = self.exchange(CMD_PROJECT_CONFIG, &payload)?;
        if resp.status != 0 {
            return Err(Error::Protocol(format!(
                "XTW-3 离线工程配置上传被拒绝（状态 0x{:02X}）",
                resp.status
            )));
        }
        Ok(())
    }

    /// Write an image to the XTW-3 onboard (offline-project) storage using the
    /// vendor channel-1/chip-type-1 `0x35` stream (0x800-byte chunks padded
    /// with 0xFF). The onboard flash handles erase/program internally.
    pub fn write_offline_image(
        &mut self,
        data: &[u8],
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<()> {
        self.ensure_ready()?;
        if data.is_empty() {
            return Err(Error::InvalidArgument("XTW-3 板载存储写入数据为空".into()));
        }
        if data.len() > OFFLINE_MAX_BYTES as usize {
            return Err(Error::InvalidArgument(format!(
                "XTW-3 板载存储镜像 {} 字节超出 16 MiB 上限",
                data.len()
            )));
        }
        let len = u32::try_from(data.len())
            .map_err(|_| Error::InvalidArgument("XTW-3 板载存储长度超出 32 位".into()))?;
        let params = Xtw3ChipParams {
            chip_type: OFFLINE_CHIP_TYPE,
            voltage: 0,
            chip_para: 0,
            chip_para1: 0,
            page_size: 0x100,
            capacity: len,
        };
        self.write_chunks_for(
            OFFLINE_CHANNEL,
            params,
            WriteChunks {
                addr: 0,
                data,
                chunk_size: OFFLINE_WRITE_CHUNK,
                cancel,
                phase: Phase::Programming,
            },
            progress,
        )
    }

    /// Read `len` bytes from the XTW-3 onboard (offline-project) storage using
    /// channel 1, chip type 1 and 0x1000-byte blocks (vendor verify pattern).
    pub fn read_offline_image(
        &mut self,
        len: u32,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<Vec<u8>> {
        self.ensure_ready()?;
        if len > OFFLINE_MAX_BYTES {
            return Err(Error::InvalidArgument(format!(
                "XTW-3 板载存储读取长度 0x{len:X} 超出 16 MiB 上限"
            )));
        }
        let mut out = Vec::with_capacity(len as usize);
        let mut addr = 0u32;
        while addr < len {
            cancel.checkpoint()?;
            let take = ((len - addr) as usize).min(OFFLINE_READ_BLOCK);
            let block = self.read_block_once_for(
                OFFLINE_CHANNEL,
                OFFLINE_CHIP_TYPE,
                addr,
                len,
                take,
                cancel,
            )?;
            out.extend_from_slice(&block[..take]);
            addr += take as u32;
            progress(Progress::new(
                Phase::Reading,
                u64::from(addr),
                u64::from(len),
            ));
        }
        Ok(out)
    }

    /// Read back the onboard storage image and compare it byte-for-byte with
    /// `data`.
    pub fn verify_offline_image(
        &mut self,
        data: &[u8],
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let len = u32::try_from(data.len())
            .map_err(|_| Error::InvalidArgument("XTW-3 板载存储长度超出 32 位".into()))?;
        let readback = self.read_offline_image(len, cancel, &mut |_| {})?;
        for (index, (expected, actual)) in data.iter().zip(readback.iter()).enumerate() {
            if expected != actual {
                return Err(Error::VerifyMismatch {
                    offset: index as u64,
                    expected: *expected,
                    actual: *actual,
                });
            }
        }
        progress(Progress::new(
            Phase::Verifying,
            data.len() as u64,
            data.len() as u64,
        ));
        Ok(())
    }

    fn channel_byte(&self) -> u8 {
        self.socket_mode.channel_byte()
    }

    fn query_socket_status(&mut self, chip_type: u8) -> Result<SocketState> {
        let resp = self.exchange(CMD_SOCKET_STATUS, &[chip_type])?;
        let available = if resp.status == 0 && resp.payload.len() >= 2 {
            let status = [resp.payload[0] == 0, resp.payload[1] == 0];
            self.socket_status = Some(status);
            Some(status)
        } else {
            self.socket_status = None;
            None
        };
        Ok(SocketState {
            mode: self.socket_mode,
            available: available.unwrap_or([false; 2]),
            presence_known: available.is_some(),
        })
    }

    fn ensure_dual_sockets_present(&mut self, params: Xtw3ChipParams) -> Result<()> {
        if self.socket_mode != SocketMode::Dual {
            return Ok(());
        }
        // Vendor read/write/erase handlers query 0x38 and reject dual mode
        // when only one channel contains a chip. Older firmware may answer
        // 0x38 with an empty generic ACK; in that case keep going and let the
        // firmware decide instead of blocking on an unknown status.
        let state = self.query_socket_status(params.chip_type)?;
        if state.presence_known && state.available != [true, true] {
            return Err(Error::Unsupported(format!(
                "XTW-3 一拖二模式需要 CH1 与 CH2 均检测到芯片（0x38 状态: CH1={}，CH2={}）；请确认两路均已放入芯片或切换到普通模式",
                if state.available[0] {
                    "有芯片"
                } else {
                    "无芯片"
                },
                if state.available[1] {
                    "有芯片"
                } else {
                    "无芯片"
                },
            )));
        }
        Ok(())
    }

    fn configure(&mut self, params: Xtw3ChipParams) -> Result<()> {
        let payload = params.configure_payload();
        let mut last_status = 0u8;
        for attempt in 0..FRAME_RETRIES {
            let resp = self.exchange(CMD_CONFIGURE, &payload)?;
            last_status = resp.status;
            if resp.status == 0 {
                self.last_chip_type = params.chip_type;
                return Ok(());
            }
            // The reference app retries configure up to seven times on the
            // two soft-reject codes 0xFE/0xFF.
            if !matches!(resp.status, 0xFE | 0xFF) {
                break;
            }
            if attempt + 1 < FRAME_RETRIES {
                std::thread::sleep(EXCHANGE_DELAY);
            }
        }
        Err(Error::Protocol(format!(
            "XTW-3 芯片参数配置被拒绝（状态 0x{last_status:02X}）"
        )))
    }

    fn detect(&mut self) -> Result<MemoryDetection> {
        let resp = self.exchange(CMD_DETECT, &[])?;
        if resp.status != 0 {
            return Err(Error::Protocol(format!(
                "XTW-3 芯片检测返回状态 0x{:02X}",
                resp.status
            )));
        }
        if resp.payload.len() < 6 {
            return Ok(no_chip_detection(
                "未检测到芯片（XTW-3 0x31 返回空检测结果）",
            ));
        }
        let id = u32::from_be_bytes([
            resp.payload[0],
            resp.payload[1],
            resp.payload[2],
            resp.payload[3],
        ]);
        let flag1 = resp.payload[4];
        let flag2 = resp.payload[5];
        if id == 0 || flag1 != 0 {
            return Ok(no_chip_detection(&format!(
                "未检测到芯片（XTW-3 0x31 原始结果 ID=0x{id:08X}, flags=0x{flag1:02X}/0x{flag2:02X}）"
            )));
        }
        if id & 0xFF00_0000 == 0x2400_0000 {
            return Ok(MemoryDetection {
                family: ChipFamily::I2cEeprom,
                id: None,
                notes: vec![format!(
                    "检测到 24 系列 EEPROM（XTW-3 返回 0x{id:08X}）；24 系列无标准 ID，请手动选择型号"
                )],
            });
        }
        Ok(MemoryDetection {
            family: ChipFamily::SpiNor,
            id: Some(vec![(id >> 16) as u8, (id >> 8) as u8, id as u8]),
            notes: Vec::new(),
        })
    }

    fn read_block_once(
        &mut self,
        params: Xtw3ChipParams,
        addr: u32,
        total_len: u32,
        block_len: usize,
        cancel: &CancelToken,
    ) -> Result<Vec<u8>> {
        let channel = self.channel_byte();
        self.read_block_once_for(
            channel,
            params.chip_type,
            addr,
            total_len,
            block_len,
            cancel,
        )
    }

    fn read_block_once_for(
        &mut self,
        channel: u8,
        chip_type: u8,
        addr: u32,
        total_len: u32,
        block_len: usize,
        cancel: &CancelToken,
    ) -> Result<Vec<u8>> {
        let mut payload = Vec::with_capacity(12);
        payload.push(channel);
        payload.push(chip_type);
        payload.extend_from_slice(&addr.to_be_bytes());
        payload.extend_from_slice(&total_len.to_be_bytes());
        payload.push((block_len >> 8) as u8);
        payload.push(block_len as u8);
        let frame = build_frame(CMD_BLOCK_READ, &payload)?;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if cancel.is_cancelled() {
                let _ = self.write_raw(&[0x55, 0x56, 0xAA, 0xAB, 0xFF]);
                return Err(Error::Cancelled);
            }
            self.write_raw(&frame)?;
            std::thread::sleep(EXCHANGE_DELAY);
            let raw = self.read_raw(block_len)?;
            if raw.len() < block_len {
                return Err(Error::Protocol(format!(
                    "XTW-3 读取 0x{addr:X} 时 Read.Temp 只返回 {} / {block_len} 字节",
                    raw.len()
                )));
            }
            let block = &raw[..block_len];
            if block_has_busy_sentinel(block) {
                if Instant::now() >= deadline {
                    return Err(Error::Timeout {
                        phase: "XTW-3 block read",
                        timeout_ms: 5_000,
                    });
                }
                continue;
            }
            return Ok(block.to_vec());
        }
    }

    fn read_range(
        &mut self,
        chip: &ChipSpec,
        range: ByteRange,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<Vec<u8>> {
        self.send_token(1)?;
        let result = self.read_data(chip, range, cancel, progress);
        let _ = self.send_token(0);
        result
    }

    /// Read a range without sending 0x20 progress tokens; callers wrap it
    /// with the reference token sequence.
    fn read_data(
        &mut self,
        chip: &ChipSpec,
        range: ByteRange,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<Vec<u8>> {
        let params = Xtw3ChipParams::from_chip(chip)?;
        range.validate(chip.size_bytes, "XTW-3 read")?;
        let start = u32::try_from(range.offset)
            .map_err(|_| Error::InvalidArgument("XTW-3 读取起始地址超出 32 位".into()))?;
        let end = range
            .end()
            .ok_or_else(|| Error::InvalidArgument("XTW-3 读取范围溢出".into()))?;
        let end_u32 = u32::try_from(end)
            .map_err(|_| Error::InvalidArgument("XTW-3 读取结束地址超出 32 位".into()))?;
        let total = end_u32 - start;
        self.configure(params)?;
        self.ensure_dual_sockets_present(params)?;
        let block_size = read_block_size(params.chip_type, params.page_size);
        let mut out = Vec::with_capacity(range.len as usize);
        let mut addr = start;
        while addr < end_u32 {
            cancel.checkpoint()?;
            let remaining = (end_u32 - addr) as usize;
            let take = remaining.min(block_size);
            let block = self.read_block_once(params, addr, total, take, cancel)?;
            out.extend_from_slice(&block[..take]);
            addr += take as u32;
            progress(Progress::new(
                Phase::Reading,
                u64::from(addr - start),
                range.len,
            ));
        }
        Ok(out)
    }

    fn write_chunks(
        &mut self,
        params: Xtw3ChipParams,
        request: WriteChunks<'_>,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<()> {
        let channel = self.channel_byte();
        self.write_chunks_for(channel, params, request, progress)
    }

    fn write_chunks_for(
        &mut self,
        channel: u8,
        params: Xtw3ChipParams,
        request: WriteChunks<'_>,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<()> {
        let WriteChunks {
            addr,
            data,
            chunk_size,
            cancel,
            phase,
        } = request;
        let total_for_progress = data.len() as u64;
        let mut payload = Vec::with_capacity(12);
        payload.push(channel);
        payload.push(params.chip_type);
        payload.extend_from_slice(&addr.to_be_bytes());
        payload.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let chunk_u16 = u16::try_from(chunk_size)
            .map_err(|_| Error::Unsupported(format!("XTW-3 写入块大小 {chunk_size} 超出 65535")))?;
        payload.extend_from_slice(&chunk_u16.to_be_bytes());
        let frame = build_frame(CMD_BLOCK_WRITE, &payload)?;
        self.write_raw(&frame)?;
        std::thread::sleep(EXCHANGE_DELAY);

        let mut done = 0usize;
        while done < data.len() {
            if cancel.is_cancelled() {
                let _ = self.write_raw(&[0x55, 0x56, 0xAA, 0xAB, 0xFF]);
                return Err(Error::Cancelled);
            }
            let take = (data.len() - done).min(chunk_size);
            let mut chunk = vec![0xFFu8; chunk_size];
            chunk[..take].copy_from_slice(&data[done..done + take]);
            self.write_raw(&chunk)?;
            done += take;
            self.stats.transactions += 1;
            let target_done = (done as u64).min(total_for_progress);
            progress(Progress::new(phase, target_done, total_for_progress));
            if matches!(params.chip_type, 2 | 3 | 5 | 6) {
                std::thread::sleep(Duration::from_millis(200));
            } else {
                std::thread::yield_now();
            }
        }
        if matches!(params.chip_type, 2 | 3 | 5 | 6) {
            std::thread::sleep(Duration::from_millis(500));
        }
        Ok(())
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
        if range.len == 0 {
            return Ok(());
        }
        self.send_token(1)?;
        let result = self.write_data(chip, range, data, cancel, phase, progress);
        match result {
            Ok(()) => {
                let _ = self.send_token(0);
                let _ = self.send_token(0x64);
                Ok(())
            }
            Err(err) => {
                let _ = self.send_token(3);
                let _ = self.send_token(0);
                Err(err)
            }
        }
    }

    /// Program a range without sending 0x20 tokens.
    fn write_data(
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
                "XTW-3 write data length {} does not match range length {}",
                data.len(),
                range.len
            )));
        }
        if range.len == 0 {
            return Ok(());
        }
        let params = Xtw3ChipParams::from_chip(chip)?;
        range.validate(chip.size_bytes, "XTW-3 write")?;
        let page_size = u64::from(params.page_size);
        let target_end = range
            .end()
            .ok_or_else(|| Error::InvalidArgument("XTW-3 写入范围溢出".into()))?;
        let aligned_start = range.offset / page_size * page_size;
        let aligned_end = target_end.div_ceil(page_size) * page_size;
        if aligned_end > chip.size_bytes {
            return Err(Error::InvalidArgument(format!(
                "XTW-3 页对齐写入结束于 0x{aligned_end:X}，超出芯片容量 0x{:X}",
                chip.size_bytes
            )));
        }
        let aligned_len = aligned_end - aligned_start;
        let aligned_range = ByteRange::new(aligned_start, aligned_len);
        let aligned_data = if params.chip_type == CHIP_TYPE_SPI_FLASH_25 {
            let mut buf = vec![0xFFu8; aligned_len as usize];
            let dst = (range.offset - aligned_start) as usize;
            buf[dst..dst + data.len()].copy_from_slice(data);
            buf
        } else if aligned_range == range {
            data.to_vec()
        } else {
            cancel.checkpoint()?;
            let mut existing = self.read_data(chip, aligned_range, cancel, &mut |_progress| {})?;
            let dst = (range.offset - aligned_start) as usize;
            existing[dst..dst + data.len()].copy_from_slice(data);
            existing
        };
        let start = u32::try_from(aligned_start)
            .map_err(|_| Error::InvalidArgument("XTW-3 写入地址超出 32 位".into()))?;
        u32::try_from(aligned_len)
            .map_err(|_| Error::InvalidArgument("XTW-3 写入长度超出 32 位".into()))?;
        let chunk_size = write_chunk_size(params.chip_type, chip.size_bytes, params.page_size);
        self.configure(params)?;
        self.ensure_dual_sockets_present(params)?;
        self.write_chunks(
            params,
            WriteChunks {
                addr: start,
                data: &aligned_data,
                chunk_size,
                cancel,
                phase,
            },
            &mut |p| {
                let scaled_done = p.done.min(aligned_len).saturating_mul(range.len) / aligned_len;
                progress(Progress {
                    done: scaled_done,
                    total: range.len,
                    ..p
                });
            },
        )
    }

    fn erase_range(
        &mut self,
        chip: &ChipSpec,
        range: ByteRange,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<()> {
        if range.len == 0 {
            return Ok(());
        }
        self.send_token(1)?;
        let result = self.erase_impl(chip, range, cancel, progress);
        match result {
            Ok(()) => {
                let _ = self.send_token(0x64);
                let _ = self.send_token(0);
                Ok(())
            }
            Err(err) => {
                let _ = self.send_token(3);
                let _ = self.send_token(0);
                Err(err)
            }
        }
    }

    fn erase_impl(
        &mut self,
        chip: &ChipSpec,
        range: ByteRange,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<()> {
        let params = Xtw3ChipParams::from_chip(chip)?;
        range.validate(chip.size_bytes, "XTW-3 erase")?;
        if self.socket_mode == SocketMode::Dual {
            self.ensure_dual_sockets_present(params)?;
        }
        let full_chip = range.offset == 0 && range.len == chip.size_bytes;
        if full_chip {
            self.configure(params)?;
            if matches!(
                params.chip_type,
                CHIP_TYPE_SPI_FLASH_25 | CHIP_TYPE_DATAFLASH_45 | CHIP_TYPE_SWD_ARM
            ) {
                return self.erase_hardware(params, chip, cancel, progress);
            }
            // I2C, 25/95 EEPROM and Microwire erase by streaming 0xFF through
            // 0x35; the vendor host does not poll 0x32 afterwards for these
            // types (write_chunks already performs the trailing 500 ms wait).
            let blank = vec![0xFFu8; chip.size_bytes as usize];
            let chunk = erase_chunk_size(params.chip_type, chip.size_bytes, params.page_size);
            return self.write_chunks(
                params,
                WriteChunks {
                    addr: 0,
                    data: &blank,
                    chunk_size: chunk,
                    cancel,
                    phase: Phase::Erasing,
                },
                progress,
            );
        }
        if matches!(params.chip_type, CHIP_TYPE_SPI_FLASH_25 | CHIP_TYPE_SWD_ARM) {
            // The XTW-3 0x32 erase command has no address field and erases the
            // whole target. For a partial erase request, preserve bytes outside
            // the range by reading the whole chip, erasing, and restoring the
            // full image with the requested range set to 0xFF.
            let full_range = ByteRange::full(chip.size_bytes);
            let mut image = self.read_data(chip, full_range, cancel, &mut |_| {})?;
            let end = range
                .end()
                .ok_or_else(|| Error::InvalidArgument("XTW-3 擦除范围溢出".into()))?;
            let dst_start = range.offset as usize;
            let dst_end = end as usize;
            image[dst_start..dst_end].fill(0xFF);
            self.configure(params)?;
            self.erase_hardware(params, chip, cancel, &mut |_| {})?;
            self.write_data(
                chip,
                full_range,
                &image,
                cancel,
                Phase::Erasing,
                &mut |_| {},
            )?;
            progress(Progress::new(Phase::Erasing, range.len, range.len));
            return Ok(());
        }
        // 24/25/95 EEPROM, Microwire and DataFlash partial erase is an 0xFF
        // write of the requested range (page-preserving read-modify-write in
        // write_data).
        let blank = vec![0xFFu8; range.len as usize];
        self.write_data(chip, range, &blank, cancel, Phase::Erasing, progress)
    }

    /// Execute one 0x32 erase phase using the vendor helper's return-code
    /// convention: 0 = status/payload 0x55, 1 = wrong payload, 3 = wrong
    /// response length, 0xFF = transport or frame failure.
    fn erase_phase(&mut self, params: Xtw3ChipParams, phase: u8) -> u8 {
        let payload = [self.channel_byte(), params.chip_type, phase];
        match self.exchange(CMD_ERASE_STATUS, &payload) {
            Ok(resp) => {
                if resp.status != 0 {
                    0xFF
                } else if resp.payload.len() != 1 {
                    3
                } else if resp.payload[0] == 0x55 {
                    0
                } else {
                    1
                }
            }
            Err(_) => 0xFF,
        }
    }

    fn erase_hardware(
        &mut self,
        params: Xtw3ChipParams,
        chip: &ChipSpec,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<()> {
        let total = chip.size_bytes;
        let _ = self.erase_phase(params, 0xFF);
        progress(Progress::new(Phase::Erasing, 0, total));
        std::thread::sleep(Duration::from_millis(300));
        let mut start = self.erase_phase(params, 0x00);
        if start == 0xFF {
            start = self.erase_phase(params, 0x00);
        }
        let _ = start;
        for attempt in 0..100u32 {
            cancel.check()?;
            let result = self.erase_phase(params, 0x01);
            if result == 0 {
                progress(Progress::new(Phase::Erasing, total, total));
                return Ok(());
            }
            progress(Progress::new(
                Phase::Erasing,
                total
                    .saturating_mul(u64::from(attempt))
                    .checked_div(100)
                    .unwrap_or(0)
                    .min(total.saturating_sub(1)),
                total,
            ));
            std::thread::sleep(Duration::from_secs(2));
            if params.chip_type == CHIP_TYPE_DATAFLASH_45 {
                std::thread::sleep(Duration::from_millis(300));
            }
        }
        Err(Error::Timeout {
            phase: "XTW-3 erase poll",
            timeout_ms: 200_000,
        })
    }
}

impl Drop for Xtw3Programmer {
    fn drop(&mut self) {
        self.close_handles();
    }
}

pub fn open(index: Option<usize>) -> Result<Box<dyn Programmer>> {
    Ok(Box::new(open_device(index)?))
}

/// Open an XTW-3 by its stable `xtw3:{drive}` id. Drive letters can shift,
/// so the id is resolved against a fresh volume scan at open time.
pub fn open_by_id(id: &str) -> Result<Box<dyn Programmer>> {
    let root = id
        .strip_prefix("xtw3:")
        .filter(|root| !root.is_empty())
        .ok_or_else(|| Error::InvalidArgument(format!("无效的 XTW-3 设备标识: {id}")))?;
    let Some(volume) = discover_volumes().into_iter().find(|volume| {
        volume
            .root
            .trim_end_matches('\\')
            .eq_ignore_ascii_case(root)
    }) else {
        return Err(Error::DeviceNotFound(
            "未找到 XTW-3 可移动磁盘（卷容量 18,944 字节，VID 1a86:5722）".into(),
        ));
    };
    Ok(Box::new(open_volume(volume)?))
}

/// Open an XTW-3 device and return the concrete type so offline-storage
/// methods can be called directly.
pub fn open_device(index: Option<usize>) -> Result<Xtw3Programmer> {
    let wanted = index.unwrap_or(0);
    let volumes = discover_volumes();
    let Some(volume) = volumes.get(wanted) else {
        return Err(Error::DeviceNotFound(
            "未找到 XTW-3 可移动磁盘（卷容量 18,944 字节，VID 1a86:5722）".into(),
        ));
    };
    open_volume(volume.clone())
}

fn open_volume(volume: Xtw3Volume) -> Result<Xtw3Programmer> {
    pre_size_mailbox(&volume.write_path)?;
    pre_size_mailbox(&volume.read_path)?;
    let write_handle = open_unbuffered(
        &volume.write_path,
        GENERIC_READ | GENERIC_WRITE,
        "Write.Temp",
    )?;
    let read_handle = match open_unbuffered(&volume.read_path, GENERIC_READ, "Read.Temp") {
        Ok(handle) => handle,
        Err(err) => {
            let mut write_handle = write_handle;
            close_handle(&mut write_handle);
            return Err(err);
        }
    };
    let mut programmer = Xtw3Programmer {
        info: ProgrammerInfo {
            id: "xtw3".into(),
            name: "XTW-3".into(),
            detail: format!("USB 大容量存储 · {}", volume.root),
            capabilities: ProgrammerCapabilities::XTW3,
        },
        write_path: volume.write_path.clone(),
        read_path: volume.read_path.clone(),
        write_handle,
        read_handle,
        started: Instant::now(),
        stats: BusStats::default(),
        fault: None,
        socket_mode: SocketMode::Normal,
        socket_status: None,
        last_chip_type: CHIP_TYPE_SPI_FLASH_25,
    };
    let mut version = String::new();
    let name = match programmer.query_text(CMD_INFO_NAME) {
        Ok(value) if !value.is_empty() => value,
        _ => match programmer.query_text(CMD_INFO_VERSION) {
            Ok(value) if !value.is_empty() => {
                version = value;
                "XTW-3".to_string()
            }
            _ => {
                programmer.close_handles();
                return Err(Error::DriverUnavailable {
                    device: "XTW-3 (USB 大容量存储)".into(),
                    hint: "XTW-3 邮箱文件已打开，但设备未响应信息查询命令（0x13/0x10）。请关闭占用该盘符的官方上位机并重新插拔设备后重试。".into(),
                });
            }
        },
    };
    if version.is_empty() {
        version = programmer.query_text(CMD_INFO_VERSION).unwrap_or_default();
    }
    let mut serial = programmer.query_text(CMD_INFO_SERIAL).unwrap_or_default();
    let bundle = programmer.query_bundle_fields();
    // 0x11 live reply: [hardware, firmware, serial, product]. Use it only to
    // fill missing fields and to surface the hardware revision.
    let hardware = bundle.first().cloned().unwrap_or_default();
    if version.is_empty() {
        version = bundle.get(1).cloned().unwrap_or_default();
    }
    if serial.is_empty() {
        serial = bundle.get(2).cloned().unwrap_or_default();
    }
    let name = if name.is_empty() {
        bundle.get(3).cloned().unwrap_or_else(|| "XTW-3".into())
    } else {
        name
    };
    if !name.is_empty() {
        programmer.info.name = name;
    }
    let mut detail = format!("USB 大容量存储 · {}", volume.root);
    if !hardware.is_empty() {
        detail.push_str(" · 硬件 ");
        detail.push_str(&hardware);
    }
    if !version.is_empty() {
        detail.push_str(" · 固件 ");
        detail.push_str(&version);
    }
    if !serial.is_empty() {
        detail.push_str(" · 序列号 ");
        detail.push_str(&serial);
    }
    programmer.info.detail = detail;
    Ok(programmer)
}

impl Programmer for Xtw3Programmer {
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
        self.erase_range(chip, range, cancel, progress)
    }

    fn now(&mut self) -> Duration {
        self.started.elapsed()
    }

    fn delay(&mut self, duration: Duration) {
        if !duration.is_zero() {
            std::thread::sleep(duration);
        }
    }

    fn stats(&self) -> BusStats {
        self.stats
    }

    fn reset_stats(&mut self) {
        self.stats = BusStats::default();
    }

    fn supports_socket_mode(&self) -> bool {
        true
    }

    fn socket_state(&self) -> Option<SocketState> {
        let (available, presence_known) = match self.socket_status {
            Some(status) => (status, true),
            None => ([false; 2], false),
        };
        Some(SocketState {
            mode: self.socket_mode,
            available,
            presence_known,
        })
    }

    fn set_socket_mode(&mut self, mode: SocketMode) -> Result<()> {
        self.socket_mode = mode;
        Ok(())
    }

    fn refresh_socket_status(&mut self, chip: Option<&ChipSpec>) -> Result<SocketState> {
        self.ensure_ready()?;
        let chip_type = match chip {
            Some(chip) => Xtw3ChipParams::from_chip(chip)?.chip_type,
            None => self.last_chip_type,
        };
        self.query_socket_status(chip_type)
    }

    fn close(&mut self) -> Result<()> {
        self.close_handles();
        Ok(())
    }
}

/// Flash an XTW-3 `.iap` firmware package over the BOOT protocol.
///
/// This is the entry point wired to the app's explicit firmware-update
/// confirmation dialog; normal programmer operations never call it. The
/// `.iap` container is validated with the vendor layout and its `iap.bin`
/// payload is padded with 0xFF to 1024-byte blocks, streamed with `0xF1`,
/// verified with `0xF3`, and applied/rebooted with `0xF2`. Returns the
/// reconnected device's information detail after the application firmware
/// starts again.
pub fn flash_iap_firmware_file(
    path: &std::path::Path,
    progress: &mut dyn FnMut(crate::xtw5::FirmwareFlashProgress),
) -> Result<String> {
    firmware_update::flash_iap_file(path, progress)
}

/// Firmware-update interfaces (`0xF0`..`0xF3`).
///
/// DANGER: these functions switch the XTW-3 into its bootloader update mode.
/// They are only reachable through [`flash_iap_firmware_file`] after explicit
/// user confirmation in the app; do not call them without a verified local
/// firmware image (an `.iap` package matching this XTW-3 hardware) and a
/// recovery procedure. Normal programmer operations must never invoke this
/// module.
pub mod firmware_update {
    use super::*;
    use crate::xtw5::{FirmwareFlashPhase, FirmwareFlashProgress, md5};

    /// IAP chunk size used by command 0xF1.
    pub const IAP_CHUNK_SIZE: usize = 0x400;
    const IAP_RETRIES: usize = 16;

    fn prepare_iap_image(image: &[u8]) -> Result<(Vec<u8>, [u8; 16], u32)> {
        if image.is_empty() {
            return Err(Error::InvalidArgument("XTW-3 IAP image is empty".into()));
        }
        let chunks = image.len().div_ceil(IAP_CHUNK_SIZE);
        let padded_len = chunks
            .checked_mul(IAP_CHUNK_SIZE)
            .ok_or_else(|| Error::InvalidArgument("XTW-3 IAP image too large".into()))?;
        let padded_len_u32 = u32::try_from(padded_len)
            .map_err(|_| Error::InvalidArgument("XTW-3 IAP image too large".into()))?;
        if padded_len < image.len() || padded_len_u32 as usize != padded_len {
            return Err(Error::InvalidArgument(
                "XTW-3 IAP image size overflow".into(),
            ));
        }
        let mut padded = vec![0xFFu8; padded_len];
        padded[..image.len()].copy_from_slice(image);
        let digest = md5(&padded);
        Ok((padded, digest, padded_len_u32))
    }

    fn reopen_after_bootloader(programmer: &mut Xtw3Programmer) -> Result<()> {
        // Wait for the mass-storage volume to disappear, then for the
        // bootloader volume to reappear (reference: poll discovery, reset
        // session, sleep 2 s, poll until volume returns).
        let deadline = Instant::now() + Duration::from_secs(5);
        while !discover_volumes().is_empty() {
            if Instant::now() >= deadline {
                return Err(Error::Timeout {
                    phase: "XTW-3 entering bootloader",
                    timeout_ms: 5_000,
                });
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        std::thread::sleep(Duration::from_secs(2));
        let deadline = Instant::now() + Duration::from_secs(15);
        let volume = loop {
            if let Some(volume) = discover_volumes().into_iter().next() {
                break volume;
            }
            if Instant::now() >= deadline {
                return Err(Error::Timeout {
                    phase: "XTW-3 bootloader volume",
                    timeout_ms: 15_000,
                });
            }
            std::thread::sleep(Duration::from_millis(200));
        };
        pre_size_mailbox(&volume.write_path)?;
        pre_size_mailbox(&volume.read_path)?;
        let write_handle = open_unbuffered(
            &volume.write_path,
            GENERIC_READ | GENERIC_WRITE,
            "Write.Temp",
        )?;
        let read_handle = match open_unbuffered(&volume.read_path, GENERIC_READ, "Read.Temp") {
            Ok(handle) => handle,
            Err(err) => {
                let mut write_handle = write_handle;
                close_handle(&mut write_handle);
                return Err(err);
            }
        };
        programmer.close_handles();
        programmer.write_path = volume.write_path;
        programmer.read_path = volume.read_path;
        programmer.write_handle = write_handle;
        programmer.read_handle = read_handle;
        programmer.fault = None;
        // Handshake with cmd 0x10 in bootloader mode; failure aborts.
        let handshake = programmer.exchange(CMD_INFO_VERSION, &[])?;
        if handshake.status != 0 {
            return Err(Error::Protocol(format!(
                "XTW-3 bootloader handshake 0x10 failed (status 0x{:02X})",
                handshake.status
            )));
        }
        programmer.info.detail = format!("USB 大容量存储 · {} · BOOT", volume.root);
        Ok(())
    }

    /// Enter bootloader update mode (`0xF0`), poll the volume transition and
    /// reconnect with the bootloader handshake. Never call without a verified
    /// firmware image and recovery path.
    pub fn enter_bootloader(programmer: &mut Xtw3Programmer) -> Result<()> {
        programmer.ensure_ready()?;
        let response = programmer.exchange(CMD_FW_BOOT_ENTRY, &[])?;
        if response.status != 0 {
            return Err(Error::Protocol(format!(
                "XTW-3 0xF0 boot entry failed (status 0x{:02X})",
                response.status
            )));
        }
        programmer.close_handles();
        reopen_after_bootloader(programmer)
    }

    /// Send one 1024-byte IAP data chunk (`0xF1`): payload is
    /// `u32 BE offset + u16 BE 0x0400 + 1024 bytes`. The caller must pass
    /// bootloader mode with both mailbox handles open.
    pub fn send_chunk(
        programmer: &mut Xtw3Programmer,
        offset: u32,
        block: &[u8; IAP_CHUNK_SIZE],
    ) -> Result<()> {
        programmer.ensure_ready()?;
        let mut payload = Vec::with_capacity(6 + IAP_CHUNK_SIZE);
        payload.extend_from_slice(&offset.to_be_bytes());
        payload.extend_from_slice(&(IAP_CHUNK_SIZE as u16).to_be_bytes());
        payload.extend_from_slice(block);
        let mut last_error = String::new();
        for _ in 0..IAP_RETRIES {
            match programmer.exchange(CMD_FW_IAP, &payload) {
                Ok(response) if response.status == 0 => {
                    std::thread::sleep(Duration::from_micros(100));
                    return Ok(());
                }
                Ok(response) => {
                    last_error = format!("status 0x{:02X}", response.status);
                }
                Err(err) => last_error = err.to_string(),
            }
            std::thread::sleep(Duration::from_micros(100));
        }
        Err(Error::Protocol(format!(
            "XTW-3 0xF1 chunk at 0x{offset:X} failed after {IAP_RETRIES} attempts ({last_error})"
        )))
    }

    /// Verify the padded image (`0xF3`): payload is
    /// `u32 BE padded_len + 16-byte MD5`, and the response must have status 0
    /// and `resp[1] == 0`.
    pub fn verify_image(
        programmer: &mut Xtw3Programmer,
        padded_len: u32,
        digest: &[u8; 16],
    ) -> Result<()> {
        programmer.ensure_ready()?;
        let mut payload = Vec::with_capacity(20);
        payload.extend_from_slice(&padded_len.to_be_bytes());
        payload.extend_from_slice(digest);
        let response = programmer.exchange(CMD_FW_VERIFY, &payload)?;
        if response.status != 0 || response.kind != 0 {
            return Err(Error::Protocol(format!(
                "XTW-3 0xF3 IAP verification failed (kind 0x{:02X}, status 0x{:02X})",
                response.kind, response.status
            )));
        }
        Ok(())
    }

    /// Send the finalize/reboot command (`0xF2`). The response is ignored and
    /// the device is expected to disconnect and re-enumerate.
    pub fn reboot(programmer: &mut Xtw3Programmer) -> Result<()> {
        programmer.ensure_ready()?;
        let frame = build_frame(CMD_FW_REBOOT, &[])?;
        programmer.write_raw(&frame)?;
        std::thread::sleep(EXCHANGE_DELAY);
        // Device leaves bootloader mode and re-enumerates; handles are stale.
        programmer.close_handles();
        Ok(())
    }

    /// Full encapsulated IAP sequence: 0xF0 -> wait/reconnect -> padded
    /// 0xF1 chunks -> 0xF3 (padded length + MD5) -> 0xF2.
    ///
    /// `image` is the raw `iap.bin` payload (not a container); it is padded to
    /// 1024 bytes with 0xFF, matching the vendor updater. Never call without
    /// the official firmware and a recovery path.
    pub fn flash_iap_image(
        programmer: &mut Xtw3Programmer,
        image: &[u8],
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<()> {
        let (padded, digest, padded_len_u32) = prepare_iap_image(image)?;
        let padded_len = padded.len();

        enter_bootloader(programmer)?;
        let mut offset = 0usize;
        while offset < padded.len() {
            let mut block = [0xFFu8; IAP_CHUNK_SIZE];
            block.copy_from_slice(&padded[offset..offset + IAP_CHUNK_SIZE]);
            send_chunk(programmer, offset as u32, &block)?;
            offset += IAP_CHUNK_SIZE;
            progress(offset as u64, padded_len as u64);
        }
        verify_image(programmer, padded_len_u32, &digest)?;
        reboot(programmer)
    }

    fn wait_for_application_device(timeout: Duration) -> Result<String> {
        // Give the MCU time to reset and re-enumerate its mass-storage volume.
        std::thread::sleep(Duration::from_millis(500));
        let deadline = Instant::now() + timeout;
        loop {
            match super::open_device(None) {
                Ok(programmer) => return Ok(programmer.info().detail.clone()),
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(200));
                }
                Err(_) => {
                    return Err(Error::Timeout {
                        phase: "等待 XTW-3 重启进入应用固件",
                        timeout_ms: timeout.as_millis() as u64,
                    });
                }
            }
        }
    }

    /// Load and validate an `.iap` firmware package (extracting its `iap.bin`
    /// payload using the vendor host logic), flash it through the BOOT
    /// protocol (`0xF0` -> `0xF1` chunks -> `0xF3` MD5 verify -> `0xF2`
    /// reboot) and wait for the reconnected application firmware.
    ///
    /// Only called after explicit user confirmation of the firmware-update
    /// dialog.
    pub fn flash_iap_file(
        path: &std::path::Path,
        progress: &mut dyn FnMut(FirmwareFlashProgress),
    ) -> Result<String> {
        crate::iap::ensure_iap_extension(path)?;
        let container = std::fs::read(path).map_err(|err| {
            Error::Io(std::io::Error::new(
                err.kind(),
                format!("读取 XTW-3 固件文件 {} 失败: {err}", path.display()),
            ))
        })?;
        let padded = crate::iap::extract_iap_payload(&container)?;
        if padded.is_empty() || !padded.len().is_multiple_of(IAP_CHUNK_SIZE) {
            return Err(Error::InvalidArgument(
                "XTW-3 IAP image size is invalid".into(),
            ));
        }
        let padded_len_u32 = u32::try_from(padded.len())
            .map_err(|_| Error::InvalidArgument("XTW-3 IAP image too large".into()))?;
        let digest = md5(&padded);
        let total_chunks = (padded.len() / IAP_CHUNK_SIZE) as u64;

        progress(FirmwareFlashProgress {
            phase: FirmwareFlashPhase::WaitingForDevice,
            done: 0,
            total: 1,
        });
        let mut programmer = super::open_device(None)?;
        enter_bootloader(&mut programmer)?;

        progress(FirmwareFlashProgress {
            phase: FirmwareFlashPhase::Writing,
            done: 0,
            total: total_chunks,
        });
        let mut offset = 0usize;
        while offset < padded.len() {
            let mut block = [0xFFu8; IAP_CHUNK_SIZE];
            block.copy_from_slice(&padded[offset..offset + IAP_CHUNK_SIZE]);
            send_chunk(&mut programmer, offset as u32, &block)?;
            offset += IAP_CHUNK_SIZE;
            progress(FirmwareFlashProgress {
                phase: FirmwareFlashPhase::Writing,
                done: (offset / IAP_CHUNK_SIZE) as u64,
                total: total_chunks,
            });
        }

        progress(FirmwareFlashProgress {
            phase: FirmwareFlashPhase::Verifying,
            done: 0,
            total: 1,
        });
        verify_image(&mut programmer, padded_len_u32, &digest)?;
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
        reboot(&mut programmer)?;
        drop(programmer);
        let detail = wait_for_application_device(Duration::from_secs(15))?;
        progress(FirmwareFlashProgress {
            phase: FirmwareFlashPhase::WaitingForDevice,
            done: 1,
            total: 1,
        });
        Ok(detail)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn firmware_update_rejects_wrong_extension_and_malformed_container_before_device_io() {
        let base = std::env::temp_dir().join(format!("omniprog-xtw3-{}", std::process::id()));
        let wrong_ext = base.with_extension("bin");
        std::fs::write(&wrong_ext, b"not an iap container").unwrap();
        let mut progress_called = false;
        let err = flash_iap_firmware_file(&wrong_ext, &mut |_| progress_called = true).unwrap_err();
        assert!(err.to_string().contains(".iap"));
        assert!(!progress_called);

        let bad = base.with_extension("iap");
        std::fs::write(&bad, b"not an iap container").unwrap();
        let err = flash_iap_firmware_file(&bad, &mut |_| progress_called = true).unwrap_err();
        assert!(err.to_string().contains(".iap"));
        assert!(!progress_called);

        let _ = std::fs::remove_file(wrong_ext);
        let _ = std::fs::remove_file(bad);
    }

    #[test]
    fn crc_and_frame_match_reference() {
        assert_eq!(crc16_modbus(b"123456789"), 0x4B37);
        assert_eq!(
            build_frame(CMD_INFO_VERSION, &[]).unwrap(),
            vec![0x02, 0x10, 0x00, 0x01, 0x00, 0x00, 0x03, 0xB4]
        );
        assert_eq!(
            build_frame(CMD_DETECT, &[]).unwrap(),
            vec![0x02, 0x31, 0x00, 0x01, 0x00, 0x00, 0x04, 0x08]
        );
    }

    #[test]
    fn response_parser_handles_payload_and_status() {
        let mut frame = vec![0x02, 0x13, 0x00, 0x01, 0x00, 0x05];
        frame.extend_from_slice(b"XTW-3");
        frame.push(0x00);
        let parsed = parse_response(&frame).unwrap();
        assert_eq!(parsed.kind, 0x13);
        assert_eq!(parsed.payload, b"XTW-3");
        assert_eq!(parsed.status, 0);

        let short = [0x02, 0x02, 0x00, 0x01, 0x00, 0x00, 0x00];
        let parsed = parse_response(&short).unwrap();
        assert!(parsed.payload.is_empty());
        assert_eq!(parsed.status, 0);
    }

    #[test]
    fn busy_sentinel_detection_checks_sector_heads() {
        let mut block = vec![0xFFu8; 0x1000];
        assert!(!block_has_busy_sentinel(&block));
        block[0x200..0x204].copy_from_slice(&[0x55, 0x53, 0x42, 0xFF]);
        assert!(block_has_busy_sentinel(&block));
        let mut block = vec![0u8; 0x1000];
        block[0x201..0x205].copy_from_slice(&[0x55, 0x53, 0x42, 0xFF]);
        assert!(!block_has_busy_sentinel(&block));
    }

    #[test]
    fn socket_mode_maps_to_vendor_channel_byte() {
        assert_eq!(SocketMode::Normal.channel_byte(), 0);
        assert_eq!(SocketMode::Dual.channel_byte(), 2);
        assert_eq!(SocketMode::from_selector_index(1), Some(SocketMode::Dual));
        assert_eq!(SocketMode::from_selector_index(2), None);
        assert_eq!(SocketMode::Dual.label(), "一拖二模式");
    }

    #[test]
    fn encodes_offline_project_config() {
        let config = b"PrjName=test";
        let payload = encode_project_config(config).unwrap();
        assert_eq!(payload.len(), 516);
        assert_eq!(&payload[..4], &12u32.to_be_bytes());
        assert_eq!(&payload[4..16], config);
        assert!(payload[16..].iter().all(|b| *b == 0xFF));
        assert!(encode_project_config(&vec![0u8; 513]).is_err());
    }

    #[test]
    fn parses_hardware_info_bundle() {
        let payload = b"XV-010\0XTW-0.1.2.3\x00100-006-841-481\0XTW-3\0\xff\xff";
        assert_eq!(
            parse_info_fields(payload),
            vec!["XV-010", "XTW-0.1.2.3", "100-006-841-481", "XTW-3"]
        );
        assert!(parse_info_fields(&[0, 0]).is_empty());
    }

    #[test]
    fn microwire_chip_maps_to_type_five() {
        let chip = ChipSpec {
            id: 0,
            family: ChipFamily::Microwire,
            manufacturer: "Test".into(),
            name: "93C46".into(),
            size_bytes: 128,
            voltage: Voltage::V5_0,
            jedec_id: None,
            raw_algorithm: 0,
            speed_factor: 0,
            geometry: ChipGeometry::Microwire {
                org_bits: 8,
                address_bits: 7,
            },
            writable: true,
            source: "test".into(),
            metadata: Vec::new(),
        };
        let params = Xtw3ChipParams::from_chip(&chip).unwrap();
        assert_eq!(params.chip_type, CHIP_TYPE_MICROWIRE_93);
        assert_eq!(params.page_size, 1);
        assert_eq!(params.voltage, 2);
        let chip16 = ChipSpec {
            geometry: ChipGeometry::Microwire {
                org_bits: 16,
                address_bits: 6,
            },
            ..chip
        };
        assert_eq!(Xtw3ChipParams::from_chip(&chip16).unwrap().page_size, 2);
    }

    #[test]
    fn new_vendor_chip_types_map_to_correct_parameters() {
        let base = ChipSpec {
            id: 0,
            family: ChipFamily::SpiEeprom25,
            manufacturer: "Test".into(),
            name: "25LC256".into(),
            size_bytes: 32768,
            voltage: Voltage::V3_3,
            jedec_id: None,
            raw_algorithm: 0,
            speed_factor: 0,
            geometry: ChipGeometry::SpiEeprom25 {
                page_size: 64,
                address_bytes: 2,
                a8_command: false,
                chip_erase: false,
            },
            writable: true,
            source: "test".into(),
            metadata: Vec::new(),
        };
        let p25 = Xtw3ChipParams::from_chip(&base).unwrap();
        assert_eq!(p25.chip_type, CHIP_TYPE_EEPROM_25);
        assert_eq!(p25.chip_para, 1);
        assert_eq!(p25.page_size, 64);

        let p25_a8 = Xtw3ChipParams::from_chip(&ChipSpec {
            geometry: ChipGeometry::SpiEeprom25 {
                page_size: 16,
                address_bytes: 1,
                a8_command: true,
                chip_erase: true,
            },
            ..base.clone()
        })
        .unwrap();
        assert_eq!(p25_a8.chip_para, 0x30);

        let p95 = Xtw3ChipParams::from_chip(&ChipSpec {
            family: ChipFamily::SpiEeprom95,
            name: "M95M01".into(),
            geometry: ChipGeometry::SpiEeprom95 {
                page_size: 256,
                address_bytes: 3,
                a8_command: false,
            },
            ..base.clone()
        })
        .unwrap();
        assert_eq!(p95.chip_type, CHIP_TYPE_EEPROM_95);
        assert_eq!(p95.chip_para, 2);
        assert_eq!(p95.page_size, 256);

        let df = Xtw3ChipParams::from_chip(&ChipSpec {
            family: ChipFamily::DataFlash45,
            name: "AT45DB011B".into(),
            size_bytes: 135168,
            geometry: ChipGeometry::DataFlash45 {
                page_size: 264,
                page_address_bits: 9,
                full_erase: false,
            },
            ..base.clone()
        })
        .unwrap();
        assert_eq!(df.chip_type, CHIP_TYPE_DATAFLASH_45);
        assert_eq!(df.chip_para, 9);
        assert_eq!(df.page_size, 264);

        let swd = Xtw3ChipParams::from_chip(&ChipSpec {
            family: ChipFamily::SwdArm,
            name: "STM32F103C8".into(),
            size_bytes: 65536,
            geometry: ChipGeometry::SwdArm { page_size: 1024 },
            ..base
        })
        .unwrap();
        assert_eq!(swd.chip_type, CHIP_TYPE_SWD_ARM);
        assert_eq!(swd.chip_para, 0);
        assert_eq!(swd.page_size, 1024);
    }

    #[test]
    fn block_and_chunk_sizes_follow_reference() {
        assert_eq!(read_block_size(1, 256), 0x1000);
        assert_eq!(read_block_size(2, 64), 0x1000);
        assert_eq!(read_block_size(3, 256), 0x200);
        assert_eq!(read_block_size(4, 256), 0x600);
        assert_eq!(write_chunk_size(1, 16 << 20, 256), 0x800);
        assert_eq!(write_chunk_size(2, 256, 8), 256);
        assert_eq!(erase_chunk_size(1, 16 << 20, 256), 0x800);
        assert_eq!(erase_chunk_size(3, 128, 16), 128);
        assert_eq!(erase_chunk_size(4, 135168, 264), 0x108);
    }
}
