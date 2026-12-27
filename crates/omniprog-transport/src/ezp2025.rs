// SPDX-License-Identifier: GPL-3.0-or-later
//! EZP2025 programmer (Yaojie HID high-level engine, VID C251 / PID 1C01).
//!
//! The device enumerates as a vendor-defined HID interface bound to the
//! in-box `HidUsb` driver (manufacturer `YaoJie-USBProg`, product `WinUSBCom`)
//! and needs no WinUSB/libusb replacement driver. Control commands are
//! 64-byte HID feature reports with report ID 1; bulk memory data moves
//! through feature reports 2..7 (64/128/256/512/264/528-byte payloads).
//!
//! Protocol notes from the vendor host (`EZP2025.exe`, local reference only):
//! - `0x09` configure chip: type, subtype, big-endian page size, delay, total
//!   size, JEDEC ID, speed index, byte 19 = `0x1E`, flag byte 20.
//! - `0x01` read JEDEC ID (`byte 20 = 3`); response bytes 0..3 are the ID.
//! - `0x03`/`0x04`/`0x06` read fuse bytes, write fuse bytes and write lock
//!   bytes (`byte 20 = length`, write data at bytes 21..63).
//! - `0x07`/`0x08` setup read/write/erase session: big-endian page size,
//!   little-endian delay at bytes 6..7, big-endian start address at 8..11.
//! - `0x02` erase (argument at bytes 16..17, big-endian) and `0x0C` SPI erase
//!   busy poll (response byte 0 bit 0 = WIP).
//! - `0x0B` chip-family detection (response `[family+1, manufacturer, device,
//!   capacity, flags]`) and `0x0A` session end.
//! - SPI flash whole-chip erase uses argument `0x8000`; EEPROM families erase
//!   page by page using the page address as the 16-bit argument.
//!
//! Vendor database files are not bundled or copied: chip timing and geometry
//! come from OmniProg's own `ChipSpec` metadata.

use crate::ch341a::DeviceEntry;
use omniprog_core::bus::{
    BusStats, MemoryDetection, Programmer, ProgrammerCapabilities, ProgrammerInfo,
    SpeedIndexTrainingResult,
};
use omniprog_core::control::{CancelToken, Phase, Progress};
use omniprog_core::error::{Error, Result};
use omniprog_core::model::{ChipFamily, ChipGeometry, ChipSpec, I2cHighAddress};
use omniprog_core::range::ByteRange;
use omniprog_core::training::host_train_spi_speed_index;
use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;
use std::time::{Duration, Instant};
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, SP_DEVICE_INTERFACE_DATA,
    SP_DEVICE_INTERFACE_DETAIL_DATA_A, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces,
    SetupDiGetClassDevsA, SetupDiGetDeviceInterfaceDetailA,
};
use windows_sys::Win32::Devices::HumanInterfaceDevice::{
    HIDD_ATTRIBUTES, HidD_GetAttributes, HidD_GetFeature, HidD_GetHidGuid,
    HidD_GetManufacturerString, HidD_GetProductString, HidD_SetFeature,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileA, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};

const VID_EZP2025: u16 = 0xC251;
const PID_EZP2025: u16 = 0x1C01;
const MANUFACTURER_STRING: &str = "YaoJie-USBProg";
const PRODUCT_STRING: &str = "WinUSBCom";

const REPORT_LEN: usize = 64;
const REPORT_ID_COMMAND: u8 = 1;
/// Stable device-id prefix for SetupDi HID interface paths.
const DEVICE_ID_PREFIX: &str = "ezp2025:";

const CMD_READ_ID: u8 = 0x01;
const CMD_ERASE: u8 = 0x02;
const CMD_FUSE_READ: u8 = 0x03;
const CMD_FUSE_WRITE: u8 = 0x04;
const CMD_LOCK_WRITE: u8 = 0x06;
const CMD_READ_SETUP: u8 = 0x07;
const CMD_CONFIGURE: u8 = 0x09;
const CMD_END: u8 = 0x0A;
const CMD_DETECT: u8 = 0x0B;
const CMD_STATUS: u8 = 0x0C;

/// EZP2025 database family codes. Note that they differ from IMSProg's codes
/// for the two SPI EEPROM families: EZP2025 type 3 is 95-series and type 4 is
/// 25-series.
const TYPE_SPI_FLASH: u8 = 0;
const TYPE_I2C_EEPROM_24: u8 = 1;
const TYPE_MICROWIRE_93: u8 = 2;
const TYPE_SPI_EEPROM_95: u8 = 3;
const TYPE_SPI_EEPROM_25: u8 = 4;

/// Chip-config field that the vendor host always sets to 0x1E.
const CONFIG_MAGIC_BYTE19: u8 = 0x1E;
/// Default host speed index (`SPEED=0` in the vendor INI).
const DEFAULT_SPEED_INDEX: u8 = 0;
/// Vendor programming-speed selector labels (configure command byte 18).
const SPEED_LABELS: &[&str] = &[
    "12MHz", "6MHz", "3MHz", "1.5MHz", "750KHz", "375Khz", "185KHz", "95KHz",
];
/// Whole-chip SPI flash erase argument in command `0x02`.
const SPI_CHIP_ERASE_ARG: u16 = 0x8000;
/// Erase/config argument byte offset used by command `0x02` and its `0x0C` poll.
const ERASE_ARG_OFFSET: usize = 16;
/// JEDEC ID payload length requested by command `0x01`.
const READ_ID_LEN: u8 = 3;
/// Fuse/lock length byte offset and payload offset inside command reports.
const FUSE_LEN_OFFSET: usize = 20;
const FUSE_DATA_OFFSET: usize = 21;
const MAX_FUSE_LEN: usize = REPORT_LEN - FUSE_DATA_OFFSET;
/// Default timing parameter for SPI flash config/setup packets.
const SPI_DELAY: u16 = 1000;
const I2C_DELAY: u16 = 4000;
const MICROWIRE_DELAY: u16 = 2000;
const SPI_EEPROM_DELAY: u16 = 1000;
/// 116 ns HID control transfers are synchronous; no extra settle is needed
/// except for 24-series EEPROM, matching the vendor host's 100 ms sleep.
const I2C_WRITE_SETTLE: Duration = Duration::from_millis(100);
const ERASE_POLL_INTERVAL: Duration = Duration::from_millis(50);
const ERASE_MIN_NOMINAL_MS: u64 = 10_000;
const ERASE_MAX_NOMINAL_MS: u64 = 600_000;
const ERASE_TIMEOUT_MAX_MS: u64 = 900_000;

fn last_error() -> u32 {
    unsafe { GetLastError() }
}

fn wide_to_string(units: &[u16]) -> String {
    let end = units
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(units.len());
    String::from_utf16_lossy(&units[..end])
}

fn read_hid_string(handle: HANDLE, manufacturer: bool) -> Option<String> {
    let mut buf = [0u16; 256];
    let len = (buf.len() * 2) as u32;
    let ok = unsafe {
        if manufacturer {
            HidD_GetManufacturerString(handle, buf.as_mut_ptr().cast(), len)
        } else {
            HidD_GetProductString(handle, buf.as_mut_ptr().cast(), len)
        }
    };
    ok.then(|| wide_to_string(&buf))
}

/// True when an opened HID handle is the EZP2025 device (VID/PID plus the
/// vendor's fixed manufacturer/product strings).
fn is_ezp2025_handle(handle: HANDLE) -> bool {
    let mut attributes = HIDD_ATTRIBUTES {
        Size: size_of::<HIDD_ATTRIBUTES>() as u32,
        ..Default::default()
    };
    let ok = unsafe { HidD_GetAttributes(handle, &mut attributes) };
    if !ok || attributes.VendorID != VID_EZP2025 || attributes.ProductID != PID_EZP2025 {
        return false;
    }
    let manufacturer = read_hid_string(handle, true);
    let product = read_hid_string(handle, false);
    manufacturer.as_deref() == Some(MANUFACTURER_STRING)
        && product.as_deref() == Some(PRODUCT_STRING)
}

fn hid_guid() -> windows_sys::core::GUID {
    let mut guid = windows_sys::core::GUID::default();
    unsafe { HidD_GetHidGuid(&mut guid) };
    guid
}

struct DetailBuffer([u8; 4096]);

fn enumerate_paths() -> Result<Vec<String>> {
    let guid = hid_guid();
    let mut paths = Vec::new();
    unsafe {
        let set = SetupDiGetClassDevsA(
            &guid,
            ptr::null(),
            ptr::null_mut(),
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        );
        if set == -1isize {
            return Err(Error::Usb(format!(
                "无法枚举 HID 设备接口（Win32 错误 {}）",
                last_error()
            )));
        }
        for member in 0..64u32 {
            let mut iface = SP_DEVICE_INTERFACE_DATA {
                cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
                ..Default::default()
            };
            if SetupDiEnumDeviceInterfaces(set, ptr::null(), &guid, member, &mut iface) == 0 {
                break;
            }
            let mut buf = DetailBuffer([0u8; 4096]);
            let cb = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_A>() as u32;
            buf.0[..4].copy_from_slice(&cb.to_le_bytes());
            let mut required = 0u32;
            let ok = SetupDiGetDeviceInterfaceDetailA(
                set,
                &iface,
                buf.0.as_mut_ptr().cast(),
                buf.0.len() as u32,
                &mut required,
                ptr::null_mut(),
            );
            if ok == 0 {
                continue;
            }
            let bytes = &buf.0[4..];
            let len = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
            if len == 0 {
                continue;
            }
            let path = String::from_utf8_lossy(&bytes[..len]).into_owned();
            paths.push(path);
        }
        SetupDiDestroyDeviceInfoList(set);
    }
    // SetupDi enumeration order is not guaranteed; sort so indexed opens and
    // displayed device lists stay deterministic for identical programmers.
    paths.sort();
    Ok(paths)
}

fn open_path(path: &str) -> Result<HANDLE> {
    let cpath = std::ffi::CString::new(path)
        .map_err(|_| Error::Internal("EZP2025 HID 路径包含 NUL".into()))?;
    let handle = unsafe {
        CreateFileA(
            cpath.as_ptr().cast(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            ptr::null(),
            OPEN_EXISTING,
            0,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        return Err(Error::Usb(format!(
            "打开 EZP2025 HID 设备失败（Win32 错误 {}）；请确认设备已连接且未被其他程序独占",
            last_error()
        )));
    }
    Ok(handle)
}

fn matching_paths() -> Result<Vec<String>> {
    let mut matches = Vec::new();
    for path in enumerate_paths()? {
        let Ok(handle) = open_path(&path) else {
            continue;
        };
        let matched = is_ezp2025_handle(handle);
        unsafe { CloseHandle(handle) };
        if matched {
            matches.push(path);
        }
    }
    Ok(matches)
}

fn device_id_from_path(path: &str) -> String {
    format!("{DEVICE_ID_PREFIX}{path}")
}

fn path_from_device_id(id: &str) -> Result<&str> {
    id.strip_prefix(DEVICE_ID_PREFIX)
        .filter(|path| !path.is_empty())
        .ok_or_else(|| Error::InvalidArgument(format!("无效的 EZP2025 设备标识: {id}")))
}

fn programmer_from_handle(handle: HANDLE) -> Box<dyn Programmer> {
    Box::new(Ezp2025Programmer {
        info: ProgrammerInfo {
            id: "ezp2025".into(),
            name: "EZP2025".into(),
            detail: format!(
                "VID {:04x}:PID {:04x} via HID (HidUsb, driverless) · {MANUFACTURER_STRING} / {PRODUCT_STRING}",
                VID_EZP2025, PID_EZP2025
            ),
            capabilities: ProgrammerCapabilities::EZP2025,
        },
        handle,
        started: Instant::now(),
        stats: BusStats::default(),
        speed_index: DEFAULT_SPEED_INDEX,
    })
}

fn open_verified_path(path: &str) -> Result<HANDLE> {
    let handle = open_path(path)?;
    if !is_ezp2025_handle(handle) {
        unsafe { CloseHandle(handle) };
        return Err(Error::DeviceNotFound(format!(
            "设备路径不属于 EZP2025（VID {:04x}:PID {:04x}，{MANUFACTURER_STRING} / {PRODUCT_STRING}）",
            VID_EZP2025, PID_EZP2025
        )));
    }
    Ok(handle)
}

/// Enumerate EZP2025 devices on the in-box HID stack.
pub fn list_devices() -> Result<Vec<DeviceEntry>> {
    let paths = matching_paths()?;
    Ok(paths
        .into_iter()
        .enumerate()
        .map(|(index, path)| DeviceEntry {
            index,
            id: device_id_from_path(&path),
            name: "EZP2025".into(),
            detail: format!(
                "VID {:04x}:PID {:04x} via HID (HidUsb, driverless) · {MANUFACTURER_STRING} / {PRODUCT_STRING} · {path}",
                VID_EZP2025, PID_EZP2025
            ),
        })
        .collect())
}

/// Open the first (or the indexed) EZP2025 HID device.
pub fn open(index: Option<usize>) -> Result<Box<dyn Programmer>> {
    let wanted = index.unwrap_or(0);
    let paths = matching_paths()?;
    let Some(path) = paths.get(wanted) else {
        return Err(Error::DeviceNotFound(format!(
            "未找到 EZP2025 HID 设备（VID {:04x}:PID {:04x}，{MANUFACTURER_STRING} / {PRODUCT_STRING}）",
            VID_EZP2025, PID_EZP2025
        )));
    };
    let handle = open_verified_path(path)?;
    Ok(programmer_from_handle(handle))
}

/// Open a specific EZP2025 HID interface by its stable `DeviceEntry.id`.
/// Identical programmers have distinct SetupDi interface paths, so multiple
/// tabs never depend on OS enumeration order when opening their devices.
pub fn open_by_id(id: &str) -> Result<Box<dyn Programmer>> {
    let path = path_from_device_id(id)?;
    let handle = open_verified_path(path)?;
    Ok(programmer_from_handle(handle))
}

/// Convert an IMSProg/OmniProg chip description into the fields of EZP2025's
/// command 0x09 configure packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EzpChipParams {
    kind: u8,
    subtype: u8,
    page_size: u16,
    delay: u16,
    size: u32,
    /// JEDEC ID packed as manufacturer<<16 | device<<8 | capacity, or 0.
    jedec_id: u32,
    /// Vendor flag byte (byte 20 of command 0x09).
    flag: u8,
}

impl EzpChipParams {
    fn from_chip(chip: &ChipSpec) -> Result<Self> {
        let (kind, subtype, page_size, delay) = match &chip.geometry {
            ChipGeometry::SpiNor { page_size, .. } => {
                (TYPE_SPI_FLASH, spi_subtype(chip), *page_size, SPI_DELAY)
            }
            ChipGeometry::I2cEeprom {
                address_bytes,
                page_size,
                high_address,
                ..
            } => {
                if *high_address != I2cHighAddress::None {
                    return Err(Error::Unsupported(format!(
                        "{}: EZP2025 协议不支持 24C1025/24C515 高位地址映射",
                        chip.name
                    )));
                }
                (
                    TYPE_I2C_EEPROM_24,
                    u8::from(*address_bytes > 1),
                    *page_size,
                    I2C_DELAY,
                )
            }
            ChipGeometry::Microwire { org_bits, .. } => {
                let low = chip.raw_algorithm & 0x0F;
                let subtype = if *org_bits == 16 { 0x50 + low } else { low };
                (TYPE_MICROWIRE_93, subtype, 16, MICROWIRE_DELAY)
            }
            ChipGeometry::SpiEeprom95 {
                page_size,
                address_bytes,
                ..
            } => (
                TYPE_SPI_EEPROM_95,
                address_bytes.saturating_sub(1),
                *page_size,
                SPI_EEPROM_DELAY,
            ),
            ChipGeometry::SpiEeprom25 {
                page_size,
                address_bytes,
                ..
            } => (
                TYPE_SPI_EEPROM_25,
                address_bytes.saturating_sub(1),
                *page_size,
                SPI_EEPROM_DELAY,
            ),
            ChipGeometry::SpiNand { .. } => {
                return Err(Error::Unsupported(format!(
                    "{}: EZP2025 不支持 SPI NAND",
                    chip.name
                )));
            }
            ChipGeometry::DataFlash45 { .. } => {
                return Err(Error::Unsupported(format!(
                    "{}: EZP2025 不支持 AT45 DataFlash",
                    chip.name
                )));
            }
            ChipGeometry::SwdArm { .. } => {
                return Err(Error::Unsupported(format!(
                    "{}: EZP2025 不支持 ARM SWD",
                    chip.name
                )));
            }
            ChipGeometry::Unsupported { reason } => {
                return Err(Error::Unsupported(reason.clone()));
            }
        };
        let page_size = u16::try_from(page_size).map_err(|_| {
            Error::Unsupported(format!(
                "{}: EZP2025 页大小 {page_size} 超出 16 位",
                chip.name
            ))
        })?;
        if page_size == 0 {
            return Err(Error::Unsupported(format!(
                "{}: EZP2025 无法确定页大小",
                chip.name
            )));
        }
        let size = u32::try_from(chip.size_bytes).map_err(|_| {
            Error::Unsupported(format!("{}: EZP2025 容量超出 32 位地址空间", chip.name))
        })?;
        let jedec_id = match (kind, chip.jedec_id) {
            (TYPE_SPI_FLASH, Some([maker, device, capacity])) => {
                (u32::from(maker) << 16) | (u32::from(device) << 8) | u32::from(capacity)
            }
            _ => 0,
        };
        Ok(Self {
            kind,
            subtype,
            page_size,
            delay,
            size,
            jedec_id,
            flag: 0,
        })
    }

    /// Transfer chunk and feature report ID for a page size. Smaller pages
    /// are clamped to 64 bytes just like the vendor host.
    fn transfer_chunk(&self) -> Result<(usize, u8)> {
        let chunk = usize::from(self.page_size).max(64);
        let report_id = match chunk {
            64 => 2,
            128 => 3,
            256 => 4,
            512 => 5,
            264 => 6,
            528 => 7,
            _ => {
                return Err(Error::Unsupported(format!(
                    "EZP2025 不支持页大小 {} 对应的 HID 数据报告",
                    self.page_size
                )));
            }
        };
        Ok((chunk, report_id))
    }

    fn configure_packet(&self, speed_index: u8) -> [u8; REPORT_LEN] {
        let mut packet = [0u8; REPORT_LEN];
        packet[0] = REPORT_ID_COMMAND;
        packet[1] = CMD_CONFIGURE;
        packet[2] = self.kind;
        packet[3] = self.subtype;
        packet[4..6].copy_from_slice(&self.page_size.to_be_bytes());
        packet[6..8].copy_from_slice(&self.delay.to_be_bytes());
        packet[8..12].copy_from_slice(&self.size.to_be_bytes());
        packet[12..16].copy_from_slice(&self.jedec_id.to_be_bytes());
        packet[18] = speed_index;
        packet[19] = CONFIG_MAGIC_BYTE19;
        packet[20] = self.flag;
        packet
    }
}

/// The vendor host uses subtype 1 for SST/PCT 25/26-series flash parts and
/// subtype 2 for the 256-Mbit Spansion part; everything else is subtype 0.
fn spi_subtype(chip: &ChipSpec) -> u8 {
    let name = chip.name.trim().to_ascii_uppercase();
    if name.contains("S25FL256") {
        2
    } else if name.starts_with("SST25")
        || name.starts_with("SST26")
        || name.starts_with("PCT25")
        || chip.manufacturer.trim().eq_ignore_ascii_case("PCT")
    {
        1
    } else {
        0
    }
}

/// Build command 0x07/0x08 setup packet. The vendor host writes the page
/// field big-endian, the delay field little-endian, and the start address
/// big-endian.
fn setup_packet(opcode: u8, page: u16, delay: u16, address: u32) -> [u8; REPORT_LEN] {
    let mut packet = [0u8; REPORT_LEN];
    packet[0] = REPORT_ID_COMMAND;
    packet[1] = opcode;
    packet[4..6].copy_from_slice(&page.to_be_bytes());
    packet[6..8].copy_from_slice(&delay.to_le_bytes());
    packet[8..12].copy_from_slice(&address.to_be_bytes());
    packet
}

fn setup_for_params(params: &EzpChipParams, address: u32) -> [u8; REPORT_LEN] {
    setup_packet(CMD_READ_SETUP, params.page_size, params.delay, address)
}

fn erase_packet(opcode: u8, arg: u16) -> [u8; REPORT_LEN] {
    let mut packet = [0u8; REPORT_LEN];
    packet[0] = REPORT_ID_COMMAND;
    packet[1] = opcode;
    packet[ERASE_ARG_OFFSET..ERASE_ARG_OFFSET + 2].copy_from_slice(&arg.to_be_bytes());
    packet
}

fn fuse_read_packet(len: u8) -> Result<[u8; REPORT_LEN]> {
    if len == 0 || usize::from(len) > MAX_FUSE_LEN {
        return Err(Error::InvalidArgument(format!(
            "EZP2025 fuse read length {len} out of range (1..={MAX_FUSE_LEN})"
        )));
    }
    let mut packet = [0u8; REPORT_LEN];
    packet[0] = REPORT_ID_COMMAND;
    packet[1] = CMD_FUSE_READ;
    packet[FUSE_LEN_OFFSET] = len;
    Ok(packet)
}

fn fuse_write_packet(opcode: u8, data: &[u8]) -> Result<[u8; REPORT_LEN]> {
    if data.is_empty() || data.len() > MAX_FUSE_LEN {
        return Err(Error::InvalidArgument(format!(
            "EZP2025 fuse/lock write length {} out of range (1..={MAX_FUSE_LEN})",
            data.len()
        )));
    }
    let mut packet = [0u8; REPORT_LEN];
    packet[0] = REPORT_ID_COMMAND;
    packet[1] = opcode;
    packet[FUSE_LEN_OFFSET] = data.len() as u8;
    packet[FUSE_DATA_OFFSET..FUSE_DATA_OFFSET + data.len()].copy_from_slice(data);
    Ok(packet)
}

/// Checks whether a 3-byte SPI ID is blank (all 0x00 or all 0xFF).
fn blank_spi_id(id: [u8; 3]) -> bool {
    id == [0xFF, 0xFF, 0xFF] || id == [0x00, 0x00, 0x00]
}

fn family_for_kind(kind: u8) -> Option<ChipFamily> {
    match kind {
        TYPE_I2C_EEPROM_24 => Some(ChipFamily::I2cEeprom),
        TYPE_MICROWIRE_93 => Some(ChipFamily::Microwire),
        TYPE_SPI_EEPROM_95 => Some(ChipFamily::SpiEeprom95),
        TYPE_SPI_EEPROM_25 => Some(ChipFamily::SpiEeprom25),
        _ => None,
    }
}

fn nominal_erase_ms(size_bytes: u64) -> u64 {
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

fn hid_error(action: &str, code: u32) -> Error {
    if code == 121 || code == 1460 {
        Error::Timeout {
            phase: "EZP2025 HID 控制传输",
            timeout_ms: 1000,
        }
    } else {
        Error::Usb(format!(
            "EZP2025 {action} 失败（Win32 错误 {code}）；请确认设备未被其他程序占用，必要时重新插拔"
        ))
    }
}

/// EZP2025 HID session.
pub struct Ezp2025Programmer {
    info: ProgrammerInfo,
    handle: HANDLE,
    started: Instant,
    stats: BusStats,
    speed_index: u8,
}

impl Ezp2025Programmer {
    fn ensure_ready(&self) -> Result<()> {
        if self.handle.is_null() || self.handle == INVALID_HANDLE_VALUE {
            return Err(Error::DeviceNotFound("EZP2025 已断开连接".into()));
        }
        Ok(())
    }

    fn hid_set_feature(&mut self, buf: &[u8]) -> Result<()> {
        let ok = unsafe {
            HidD_SetFeature(self.handle, buf.as_ptr().cast::<c_void>(), buf.len() as u32)
        };
        if !ok {
            return Err(hid_error("写入 HID Feature 报告", last_error()));
        }
        self.stats.usb_transfers += 1;
        self.stats.bytes_out += buf.len() as u64;
        Ok(())
    }

    fn hid_get_feature(&mut self, buf: &mut [u8]) -> Result<()> {
        let ok = unsafe {
            HidD_GetFeature(
                self.handle,
                buf.as_mut_ptr().cast::<c_void>(),
                buf.len() as u32,
            )
        };
        if !ok {
            return Err(hid_error("读取 HID Feature 报告", last_error()));
        }
        self.stats.usb_transfers += 1;
        self.stats.bytes_in += buf.len() as u64;
        Ok(())
    }

    /// Send one 64-byte command report and collect its response. HID returns
    /// the feature payload starting at buffer offset 0, as used by the vendor
    /// host's read-ID and status copy loops.
    fn command(&mut self, packet: &[u8; REPORT_LEN]) -> Result<[u8; REPORT_LEN]> {
        self.hid_set_feature(packet)?;
        let mut response = [0u8; REPORT_LEN];
        response[0] = REPORT_ID_COMMAND;
        self.hid_get_feature(&mut response)?;
        self.stats.transactions += 1;
        Ok(response)
    }

    fn configure(&mut self, params: &EzpChipParams) -> Result<()> {
        let response = self.command(&params.configure_packet(self.speed_index))?;
        if response[0] == 0 {
            return Err(Error::Protocol(format!(
                "EZP2025 芯片配置被拒绝（状态 0x{:02X}）",
                response[0]
            )));
        }
        Ok(())
    }

    fn setup(&mut self, params: &EzpChipParams, address: u32) -> Result<()> {
        let packet = setup_for_params(params, address);
        let _response = self.command(&packet)?;
        Ok(())
    }

    fn read_report(&mut self, report_id: u8, chunk: usize) -> Result<Vec<u8>> {
        let mut buf = vec![0u8; chunk + 1];
        buf[0] = report_id;
        self.hid_get_feature(&mut buf)?;
        self.stats.transactions += 1;
        buf.truncate(chunk);
        Ok(buf)
    }

    fn write_report(&mut self, report_id: u8, data: &[u8]) -> Result<()> {
        let mut buf = Vec::with_capacity(data.len() + 1);
        buf.push(report_id);
        buf.extend_from_slice(data);
        self.hid_set_feature(&buf)?;
        self.stats.transactions += 1;
        Ok(())
    }

    fn end_session(&mut self) {
        if self.handle.is_null() || self.handle == INVALID_HANDLE_VALUE {
            return;
        }
        let mut packet = [0u8; REPORT_LEN];
        packet[0] = REPORT_ID_COMMAND;
        packet[1] = CMD_END;
        let _ = self.command(&packet);
    }

    fn finish<T>(&mut self, result: Result<T>) -> Result<T> {
        self.end_session();
        result
    }

    /// Configure the minimal packet for one family and run the vendor `0x0B`
    /// detection command. Returns the first five response bytes:
    /// `[family+1, manufacturer, device, capacity, flags]`.
    fn probe_family(&mut self, kind: u8) -> Result<[u8; 5]> {
        let mut configure = [0u8; REPORT_LEN];
        configure[0] = REPORT_ID_COMMAND;
        configure[1] = CMD_CONFIGURE;
        configure[2] = kind;
        configure[3] = 0;
        configure[18] = self.speed_index;
        let _ = self.command(&configure)?;
        configure[1] = CMD_DETECT;
        let response = self.command(&configure)?;
        Ok([
            response[0],
            response[1],
            response[2],
            response[3],
            response[4],
        ])
    }

    fn read_jedec_id(&mut self) -> Result<[u8; 3]> {
        let mut packet = [0u8; REPORT_LEN];
        packet[0] = REPORT_ID_COMMAND;
        packet[1] = CMD_READ_ID;
        packet[20] = READ_ID_LEN;
        let response = self.command(&packet)?;
        Ok([response[0], response[1], response[2]])
    }

    fn detect(&mut self) -> Result<MemoryDetection> {
        // Vendor detection order: SPI flash (0), 24C (1), 93C (2), 95 (3), 25 (4).
        let kinds = [
            TYPE_SPI_FLASH,
            TYPE_I2C_EEPROM_24,
            TYPE_MICROWIRE_93,
            TYPE_SPI_EEPROM_95,
            TYPE_SPI_EEPROM_25,
        ];
        for kind in kinds {
            let probe = self.probe_family(kind);
            self.end_session();
            let response = probe?;
            if response[0] != kind + 1 {
                continue;
            }
            if kind == TYPE_SPI_FLASH {
                let id = [response[1], response[2], response[3]];
                if blank_spi_id(id) {
                    return Ok(MemoryDetection {
                        family: ChipFamily::SpiNor,
                        id: None,
                        notes: vec![
                            "检测到 SPI 芯片，但未能读取有效 JEDEC ID，请手动选择型号".into(),
                        ],
                    });
                }
                return Ok(MemoryDetection {
                    family: ChipFamily::SpiNor,
                    id: Some(id.to_vec()),
                    notes: Vec::new(),
                });
            }
            if let Some(family) = family_for_kind(kind) {
                let note = format!(
                    "检测到 {} 芯片（EZP2025 类型 {}）；该系列不支持自动识别具体型号，请手动选择型号",
                    family.label(),
                    kind + 1
                );
                return Ok(MemoryDetection {
                    family,
                    id: None,
                    notes: vec![note],
                });
            }
        }
        Ok(MemoryDetection {
            family: ChipFamily::SpiNor,
            id: None,
            notes: vec!["未检测到芯片".into()],
        })
    }

    /// Read data using the already-configured setup. Does not send the end
    /// command; callers wrap the whole operation in `finish`.
    fn read_range_raw(
        &mut self,
        params: &EzpChipParams,
        range: ByteRange,
        cancel: &CancelToken,
        phase: Phase,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<Vec<u8>> {
        let (chunk, report_id) = params.transfer_chunk()?;
        let start = u32::try_from(range.offset)
            .map_err(|_| Error::InvalidArgument("EZP2025 读取起始地址超出 32 位".into()))?;
        self.configure(params)?;
        self.setup(params, start)?;
        let mut out = Vec::with_capacity(range.len as usize);
        let mut done = 0u64;
        while done < range.len {
            cancel.checkpoint()?;
            let take = (range.len - done).min(chunk as u64) as usize;
            let data = self.read_report(report_id, chunk)?;
            out.extend_from_slice(&data[..take]);
            done += take as u64;
            progress(Progress::new(phase, done, range.len));
        }
        Ok(out)
    }

    /// Write data using the already-configured setup. Caller has verified
    /// `data.len() == range.len` and chunk alignment. Does not send end.
    fn write_range_raw(
        &mut self,
        params: &EzpChipParams,
        range: ByteRange,
        data: &[u8],
        cancel: &CancelToken,
        phase: Phase,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<()> {
        let (chunk, report_id) = params.transfer_chunk()?;
        let start = u32::try_from(range.offset)
            .map_err(|_| Error::InvalidArgument("EZP2025 写入起始地址超出 32 位".into()))?;
        self.configure(params)?;
        self.setup(params, start)?;
        let mut done = 0usize;
        while done < data.len() {
            cancel.checkpoint()?;
            let end = (done + chunk).min(data.len());
            let mut block = vec![0xFFu8; chunk];
            block[..end - done].copy_from_slice(&data[done..end]);
            self.write_report(report_id, &block)?;
            done = end;
            progress(Progress::new(phase, done as u64, data.len() as u64));
        }
        if params.kind == TYPE_I2C_EEPROM_24 {
            self.delay(I2C_WRITE_SETTLE);
        }
        Ok(())
    }

    /// Align a byte range to whole transfer chunks and verify it stays inside
    /// the chip. The device programs in complete chunks.
    fn aligned_write_range(
        params: &EzpChipParams,
        chip: &ChipSpec,
        range: ByteRange,
    ) -> Result<ByteRange> {
        let (chunk, _) = params.transfer_chunk()?;
        let unit = chunk as u64;
        let start = range.offset / unit * unit;
        let end = range
            .end()
            .ok_or_else(|| Error::InvalidArgument("EZP2025 写入范围溢出".into()))?
            .div_ceil(unit)
            * unit;
        if end > chip.size_bytes {
            return Err(Error::InvalidArgument(format!(
                "EZP2025 页对齐写入结束于 0x{end:X}，超出芯片容量 0x{:X}",
                chip.size_bytes
            )));
        }
        Ok(ByteRange::new(start, end - start))
    }

    fn write_range_aligned(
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
                "EZP2025 写入数据长度 {} 与范围长度 {} 不一致",
                data.len(),
                range.len
            )));
        }
        if range.len == 0 {
            return Ok(());
        }
        range.validate(chip.size_bytes, "EZP2025 write")?;
        let params = EzpChipParams::from_chip(chip)?;
        let aligned = Self::aligned_write_range(&params, chip, range)?;
        let aligned_data = if params.kind == TYPE_SPI_FLASH {
            // SPI NOR page programming only clears 1 bits, so padding the
            // page with 0xFF leaves bytes outside the requested range intact.
            let mut buf = vec![0xFFu8; aligned.len as usize];
            let dst = (range.offset - aligned.offset) as usize;
            buf[dst..dst + data.len()].copy_from_slice(data);
            buf
        } else if aligned == range {
            data.to_vec()
        } else {
            // EEPROM writes overwrite bytes; preserve the surrounding chunk
            // bytes with a read-modify-write.
            let existing =
                self.read_range_raw(&params, aligned, cancel, phase, &mut |_progress| {})?;
            let mut buf = existing;
            let dst = (range.offset - aligned.offset) as usize;
            buf[dst..dst + data.len()].copy_from_slice(data);
            buf
        };
        self.write_range_raw(&params, aligned, &aligned_data, cancel, phase, progress)
    }

    fn erase_spi_chip(
        &mut self,
        chip: &ChipSpec,
        params: &EzpChipParams,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<()> {
        let total = chip.size_bytes;
        let nominal_ms = nominal_erase_ms(total);
        let timeout_ms = erase_timeout_ms(nominal_ms);
        self.configure(params)?;
        let id = self.read_jedec_id()?;
        if blank_spi_id(id) {
            return Err(Error::Protocol(format!(
                "EZP2025 未检测到有效 SPI 芯片（JEDEC ID {:02X} {:02X} {:02X}），已中止擦除",
                id[0], id[1], id[2]
            )));
        }
        let _ = self.command(&erase_packet(CMD_ERASE, SPI_CHIP_ERASE_ARG))?;
        let started = Instant::now();
        loop {
            cancel.check()?;
            self.delay(ERASE_POLL_INTERVAL);
            let response = self.command(&erase_packet(CMD_STATUS, SPI_CHIP_ERASE_ARG))?;
            if response[0] & 0x01 == 0 {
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
                    phase: "EZP2025 erase poll",
                    timeout_ms,
                });
            }
        }
    }

    /// Whole-chip erase for 24/93/95/25-series EEPROMs using the vendor
    /// command sequences.
    fn erase_eeprom_chip(
        &mut self,
        chip: &ChipSpec,
        params: &EzpChipParams,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<()> {
        let total = chip.size_bytes;
        self.configure(params)?;
        if params.kind == TYPE_MICROWIRE_93 {
            let _ = self.command(&erase_packet(CMD_ERASE, params.delay))?;
            progress(Progress::new(Phase::Erasing, total, total));
            return Ok(());
        }
        // 24/95/25 EEPROM: setup 0x07 then one 0x02 per page with a 16-bit
        // big-endian page address.
        self.setup(params, 0)?;
        if total > u64::from(u16::MAX) + u64::from(params.page_size) {
            // The vendor host wraps its 16-bit address argument above 64 KiB.
            // Fall back to programming 0xFF across the chip instead of
            // sending wrapped page addresses.
            let blank = vec![0xFFu8; total as usize];
            let full = ByteRange::new(0, total);
            return self.write_range_raw(params, full, &blank, cancel, Phase::Erasing, progress);
        }
        let page = u64::from(params.page_size);
        let mut address = 0u64;
        while address < total {
            cancel.checkpoint()?;
            let _ = self.command(&erase_packet(CMD_ERASE, address as u16))?;
            address = address.saturating_add(page);
            progress(Progress::new(Phase::Erasing, address.min(total), total));
        }
        Ok(())
    }

    fn erase_range_raw(
        &mut self,
        chip: &ChipSpec,
        range: ByteRange,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<()> {
        range.validate(chip.size_bytes, "EZP2025 erase")?;
        if range.len == 0 {
            return Ok(());
        }
        let params = EzpChipParams::from_chip(chip)?;
        if params.kind == TYPE_SPI_FLASH {
            if range.offset == 0 && range.len == chip.size_bytes {
                return self.erase_spi_chip(chip, &params, cancel, progress);
            }
            // SPI flash only has a whole-chip erase command. Preserve bytes
            // outside the requested range by reading the chip, erasing it, and
            // programming back all non-0xFF pages outside the erased range.
            let full = ByteRange::new(0, chip.size_bytes);
            let mut image =
                self.read_range_raw(&params, full, cancel, Phase::Erasing, &mut |_p| {})?;
            let start = range.offset as usize;
            let end = (range.offset + range.len) as usize;
            image[start..end].fill(0xFF);
            self.erase_spi_chip(chip, &params, cancel, &mut |_p| {})?;
            let page = usize::from(params.page_size);
            let mut index = 0usize;
            while index < image.len() {
                while index < image.len()
                    && image[index..(index + page).min(image.len())]
                        .iter()
                        .all(|&byte| byte == 0xFF)
                {
                    index += page;
                }
                if index >= image.len() {
                    break;
                }
                let run_start = index;
                while index < image.len()
                    && !image[index..(index + page).min(image.len())]
                        .iter()
                        .all(|&byte| byte == 0xFF)
                {
                    index += page;
                }
                let run_end = index;
                cancel.checkpoint()?;
                let run_range = ByteRange::new(run_start as u64, (run_end - run_start) as u64);
                self.write_range_aligned(
                    chip,
                    run_range,
                    &image[run_start..run_end],
                    cancel,
                    Phase::Erasing,
                    &mut |_p| {},
                )?;
            }
            progress(Progress::new(Phase::Erasing, range.len, range.len));
            return Ok(());
        }
        if range.offset == 0 && range.len == chip.size_bytes {
            return self.erase_eeprom_chip(chip, &params, cancel, progress);
        }
        // EEPROM partial erase writes 0xFF over the requested range with
        // page-boundary read-modify-write handled by write_range_aligned.
        let blank = vec![0xFFu8; range.len as usize];
        self.write_range_aligned(chip, range, &blank, cancel, Phase::Erasing, progress)
    }
}

impl Drop for Ezp2025Programmer {
    fn drop(&mut self) {
        if !self.handle.is_null() && self.handle != INVALID_HANDLE_VALUE {
            unsafe { CloseHandle(self.handle) };
            self.handle = INVALID_HANDLE_VALUE;
        }
    }
}

impl Programmer for Ezp2025Programmer {
    fn info(&self) -> &ProgrammerInfo {
        &self.info
    }

    fn supports_memory_ops(&self) -> bool {
        true
    }

    fn supports_speed_index(&self) -> bool {
        true
    }

    fn speed_index_labels(&self) -> &'static [&'static str] {
        SPEED_LABELS
    }

    fn speed_index(&self) -> u8 {
        self.speed_index
    }

    fn set_speed_index(&mut self, index: u8) -> Result<()> {
        if usize::from(index) >= SPEED_LABELS.len() {
            return Err(Error::InvalidArgument(format!(
                "EZP2025 speed index {index} out of range (0..={})",
                SPEED_LABELS.len() - 1
            )));
        }
        self.speed_index = index;
        Ok(())
    }

    fn supports_spi_speed_index_training(&self) -> bool {
        true
    }

    fn train_spi_speed_index(
        &mut self,
        chip: &ChipSpec,
        cancel: &CancelToken,
        log: &mut dyn FnMut(String),
        _progress: &mut dyn FnMut(Progress),
    ) -> Result<SpeedIndexTrainingResult> {
        self.ensure_ready()?;
        let original_index = self.speed_index;
        // Start from the slowest vendor step (95KHz) as the safe baseline; the
        // shared helper reverses this slow-to-fast list and tests 12MHz down,
        // stopping at the first passing rate.
        let baseline = SPEED_LABELS.len() as u8 - 1;
        let candidates: Vec<u8> = (0..baseline).rev().collect();
        let result = host_train_spi_speed_index(self, chip, baseline, &candidates, cancel, log);
        match result {
            Ok(outcome) => Ok(outcome),
            Err(err) => match self.set_speed_index(original_index) {
                Ok(()) => Err(err),
                Err(restore_err) => Err(Error::Protocol(format!(
                    "SPI 自动训练失败: {err}；恢复原 SPI 速率 {} 也失败: {restore_err}",
                    SPEED_LABELS
                        .get(usize::from(original_index))
                        .copied()
                        .unwrap_or("?")
                ))),
            },
        }
    }

    fn detect_memory(&mut self) -> Result<MemoryDetection> {
        self.ensure_ready()?;
        self.detect()
    }

    fn read_chip_id(&mut self, chip: &ChipSpec) -> Result<Vec<u8>> {
        self.ensure_ready()?;
        let result = (|| -> Result<Vec<u8>> {
            let params = EzpChipParams::from_chip(chip)?;
            self.configure(&params)?;
            let id = self.read_jedec_id()?;
            Ok(id.to_vec())
        })();
        self.finish(result)
    }

    fn supports_fuse_lock(&self) -> bool {
        true
    }

    fn read_fuse_bytes(&mut self, chip: &ChipSpec, len: u8) -> Result<Vec<u8>> {
        self.ensure_ready()?;
        let result = (|| -> Result<Vec<u8>> {
            let params = EzpChipParams::from_chip(chip)?;
            let packet = fuse_read_packet(len)?;
            self.configure(&params)?;
            let response = self.command(&packet)?;
            Ok(response[..usize::from(len)].to_vec())
        })();
        self.finish(result)
    }

    fn write_fuse_bytes(&mut self, chip: &ChipSpec, data: &[u8]) -> Result<()> {
        self.ensure_ready()?;
        let result = (|| -> Result<()> {
            let params = EzpChipParams::from_chip(chip)?;
            let packet = fuse_write_packet(CMD_FUSE_WRITE, data)?;
            self.configure(&params)?;
            let _ = self.command(&packet)?;
            Ok(())
        })();
        self.finish(result)
    }

    fn write_lock_bytes(&mut self, chip: &ChipSpec, data: &[u8]) -> Result<()> {
        self.ensure_ready()?;
        let result = (|| -> Result<()> {
            let params = EzpChipParams::from_chip(chip)?;
            let packet = fuse_write_packet(CMD_LOCK_WRITE, data)?;
            self.configure(&params)?;
            let _ = self.command(&packet)?;
            Ok(())
        })();
        self.finish(result)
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
        let result = (|| -> Result<Vec<u8>> {
            range.validate(chip.size_bytes, "EZP2025 read")?;
            let params = EzpChipParams::from_chip(chip)?;
            self.read_range_raw(&params, range, cancel, Phase::Reading, progress)
        })();
        self.finish(result)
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
        let result =
            self.write_range_aligned(chip, range, data, cancel, Phase::Programming, progress);
        self.finish(result)
    }

    fn erase_memory(
        &mut self,
        chip: &ChipSpec,
        range: ByteRange,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<()> {
        self.ensure_ready()?;
        let result = self.erase_range_raw(chip, range, cancel, progress);
        self.finish(result)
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
        if !self.handle.is_null() && self.handle != INVALID_HANDLE_VALUE {
            self.end_session();
            unsafe { CloseHandle(self.handle) };
            self.handle = INVALID_HANDLE_VALUE;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omniprog_core::model::{EraseMap, NorAddressing, Voltage};

    fn nor_chip(name: &str, size_bytes: u64, jedec_id: [u8; 3], page_size: u32) -> ChipSpec {
        ChipSpec {
            id: 0,
            family: ChipFamily::SpiNor,
            manufacturer: "TEST".into(),
            name: name.into(),
            size_bytes,
            voltage: Voltage::V3_3,
            jedec_id: Some(jedec_id),
            raw_algorithm: 0,
            speed_factor: 1000,
            geometry: ChipGeometry::SpiNor {
                page_size,
                addressing: NorAddressing::ThreeByte,
                erase_map: EraseMap::uniform(size_bytes, 4096).unwrap(),
                erase_ops: Vec::new(),
                chip_erase: true,
            },
            writable: true,
            source: "test".into(),
            metadata: Vec::new(),
        }
    }

    #[test]
    fn config_packet_matches_vendor_a25l010_layout() {
        let chip = nor_chip("A25L010", 131_072, [0x37, 0x30, 0x11], 256);
        let params = EzpChipParams::from_chip(&chip).unwrap();
        assert_eq!(params.kind, TYPE_SPI_FLASH);
        assert_eq!(params.subtype, 0);
        assert_eq!(params.page_size, 256);
        assert_eq!(params.delay, 1000);
        assert_eq!(params.size, 131_072);
        assert_eq!(params.jedec_id, 0x0037_3011);
        let packet = params.configure_packet(0);
        assert_eq!(packet[0], 1);
        assert_eq!(packet[1], 0x09);
        assert_eq!(packet[2], 0);
        assert_eq!(packet[3], 0);
        assert_eq!(&packet[4..6], &[0x01, 0x00]);
        assert_eq!(&packet[6..8], &[0x03, 0xE8]);
        assert_eq!(&packet[8..12], &[0x00, 0x02, 0x00, 0x00]);
        assert_eq!(&packet[12..16], &[0x00, 0x37, 0x30, 0x11]);
        assert_eq!(packet[18], 0);
        assert_eq!(packet[19], 0x1E);
        assert_eq!(packet[20], 0);
        assert!(packet[21..].iter().all(|&b| b == 0));
    }

    #[test]
    fn setup_and_erase_packet_fields() {
        let packet = setup_packet(CMD_READ_SETUP, 256, 1000, 0x0012_3456);
        assert_eq!(packet[0], 1);
        assert_eq!(packet[1], 7);
        assert_eq!(&packet[4..6], &[0x01, 0x00]); // page big-endian
        assert_eq!(&packet[6..8], &[0xE8, 0x03]); // delay little-endian
        assert_eq!(&packet[8..12], &[0x00, 0x12, 0x34, 0x56]);
        let erase = erase_packet(CMD_ERASE, SPI_CHIP_ERASE_ARG);
        assert_eq!(&erase[16..18], &[0x80, 0x00]);
        let status = erase_packet(CMD_STATUS, 0x1234);
        assert_eq!(status[1], 0x0C);
        assert_eq!(&status[16..18], &[0x12, 0x34]);
    }

    #[test]
    fn report_ids_and_chunk_clamping() {
        for (page, chunk, id) in [
            (8u32, 64usize, 2u8),
            (16, 64, 2),
            (32, 64, 2),
            (64, 64, 2),
            (128, 128, 3),
            (256, 256, 4),
            (264, 264, 6),
            (512, 512, 5),
            (528, 528, 7),
        ] {
            let chip = nor_chip("TEST", 1_048_576, [0xEF, 0x40, 0x14], page);
            let params = EzpChipParams::from_chip(&chip).unwrap();
            assert_eq!(params.transfer_chunk().unwrap(), (chunk, id));
        }
    }

    #[test]
    fn family_mapping_and_subtypes() {
        let i2c = ChipSpec {
            geometry: ChipGeometry::I2cEeprom {
                address_bytes: 2,
                page_size: 32,
                device_address_mask: 0,
                high_address: I2cHighAddress::None,
            },
            family: ChipFamily::I2cEeprom,
            jedec_id: None,
            name: "24C32".into(),
            size_bytes: 4096,
            ..nor_chip("x", 4096, [0, 0, 0], 256)
        };
        let params = EzpChipParams::from_chip(&i2c).unwrap();
        assert_eq!(params.kind, TYPE_I2C_EEPROM_24);
        assert_eq!(params.subtype, 1);
        assert_eq!(params.delay, I2C_DELAY);

        let mw = ChipSpec {
            geometry: ChipGeometry::Microwire {
                org_bits: 16,
                address_bits: 6,
            },
            family: ChipFamily::Microwire,
            raw_algorithm: 0x17,
            jedec_id: None,
            name: "93C46".into(),
            size_bytes: 128,
            ..nor_chip("x", 4096, [0, 0, 0], 256)
        };
        let params = EzpChipParams::from_chip(&mw).unwrap();
        assert_eq!(params.kind, TYPE_MICROWIRE_93);
        assert_eq!(params.subtype, 0x57);
        assert_eq!(params.page_size, 16);

        let eeprom25 = ChipSpec {
            geometry: ChipGeometry::SpiEeprom25 {
                page_size: 16,
                address_bytes: 2,
                a8_command: false,
                chip_erase: false,
            },
            family: ChipFamily::SpiEeprom25,
            raw_algorithm: 1,
            jedec_id: None,
            name: "25AA080".into(),
            size_bytes: 1024,
            ..nor_chip("x", 4096, [0, 0, 0], 256)
        };
        let params = EzpChipParams::from_chip(&eeprom25).unwrap();
        assert_eq!(params.kind, TYPE_SPI_EEPROM_25);
        assert_eq!(params.subtype, 1);

        let eeprom95 = ChipSpec {
            geometry: ChipGeometry::SpiEeprom95 {
                page_size: 32,
                address_bytes: 2,
                a8_command: false,
            },
            family: ChipFamily::SpiEeprom95,
            raw_algorithm: 1,
            jedec_id: None,
            name: "M95080".into(),
            size_bytes: 1024,
            ..nor_chip("x", 4096, [0, 0, 0], 256)
        };
        let params = EzpChipParams::from_chip(&eeprom95).unwrap();
        assert_eq!(params.kind, TYPE_SPI_EEPROM_95);
        assert_eq!(params.subtype, 1);
    }

    #[test]
    fn spi_subtypes_follow_vendor_legacy_groups() {
        let mut sst = nor_chip("SST25VF016B", 2 * 1024 * 1024, [0xBF, 0x25, 0x41], 256);
        assert_eq!(spi_subtype(&sst), 1);
        sst.name = "PCT25VF016B".into();
        assert_eq!(spi_subtype(&sst), 1);
        sst.name = "S25FL256S".into();
        assert_eq!(spi_subtype(&sst), 2);
        sst.name = "W25Q16".into();
        assert_eq!(spi_subtype(&sst), 0);
    }

    #[test]
    fn speed_labels_and_fuse_packets_match_vendor_layout() {
        assert_eq!(SPEED_LABELS.len(), 8);
        let chip = nor_chip("A25L010", 131_072, [0x37, 0x30, 0x11], 256);
        let params = EzpChipParams::from_chip(&chip).unwrap();
        let packet = params.configure_packet(7);
        assert_eq!(packet[18], 7);
        assert_eq!(packet[19], 0x1E);

        let read = fuse_read_packet(4).unwrap();
        assert_eq!(read[0], 1);
        assert_eq!(read[1], 0x03);
        assert_eq!(read[20], 4);
        assert!(fuse_read_packet(0).is_err());
        assert!(fuse_read_packet(44).is_err());

        let fuse = fuse_write_packet(CMD_FUSE_WRITE, &[0xAA, 0xBB]).unwrap();
        assert_eq!(fuse[0], 1);
        assert_eq!(fuse[1], 0x04);
        assert_eq!(fuse[20], 2);
        assert_eq!(&fuse[21..23], &[0xAA, 0xBB]);
        let lock = fuse_write_packet(CMD_LOCK_WRITE, &[0x5A]).unwrap();
        assert_eq!(lock[1], 0x06);
        assert_eq!(lock[20], 1);
        assert_eq!(lock[21], 0x5A);
        let max = fuse_write_packet(CMD_FUSE_WRITE, &[0; 43]).unwrap();
        assert_eq!(max[20], 43);
        assert!(fuse_write_packet(CMD_FUSE_WRITE, &[0; 44]).is_err());
    }

    #[test]
    fn device_ids_round_trip_interface_paths() {
        let path = r"\\?\hid#vid_c251&pid_1c01&mi_00#7&1234abcd&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        let id = device_id_from_path(path);
        assert!(id.starts_with("ezp2025:"));
        assert_eq!(path_from_device_id(&id).unwrap(), path);
        assert!(path_from_device_id("ch347:foo").is_err());
        assert!(path_from_device_id("ezp2025:").is_err());
    }
}
