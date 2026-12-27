// SPDX-License-Identifier: GPL-3.0-or-later
//! CH347T / CH347F USB2.0 High-Speed SPI/I2C programmer over the WCH
//! `CH341WDM` kernel driver (`CH341W64.SYS`).
//!
//! The vendor `CH347DLLA64.DLL` speaks the same WCH driver IOCTL (`0x223CD0`)
//! through commands 6 (bulk IN read) and 7 (bulk OUT write). This module talks
//! to the driver directly, using the wire protocol documented by the CH347
//! development manual and the open-source IMSProg `ch347.c` / `ch34x_i2c.c`
//! implementations:
//!
//! - SPI: `0xCA` info read, `0xC0` config commit, `0xC1` chip-select control,
//!   `0xC4` block write (with a one-byte status response), `0xC3` block read
//!   request followed by `0xC3` response packets (up to 507 payload bytes
//!   each), and `0xC2` full-duplex transfers.
//! - I2C: `0xAA` stream packets containing `0x74` START, `0x75` STOP,
//!   `0x80|n` OUT (up to 63 bytes), `0xC0|n` IN and `0xC0` for the final byte.
//!   Each OUT byte produces one ACK status byte (`0x01` = ACK) in the IN
//!   stream.

use crate::ch341a::DeviceEntry;
use omniprog_core::bus::{
    BusStats, Programmer, ProgrammerCapabilities, ProgrammerInfo, SpiMode, SpiSpeed,
    SpiTrainingAttempt, SpiTrainingResult,
};
use omniprog_core::control::{CancelToken, Progress};
use omniprog_core::error::{Error, Result};
use omniprog_core::model::{ChipGeometry, ChipSpec};
use omniprog_core::protocols::spi_nor::SpiNor;
use omniprog_core::range::ByteRange;
use omniprog_core::training::{
    HOST_TRAINING_BLOCK_LEN, HOST_TRAINING_REPEATS, collect_training_references,
    training_probe_done,
};
use std::ffi::{CString, c_void};
use std::mem::size_of;
use std::ptr;
use std::time::{Duration, Instant};
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, SP_DEVICE_INTERFACE_DATA,
    SP_DEVICE_INTERFACE_DETAIL_DATA_A, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces,
    SetupDiGetClassDevsA, SetupDiGetDeviceInterfaceDetailA,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileA, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::core::GUID;

/// Stable device-id prefix for SetupDi HID/WCH interface paths.
const DEVICE_ID_PREFIX: &str = "ch347:";

/// WCH CH341/CH347 device interface GUID (`{5446F048-98B4-4EF0-96E8-27994BAC0D00}`).
const WCH_INTERFACE_GUID: GUID = GUID {
    data1: 0x5446_F048,
    data2: 0x98B4,
    data3: 0x4EF0,
    data4: [0x96, 0xE8, 0x27, 0x99, 0x4B, 0xAC, 0x0D, 0x00],
};

const WCH_IOCTL: u32 = 0x0022_3CD0;
const WCH_CMD_READ_DATA: u32 = 6;
const WCH_CMD_WRITE_DATA: u32 = 7;
const WCH_CMD_SET_TIMEOUT: u32 = 9;
const WCH_MAX_TRANSFER: usize = 0x1000;
const WCH_INIT_BUFFER_SIZE: usize = 0x208;
/// `CH347OpenDevice` configures 500 ms read/write timeouts.
const CH347_DEFAULT_TIMEOUT_MS: u32 = 500;

/// SPI command IDs.
const CMD_SPI_INIT: u8 = 0xC0;
const CMD_SPI_CONTROL: u8 = 0xC1;
const CMD_SPI_RD_WR: u8 = 0xC2;
const CMD_SPI_BLOCK_READ: u8 = 0xC3;
const CMD_SPI_BLOCK_WRITE: u8 = 0xC4;
const CMD_INFO_READ: u8 = 0xCA;

/// Maximum payload in one `0xC4` write or one `0xC3` read response packet.
const SPI_MAX_TRX: usize = 507;
/// Buffer size for one `0xC3` response packet (3-byte header + 507 payload).
const SPI_READ_PACKET: usize = SPI_MAX_TRX + 3;
/// Chip-select control bits: `0x80` selects CS0 low (active), `0xC0` releases it.
const SPI_CS_LOW: u8 = 0x80;
const SPI_CS_HIGH: u8 = 0xC0;
/// Select CS0 low with bit 5 set: CH347 automatically releases CS after the
/// next SPI data command completes, saving one USB control transfer.
const SPI_CS_LOW_AUTO: u8 = 0xA0;
/// Default CH347 clock: 15 MHz is the vendor default for CH347T v1.1 and is
/// safe for most adapters; the user can raise it up to 60 MHz in the UI/CLI.
pub const DEFAULT_SPI_SPEED: SpiSpeed = SpiSpeed::Mhz15;
/// Default CH347 SPI mode: mode 0 (CPOL=0, CPHA=0). Mode 3 is selectable in
/// the UI/CLI for compatibility experiments, but on CH347T hardware it can
/// corrupt writes whose final byte has LSB=1.
pub const DEFAULT_SPI_MODE: SpiMode = SpiMode::Mode0;

/// Delay before the first status poll: W25Q-class page program takes roughly
/// 0.3-0.4 ms, and each CH347 status round trip costs ~150 us; waiting first
/// avoids two or three immediately-busy polls per page.
const CH347_STATUS_POLL_INITIAL_DELAY: Duration = Duration::from_micros(350);

/// Host-side SPI speed training: start from the safe 1.875 MHz baseline and
/// probe the selectable CH347 steps fastest-first (max base 30 MHz), then
/// optionally validate 30 MHz + read boost (60 MHz data reads), matching the
/// XTW-5 training flow.
const CH347_TRAINING_BASELINE: SpiSpeed = SpiSpeed::Mhz1_875;
const CH347_TRAINING_CANDIDATES: [SpiSpeed; 4] = [
    SpiSpeed::Mhz3_75,
    SpiSpeed::Mhz7_5,
    SpiSpeed::Mhz15,
    SpiSpeed::Mhz30,
];

/// I2C stream command bytes.
const I2C_STREAM: u8 = 0xAA;
const I2C_STREAM_START: u8 = 0x74;
const I2C_STREAM_STOP: u8 = 0x75;
const I2C_STREAM_OUT: u8 = 0x80;
const I2C_STREAM_IN: u8 = 0xC0;
const I2C_STREAM_END: u8 = 0x00;
/// `0x12` drives SDA/SCL high (match the vendor init sequence).
const I2C_HIGH_LEVELS: u8 = 0x12;
/// `0x60 | speed`: 0 = 20 kHz, 1 = 100 kHz, 2 = 400 kHz, 3 = 750 kHz.
const I2C_SPEED_400K: u8 = 0x62;
/// Maximum data bytes in one I2C `OUT`/`IN` command (low 6 bits).
const I2C_MAX_CHUNK: usize = 63;

#[repr(C, align(8))]
struct DetailBuffer([u8; 4096]);

struct WchDriver {
    handle: HANDLE,
    device: &'static str,
}

impl WchDriver {
    fn open(path: &str) -> Result<Self> {
        let cpath = CString::new(path)
            .map_err(|_| Error::Internal("CH347 device path contains NUL".into()))?;
        let handle = unsafe {
            CreateFileA(
                cpath.as_ptr().cast(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                ptr::null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            let err = unsafe { GetLastError() };
            return Err(Error::DriverUnavailable {
                device: "CH347".into(),
                hint: format!(
                    "打开 CH347 WCH 设备接口失败（Win32 错误 {err}）。请安装 WCH CH341PAR/CH341WDM 驱动（64 位 CH341W64.SYS），并确认设备未被其他程序占用。"
                ),
            });
        }
        Ok(Self {
            handle,
            device: "CH347",
        })
    }

    fn ioctl(&self, input: &[u8], out_len: usize) -> Result<Vec<u8>> {
        // The driver reports `IoStatus.Information = payload + 8` even for
        // write commands, so keep 8 bytes of headroom beyond max(input, out).
        let capacity = input
            .len()
            .max(out_len)
            .checked_add(8)
            .ok_or_else(|| Error::InvalidArgument("CH347 IOCTL buffer size overflow".into()))?;
        let mut buffer = vec![0u8; capacity];
        buffer[..input.len()].copy_from_slice(input);
        let mut returned = 0u32;
        let buffer_ptr = buffer.as_mut_ptr().cast::<c_void>();
        let ok = unsafe {
            DeviceIoControl(
                self.handle,
                WCH_IOCTL,
                buffer_ptr,
                input.len() as u32,
                buffer_ptr,
                out_len as u32,
                &mut returned,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            return Err(Error::Usb(format!(
                "WCH {} 驱动 IOCTL 0x{WCH_IOCTL:08X} 失败（Win32 错误 {err}）",
                self.device
            )));
        }
        buffer.truncate(out_len);
        Ok(buffer)
    }

    fn set_timeout(&self, timeout_ms: u32) -> Result<()> {
        let mut input = vec![0u8; WCH_INIT_BUFFER_SIZE];
        input[0..4].copy_from_slice(&WCH_CMD_SET_TIMEOUT.to_le_bytes());
        input[4..8].copy_from_slice(&8u32.to_le_bytes());
        input[8..12].copy_from_slice(&timeout_ms.to_le_bytes());
        input[12..16].copy_from_slice(&timeout_ms.to_le_bytes());
        let _ = self.ioctl(&input, WCH_INIT_BUFFER_SIZE)?;
        Ok(())
    }

    fn write_bytes(&self, data: &[u8], stats: &mut BusStats) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        if data.len() > WCH_MAX_TRANSFER {
            return Err(Error::InvalidArgument(format!(
                "CH347 USB write is {} bytes (max {WCH_MAX_TRANSFER})",
                data.len()
            )));
        }
        let mut input = Vec::with_capacity(data.len() + 8);
        input.extend_from_slice(&WCH_CMD_WRITE_DATA.to_le_bytes());
        input.extend_from_slice(&(data.len() as u32).to_le_bytes());
        input.extend_from_slice(data);
        let out = self.ioctl(&input, 8)?;
        let sent = out
            .get(4..8)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .unwrap_or(data.len() as u32) as usize;
        stats.usb_transfers += 1;
        stats.bytes_out += sent.min(data.len()) as u64;
        Ok(())
    }

    /// Read one USB IN transfer up to `request` bytes. The WCH DLL requests
    /// at least 32 bytes and truncates the returned count to the request.
    fn read_bytes(&self, request: usize, stats: &mut BusStats) -> Result<Vec<u8>> {
        if request == 0 {
            return Ok(Vec::new());
        }
        if request > WCH_MAX_TRANSFER {
            return Err(Error::InvalidArgument(format!(
                "CH347 USB read is {request} bytes (max {WCH_MAX_TRANSFER})"
            )));
        }
        let request = request.max(32);
        let mut input = Vec::with_capacity(8);
        input.extend_from_slice(&WCH_CMD_READ_DATA.to_le_bytes());
        input.extend_from_slice(&(request as u32).to_le_bytes());
        let out = self.ioctl(&input, request + 8)?;
        let actual = out
            .get(4..8)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
            .unwrap_or(0)
            .min(request);
        stats.usb_transfers += 1;
        stats.bytes_in += actual as u64;
        Ok(out[8..8 + actual].to_vec())
    }
}

impl Drop for WchDriver {
    fn drop(&mut self) {
        if self.handle != INVALID_HANDLE_VALUE && !self.handle.is_null() {
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}

fn last_error() -> u32 {
    unsafe { GetLastError() }
}

fn enumerate_paths() -> Result<Vec<String>> {
    let mut paths = Vec::new();
    unsafe {
        let set = SetupDiGetClassDevsA(
            &WCH_INTERFACE_GUID,
            ptr::null(),
            ptr::null_mut(),
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        );
        if set == -1isize {
            return Err(Error::DriverUnavailable {
                device: "CH347".into(),
                hint: format!(
                    "无法枚举 WCH CH347 设备接口（Win32 错误 {}）。请安装 WCH CH341PAR 驱动（CH341WDM，64 位系统为 CH341W64.SYS）。",
                    last_error()
                ),
            });
        }
        for member in 0..16u32 {
            let mut iface = SP_DEVICE_INTERFACE_DATA {
                cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
                ..Default::default()
            };
            if SetupDiEnumDeviceInterfaces(
                set,
                ptr::null(),
                &WCH_INTERFACE_GUID,
                member,
                &mut iface,
            ) == 0
            {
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
            if len > 0 {
                let path = String::from_utf8_lossy(&bytes[..len]).into_owned();
                if is_ch347_path(&path) {
                    paths.push(path);
                }
            }
        }
        SetupDiDestroyDeviceInfoList(set);
    }
    paths.sort();
    Ok(paths)
}

fn is_ch347_path(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    path.contains("vid_1a86&pid_55db&mi_02")
        || path.contains("vid_1a86&pid_55dd&mi_02")
        || path.contains("vid_1a86&pid_55de&mi_04")
}

fn path_device_name(path: &str) -> &'static str {
    let path = path.to_ascii_lowercase();
    if path.contains("pid_55de") {
        "CH347F"
    } else {
        "CH347T"
    }
}

pub fn list_devices() -> Result<Vec<DeviceEntry>> {
    let paths = enumerate_paths()?;
    Ok(paths
        .into_iter()
        .enumerate()
        .map(|(index, path)| DeviceEntry {
            index,
            id: format!("{DEVICE_ID_PREFIX}{path}"),
            name: path_device_name(&path).into(),
            detail: format!("WCH 驱动 · {path}"),
        })
        .collect())
}

fn open_interface_path(path: &str) -> Result<Box<dyn Programmer>> {
    let device_name = path_device_name(path);
    let driver = WchDriver::open(path)?;
    // CH347OpenDevice configures the driver's I/O timeout; failure is not fatal.
    let _ = driver.set_timeout(CH347_DEFAULT_TIMEOUT_MS);
    let mut dev = Ch347 {
        info: ProgrammerInfo {
            id: "ch347".into(),
            name: device_name.into(),
            detail: format!("WCH CH341WDM 驱动 · {path}"),
            capabilities: ProgrammerCapabilities::CH347,
        },
        driver,
        speed: DEFAULT_SPI_SPEED,
        wire_speed: DEFAULT_SPI_SPEED,
        spi_mode: DEFAULT_SPI_MODE,
        read_boost_enabled: false,
        write_boost_enabled: false,
        write_phase_active: false,
        mode: BusMode::None,
        clock: Instant::now(),
        stats: BusStats::default(),
    };
    dev.read_hardware_config()?;
    dev.ensure_spi(DEFAULT_SPI_SPEED)?;
    Ok(Box::new(dev))
}

pub fn open(index: Option<usize>) -> Result<Box<dyn Programmer>> {
    let wanted = index.unwrap_or(0);
    let paths = enumerate_paths()?;
    let Some(path) = paths.get(wanted) else {
        return Err(Error::DeviceNotFound(
            "CH347 (1a86:55db MI_02 / 55dd MI_02 / 55de MI_04) not found via WCH driver".into(),
        ));
    };
    open_interface_path(path)
}

/// Open a specific CH347 interface by its stable device id. Multiple
/// identical CH347 devices have distinct SetupDi interface paths, so tabs
/// never depend on enumeration order.
pub fn open_by_id(id: &str) -> Result<Box<dyn Programmer>> {
    let path = id
        .strip_prefix(DEVICE_ID_PREFIX)
        .filter(|path| !path.is_empty())
        .ok_or_else(|| Error::InvalidArgument(format!("无效的 CH347 设备标识: {id}")))?;
    if !is_ch347_path(path) {
        return Err(Error::InvalidArgument(format!(
            "设备路径不是 CH347 接口: {path}"
        )));
    }
    open_interface_path(path)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BusMode {
    None,
    Spi,
    I2c,
}

struct Ch347 {
    info: ProgrammerInfo,
    driver: WchDriver,
    /// Selected base (read/training) SPI clock, capped at 30 MHz.
    speed: SpiSpeed,
    /// Clock currently committed to the CH347 SPI controller.
    wire_speed: SpiSpeed,
    spi_mode: SpiMode,
    read_boost_enabled: bool,
    write_boost_enabled: bool,
    write_phase_active: bool,
    mode: BusMode,
    clock: Instant,
    stats: BusStats,
}

fn put_u16(buf: &mut [u8], offset: usize, value: u16) {
    buf[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

/// Build the 26-byte SPI config block (selected mode, MSB first, 8-bit,
/// software CS).
///
/// The vendor DLL maps mode 0..3 to CPOL at offset 6 (`0x0000`/`0x0002`) and
/// CPHA at offset 8 (`0x0000`/`0x0001`). Mode 0 is the default instead of the
/// vendor's historical mode 3: on CH347T hardware, mode 3 dropped/corrupted
/// write commands whose final data byte had LSB=1, which broke page
/// programming and status polling during erase.
fn build_spi_config(speed: SpiSpeed, spi_mode: SpiMode) -> Result<[u8; 26]> {
    let index = speed.ch347_index().ok_or_else(|| {
        Error::Unsupported(format!(
            "CH347 不支持 SPI 速率 {}（可选 30/15/7.5/3.75/1.875 MHz、937.5/468.75 kHz）",
            speed.label()
        ))
    })?;
    let mut cfg = [0u8; 26];
    put_u16(&mut cfg, 0, 0x0000); // 2-line full duplex
    put_u16(&mut cfg, 2, 0x0104); // SPI master
    put_u16(&mut cfg, 4, 0x0000); // 8-bit data
    put_u16(&mut cfg, 6, if spi_mode.cpol() { 0x0002 } else { 0x0000 }); // CPOL
    put_u16(&mut cfg, 8, if spi_mode.cpha() { 0x0001 } else { 0x0000 }); // CPHA
    put_u16(&mut cfg, 10, 0x0200); // software NSS
    // The CH347 register encodes the clock prescaler as index * 8.
    put_u16(&mut cfg, 12, u16::from(index) * 8);
    put_u16(&mut cfg, 14, 0x0000); // MSB first
    // CRCPolynomial and WriteReadInterval stay zero.
    cfg[20] = 0xFF; // MOSI default while reading
    Ok(cfg)
}

fn spi_cs_packet(level: u8) -> [u8; 13] {
    let mut packet = [0u8; 13];
    packet[0] = CMD_SPI_CONTROL;
    packet[1] = 10;
    packet[2] = 0;
    packet[3] = level;
    packet
}

fn spi_block_write_packet(chunk: &[u8]) -> Vec<u8> {
    let mut packet = Vec::with_capacity(3 + chunk.len());
    packet.push(CMD_SPI_BLOCK_WRITE);
    packet.extend_from_slice(&(chunk.len() as u16).to_le_bytes());
    packet.extend_from_slice(chunk);
    packet
}

fn spi_readwrite_packet(chunk: &[u8]) -> Vec<u8> {
    let mut packet = Vec::with_capacity(3 + chunk.len());
    packet.push(CMD_SPI_RD_WR);
    packet.extend_from_slice(&(chunk.len() as u16).to_le_bytes());
    packet.extend_from_slice(chunk);
    packet
}

fn spi_block_read_request(len: usize) -> [u8; 7] {
    let mut packet = [0u8; 7];
    packet[0] = CMD_SPI_BLOCK_READ;
    packet[1] = 4;
    packet[2] = 0;
    packet[3..7].copy_from_slice(&(len as u32).to_le_bytes());
    packet
}

fn validate_spi_write_response(resp: &[u8]) -> Result<()> {
    if resp.len() < 3 || resp[0] != CMD_SPI_BLOCK_WRITE {
        return Err(Error::Protocol(format!(
            "CH347 SPI 写响应异常: {}",
            hex_bytes(resp)
        )));
    }
    let payload_len = usize::from(resp[1]) | (usize::from(resp[2]) << 8);
    if resp.len() < 3 + payload_len {
        return Err(Error::Protocol(format!(
            "CH347 SPI 写响应长度不足: {}",
            hex_bytes(resp)
        )));
    }
    Ok(())
}

fn validate_spi_readwrite_response(resp: &[u8], expected_payload: usize) -> Result<()> {
    if resp.len() < 3 || resp[0] != CMD_SPI_RD_WR {
        return Err(Error::Protocol(format!(
            "CH347 SPI 全双工响应异常: {}",
            hex_bytes(resp)
        )));
    }
    let payload_len = usize::from(resp[1]) | (usize::from(resp[2]) << 8);
    if payload_len != expected_payload || resp.len() < 3 + payload_len {
        return Err(Error::Protocol(format!(
            "CH347 SPI 全双工响应长度异常（声明 {payload_len}，期望 {expected_payload}，实际 {}）",
            resp.len().saturating_sub(3)
        )));
    }
    Ok(())
}

fn push_i2c_out(stream: &mut Vec<u8>, bytes: &[u8]) {
    for chunk in bytes.chunks(I2C_MAX_CHUNK) {
        stream.push(I2C_STREAM_OUT | chunk.len() as u8);
        stream.extend_from_slice(chunk);
    }
}

/// Encode an I2C read of `len` bytes: power-of-chunks `0xC0|n` for the first
/// `len - 1` bytes and the final plain `0xC0` command for the last byte.
fn push_i2c_read(stream: &mut Vec<u8>, len: usize) {
    if len == 0 {
        return;
    }
    let mut remaining = len - 1;
    while remaining > 0 {
        let chunk = remaining.min(I2C_MAX_CHUNK);
        stream.push(I2C_STREAM_IN | chunk as u8);
        remaining -= chunk;
    }
    stream.push(I2C_STREAM_IN);
}

fn i2c_write_stream(addr7: u8, data: &[u8]) -> (Vec<u8>, usize) {
    let mut stream = vec![I2C_STREAM, I2C_STREAM_START];
    let mut out = Vec::with_capacity(1 + data.len());
    out.push(addr7 << 1);
    out.extend_from_slice(data);
    push_i2c_out(&mut stream, &out);
    stream.push(I2C_STREAM_STOP);
    stream.push(I2C_STREAM_END);
    (stream, out.len())
}

fn i2c_read_stream(addr7: u8, read_len: usize) -> (Vec<u8>, usize) {
    let mut stream = vec![I2C_STREAM, I2C_STREAM_START];
    push_i2c_out(&mut stream, &[(addr7 << 1) | 1]);
    push_i2c_read(&mut stream, read_len);
    stream.push(I2C_STREAM_STOP);
    stream.push(I2C_STREAM_END);
    (stream, 1)
}

fn i2c_write_read_stream(addr7: u8, write: &[u8], read_len: usize) -> (Vec<u8>, usize) {
    let mut stream = vec![I2C_STREAM, I2C_STREAM_START];
    let mut out = Vec::with_capacity(1 + write.len());
    out.push(addr7 << 1);
    out.extend_from_slice(write);
    push_i2c_out(&mut stream, &out);
    stream.push(I2C_STREAM_START);
    push_i2c_out(&mut stream, &[(addr7 << 1) | 1]);
    push_i2c_read(&mut stream, read_len);
    stream.push(I2C_STREAM_STOP);
    stream.push(I2C_STREAM_END);
    (stream, out.len() + 1)
}

fn i2c_probe_stream(addr7: u8) -> Vec<u8> {
    vec![
        I2C_STREAM,
        I2C_STREAM_START,
        I2C_STREAM_OUT | 1,
        addr7 << 1,
        I2C_STREAM_STOP,
        I2C_STREAM_END,
    ]
}

/// Read one training reference through the standard SPI NOR read path.
fn read_training_block(
    prog: &mut dyn Programmer,
    chip: &ChipSpec,
    range: ByteRange,
    cancel: &CancelToken,
) -> Result<Vec<u8>> {
    SpiNor::new(prog, chip)?.read(range, cancel, &mut |_| {})
}

/// Data-read transactions eligible for CH347 read boost. Status/ID/SFDP/bank
/// register reads stay at the trained base clock so control paths remain
/// reliable; bulk memory and security-register reads use the boosted clock.
fn transaction_uses_read_boost(write: &[u8], read_len: usize) -> bool {
    if read_len == 0 || write.is_empty() {
        return false;
    }
    !matches!(write[0], 0x05 | 0x35 | 0x15 | 0x9F | 0x5A | 0x16)
}

fn select_transaction_clock(
    speed: SpiSpeed,
    read_boost_enabled: bool,
    write_boost_enabled: bool,
    write_phase_active: bool,
    write: &[u8],
    read_len: usize,
) -> SpiSpeed {
    let boost = speed.ch347_boost().unwrap_or(speed);
    if write_phase_active {
        return if write_boost_enabled { boost } else { speed };
    }
    if read_boost_enabled && transaction_uses_read_boost(write, read_len) {
        return boost;
    }
    speed
}

fn hex_bytes(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(" ")
}

impl Ch347 {
    fn read_hardware_config(&mut self) -> Result<()> {
        // CA 01 00 01 requests the 26-byte SPI controller configuration.
        self.driver
            .write_bytes(&[CMD_INFO_READ, 1, 0, 1], &mut self.stats)?;
        let resp = self.driver.read_bytes(29, &mut self.stats)?;
        if resp.len() < 3 || resp[0] != CMD_INFO_READ {
            return Err(Error::Protocol(format!(
                "CH347 硬件配置读取失败: {}",
                hex_bytes(&resp)
            )));
        }
        let payload_len = usize::from(resp[1]) | (usize::from(resp[2]) << 8);
        if payload_len < 26 || resp.len() < 3 + payload_len {
            return Err(Error::Protocol(format!(
                "CH347 硬件配置长度异常（{} 字节）",
                payload_len
            )));
        }
        Ok(())
    }

    fn write_spi_config(&mut self, speed: SpiSpeed) -> Result<()> {
        let cfg = build_spi_config(speed, self.spi_mode)?;
        let mut packet = Vec::with_capacity(3 + cfg.len());
        packet.push(CMD_SPI_INIT);
        packet.extend_from_slice(&(cfg.len() as u16).to_le_bytes());
        packet.extend_from_slice(&cfg);
        self.driver.write_bytes(&packet, &mut self.stats)?;
        let resp = self.driver.read_bytes(64, &mut self.stats)?;
        if resp.len() < 4 || resp[0] != CMD_SPI_INIT {
            return Err(Error::Protocol(format!(
                "CH347 SPI 初始化响应异常: {}",
                hex_bytes(&resp)
            )));
        }
        let payload_len = usize::from(resp[1]) | (usize::from(resp[2]) << 8);
        if payload_len < 1 || resp.len() < 3 + payload_len {
            return Err(Error::Protocol(format!(
                "CH347 SPI 初始化响应长度异常: {}",
                hex_bytes(&resp)
            )));
        }
        if resp[3] != 0 {
            return Err(Error::Protocol(format!(
                "CH347 SPI 初始化被拒绝（状态 0x{:02X}）",
                resp[3]
            )));
        }
        Ok(())
    }

    fn switch_wire_speed(&mut self, desired: SpiSpeed) -> Result<()> {
        if self.mode != BusMode::Spi {
            self.wire_speed = desired;
            return Ok(());
        }
        if self.wire_speed == desired {
            return Ok(());
        }
        let previous = self.wire_speed;
        if let Err(err) = self.write_spi_config(desired) {
            let _ = self.write_spi_config(previous);
            return Err(err);
        }
        self.wire_speed = desired;
        Ok(())
    }

    fn write_phase_clock(&self) -> SpiSpeed {
        if self.write_boost_enabled {
            self.speed.ch347_boost().unwrap_or(self.speed)
        } else {
            self.speed
        }
    }

    fn transaction_clock(&self, write: &[u8], read_len: usize) -> SpiSpeed {
        select_transaction_clock(
            self.speed,
            self.read_boost_enabled,
            self.write_boost_enabled,
            self.write_phase_active,
            write,
            read_len,
        )
    }

    fn ensure_spi(&mut self, desired_speed: SpiSpeed) -> Result<()> {
        if self.mode == BusMode::Spi && self.wire_speed == desired_speed {
            return Ok(());
        }
        let previous_mode = self.mode;
        if let Err(err) = self.write_spi_config(desired_speed) {
            if previous_mode == BusMode::Spi {
                let _ = self.write_spi_config(self.wire_speed);
            }
            return Err(err);
        }
        self.wire_speed = desired_speed;
        if previous_mode != BusMode::Spi {
            if let Err(err) = self
                .driver
                .write_bytes(&spi_cs_packet(SPI_CS_HIGH), &mut self.stats)
            {
                self.mode = previous_mode;
                return Err(err);
            }
            self.mode = BusMode::Spi;
        }
        Ok(())
    }

    fn train_spi_speed_inner(
        &mut self,
        chip: &ChipSpec,
        cancel: &CancelToken,
        log: &mut dyn FnMut(String),
    ) -> Result<SpiTrainingResult> {
        let baseline = CH347_TRAINING_BASELINE;
        self.set_spi_speed(baseline)?;
        let reference_len = HOST_TRAINING_BLOCK_LEN.min(chip.size_bytes);
        log(format!(
            "SPI 自动训练: 基准 {}，在芯片 8 个等分分区查找 {} 字节非 FF 参考段",
            baseline.label(),
            reference_len
        ));

        let references =
            collect_training_references(chip.size_bytes, reference_len, cancel, |offset| {
                read_training_block(self, chip, ByteRange::new(offset, reference_len), cancel)
            })?;
        let Some(primary) = references.first() else {
            return Err(Error::Protocol(
                "SPI 自动训练失败：芯片 8 个等分分区内未找到非 FF 参考段".into(),
            ));
        };
        let reference_offset = primary.offset;
        let confirm = read_training_block(
            self,
            chip,
            ByteRange::new(reference_offset, reference_len),
            cancel,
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
        for speed in CH347_TRAINING_CANDIDATES.iter().rev().copied() {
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
                    match read_training_block(self, chip, range, cancel) {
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

        // Optional highest mode: 30 MHz base + read boost (60 MHz data reads).
        // Test it only after the 30 MHz base clock itself passed. CH347T 60 MHz
        // reads can show sparse 0->1 sampling errors over longer sustained
        // reads even when repeated small reference blocks look clean, so also
        // snapshot a 1 MiB (or whole-chip) range at 30 MHz and compare the
        // boosted readback against it.
        let mut best_read_boost = false;
        if best_speed == SpiSpeed::Mhz30 {
            cancel.checkpoint()?;
            const BOOST_VERIFY_LEN: u64 = 1024 * 1024;
            let verify_len = BOOST_VERIFY_LEN.min(chip.size_bytes).max(reference_len);
            let verify_start = if chip.size_bytes > verify_len {
                reference_offset.min(chip.size_bytes - verify_len)
            } else {
                0
            };
            let verify_range = ByteRange::new(verify_start, verify_len);
            let mut matched_reads = 0u32;
            let mut total_reads = 0u32;
            let mut failure: Option<String> = None;
            let baseline_snapshot = match read_training_block(self, chip, verify_range, cancel) {
                Ok(data) => Some(data),
                Err(err) => {
                    failure = Some(format!("读取 30 MHz 基础校验范围失败: {err}"));
                    None
                }
            };
            if let Some(baseline_data) = baseline_snapshot.as_ref() {
                if let Err(err) = self.set_read_boost(true) {
                    failure = Some(format!("开启读取翻倍失败: {err}"));
                } else {
                    let started = self.now();
                    loop {
                        cancel.checkpoint()?;
                        total_reads += 1;
                        if total_reads == 1 {
                            match read_training_block(self, chip, verify_range, cancel) {
                                Ok(data) if data == *baseline_data => matched_reads += 1,
                                Ok(data) => {
                                    let offset = data
                                        .iter()
                                        .zip(baseline_data.iter())
                                        .position(|(actual, expected)| actual != expected)
                                        .map(|index| verify_start + index as u64)
                                        .unwrap_or(verify_start);
                                    failure = Some(format!(
                                        "第 {total_reads} 次 60 MHz 读回与 30 MHz 基础读取不一致（偏移 0x{:X}）",
                                        offset
                                    ));
                                    break;
                                }
                                Err(err) => {
                                    failure =
                                        Some(format!("第 {total_reads} 次 60 MHz 读取失败: {err}"));
                                    break;
                                }
                            }
                        } else {
                            let reference =
                                &references[(total_reads as usize - 2) % references.len()];
                            let range = ByteRange::new(reference.offset, reference_len);
                            match read_training_block(self, chip, range, cancel) {
                                Ok(data) if data == reference.data => matched_reads += 1,
                                Ok(_) => {
                                    failure = Some(format!(
                                        "第 {total_reads} 次 60 MHz 读回与 {} 基准不一致（参考段 0x{:X}）",
                                        baseline.label(),
                                        reference.offset
                                    ));
                                    break;
                                }
                                Err(err) => {
                                    failure =
                                        Some(format!("第 {total_reads} 次 60 MHz 读取失败: {err}"));
                                    break;
                                }
                            }
                        }
                        if training_probe_done(self, started, matched_reads, total_reads) {
                            break;
                        }
                    }
                }
            } else {
                total_reads = 1;
            }
            let passed = failure.is_none() && matched_reads >= HOST_TRAINING_REPEATS;
            if passed {
                best_read_boost = true;
                log(format!(
                    "SPI 训练 60 MHz（30 MHz + 读取翻倍）: 通过（{matched_reads}/{total_reads} 次读回一致）"
                ));
            } else if let Some(ref error) = failure {
                log(format!(
                    "SPI 训练 60 MHz（30 MHz + 读取翻倍）: 失败（{error}），使用 30 MHz 基础挡位"
                ));
            }
            attempts.push(SpiTrainingAttempt {
                speed: SpiSpeed::Mhz30,
                read_boost: true,
                passed,
                matched_reads,
                total_reads,
                error: failure,
            });
        } else {
            log("SPI 训练 60 MHz（30 MHz + 读取翻倍）: 跳过（30 MHz 基础挡位未通过）".into());
        }

        self.set_read_boost(false)?;
        self.set_spi_speed(best_speed)?;
        if best_read_boost {
            self.set_read_boost(true)?;
            log("SPI 自动训练完成: 最高稳定配置 30 MHz + 读取翻倍（60 MHz），已自动选择".into());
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

    fn ensure_i2c(&mut self) -> Result<()> {
        if self.mode == BusMode::I2c {
            return Ok(());
        }
        self.driver.write_bytes(
            &[I2C_STREAM, I2C_HIGH_LEVELS, I2C_STREAM_END],
            &mut self.stats,
        )?;
        self.driver.write_bytes(
            &[I2C_STREAM, I2C_SPEED_400K, I2C_STREAM_END],
            &mut self.stats,
        )?;
        self.mode = BusMode::I2c;
        Ok(())
    }

    fn cs(&mut self, level: u8) -> Result<()> {
        self.driver
            .write_bytes(&spi_cs_packet(level), &mut self.stats)
    }

    /// Fast single-packet transaction for short commands/reads: select CS
    /// with auto-release, send a `0xC2` full-duplex transfer (appending
    /// `read_len` dummy bytes) and return the captured read tail. This cuts a
    /// 6-transfer manual CS + `0xC4` + `0xC3` poll down to 3 transfers.
    fn spi_transfer_short(&mut self, write: &[u8], read_len: usize) -> Result<Vec<u8>> {
        let total = write.len() + read_len;
        let mut payload = Vec::with_capacity(total);
        payload.extend_from_slice(write);
        payload.resize(total, 0xFF);
        let result = (|| -> Result<Vec<u8>> {
            self.cs(SPI_CS_LOW_AUTO)?;
            let packet = spi_readwrite_packet(&payload);
            self.driver.write_bytes(&packet, &mut self.stats)?;
            let resp = self.driver.read_bytes(3 + total, &mut self.stats)?;
            validate_spi_readwrite_response(&resp, total)?;
            Ok(resp[3 + write.len()..3 + total].to_vec())
        })();
        if result.is_err() {
            // Best-effort release in case auto-deactivate did not run.
            let _ = self.cs(SPI_CS_HIGH);
        }
        result
    }

    fn spi_read_block(&mut self, read_len: usize) -> Result<Vec<u8>> {
        if read_len == 0 {
            return Ok(Vec::new());
        }
        let request = spi_block_read_request(read_len);
        self.driver.write_bytes(&request, &mut self.stats)?;
        let mut out = Vec::with_capacity(read_len);
        while out.len() < read_len {
            let packet = self.driver.read_bytes(SPI_READ_PACKET, &mut self.stats)?;
            if packet.len() < 3 || packet[0] != CMD_SPI_BLOCK_READ {
                return Err(Error::Protocol(format!(
                    "CH347 SPI 读响应异常: {}",
                    hex_bytes(&packet)
                )));
            }
            let payload_len = usize::from(packet[1]) | (usize::from(packet[2]) << 8);
            if payload_len == 0 || payload_len > packet.len() - 3 {
                return Err(Error::Protocol(format!(
                    "CH347 SPI 读包长度异常（声明 {payload_len}，实际 {}）",
                    packet.len().saturating_sub(3)
                )));
            }
            let take = payload_len.min(read_len - out.len());
            out.extend_from_slice(&packet[3..3 + take]);
        }
        Ok(out)
    }

    fn i2c_exchange(&mut self, stream: &[u8], response_len: usize) -> Result<Vec<u8>> {
        self.driver.write_bytes(stream, &mut self.stats)?;
        if response_len == 0 {
            return Ok(Vec::new());
        }
        let mut out = Vec::with_capacity(response_len);
        while out.len() < response_len {
            let remaining = response_len - out.len();
            let chunk = self
                .driver
                .read_bytes(remaining.min(WCH_MAX_TRANSFER), &mut self.stats)?;
            if chunk.is_empty() {
                return Err(Error::Protocol(format!(
                    "CH347 I2C 响应提前结束（已收 {} / {response_len}）",
                    out.len()
                )));
            }
            let take = chunk.len().min(response_len - out.len());
            out.extend_from_slice(&chunk[..take]);
        }
        Ok(out)
    }
}

impl Programmer for Ch347 {
    fn info(&self) -> &ProgrammerInfo {
        &self.info
    }

    fn spi_transfer(&mut self, write: &[u8], read_len: usize) -> Result<Vec<u8>> {
        if write.is_empty() && read_len == 0 {
            return Ok(Vec::new());
        }
        let desired_clock = self.transaction_clock(write, read_len);
        self.ensure_spi(desired_clock)?;
        if !write.is_empty() && write.len() + read_len <= SPI_MAX_TRX {
            let response = self.spi_transfer_short(write, read_len)?;
            self.stats.transactions += 1;
            self.stats.bytes_out += write.len() as u64;
            self.stats.bytes_in += read_len as u64;
            return Ok(response);
        }
        self.cs(SPI_CS_LOW)?;
        let result = (|| -> Result<Vec<u8>> {
            for chunk in write.chunks(SPI_MAX_TRX) {
                let packet = spi_block_write_packet(chunk);
                self.driver.write_bytes(&packet, &mut self.stats)?;
                let resp = self.driver.read_bytes(64, &mut self.stats)?;
                validate_spi_write_response(&resp)?;
            }
            self.spi_read_block(read_len)
        })();
        // Always release CS, even when a write or read step failed.
        let release = self.cs(SPI_CS_HIGH);
        let response = match (result, release) {
            (Err(err), _) => return Err(err),
            (Ok(_), Err(err)) => return Err(err),
            (Ok(data), Ok(())) => data,
        };
        self.stats.transactions += 1;
        self.stats.bytes_out += write.len() as u64;
        self.stats.bytes_in += read_len as u64;
        Ok(response)
    }

    fn i2c_write(&mut self, addr7: u8, data: &[u8]) -> Result<()> {
        self.ensure_i2c()?;
        let (stream, out_bytes) = i2c_write_stream(addr7, data);
        let response = self.i2c_exchange(&stream, out_bytes)?;
        if let Some((index, status)) = response.iter().enumerate().find(|(_, b)| **b != 1) {
            return Err(Error::Protocol(format!(
                "CH347 I2C 写 NACK（地址 0x{addr7:02X}，第 {index} 字节状态 0x{status:02X}）"
            )));
        }
        self.stats.transactions += 1;
        Ok(())
    }

    fn i2c_read(&mut self, addr7: u8, buf: &mut [u8]) -> Result<()> {
        self.ensure_i2c()?;
        let (stream, status_len) = i2c_read_stream(addr7, buf.len());
        let response = self.i2c_exchange(&stream, status_len + buf.len())?;
        buf.copy_from_slice(&response[status_len..status_len + buf.len()]);
        self.stats.transactions += 1;
        Ok(())
    }

    fn i2c_write_read(&mut self, addr7: u8, write: &[u8], read: &mut [u8]) -> Result<()> {
        if read.is_empty() {
            return self.i2c_write(addr7, write);
        }
        self.ensure_i2c()?;
        let (stream, status_len) = i2c_write_read_stream(addr7, write, read.len());
        let response = self.i2c_exchange(&stream, status_len + read.len())?;
        read.copy_from_slice(&response[status_len..status_len + read.len()]);
        self.stats.transactions += 1;
        Ok(())
    }

    fn i2c_probe(&mut self, addr7: u8) -> Result<bool> {
        self.ensure_i2c()?;
        let stream = i2c_probe_stream(addr7);
        let response = self.i2c_exchange(&stream, 1)?;
        self.stats.transactions += 1;
        Ok(response.first().copied() == Some(1))
    }

    fn supports_spi_speed(&self) -> bool {
        true
    }

    fn spi_speed_steps(&self) -> &'static [SpiSpeed] {
        &SpiSpeed::CH347_STEPS
    }

    fn set_spi_speed(&mut self, speed: SpiSpeed) -> Result<()> {
        if speed.ch347_index().is_none() {
            return Err(Error::Unsupported(format!(
                "CH347 不支持 SPI 速率 {}（可选 30/15/7.5/3.75/1.875 MHz、937.5/468.75 kHz）",
                speed.label()
            )));
        }
        if !SpiSpeed::CH347_STEPS.contains(&speed) {
            return Err(Error::Unsupported(format!(
                "CH347 可选 SPI 速率最高 30 MHz；{} 只能通过读取翻倍/写入翻倍启用",
                speed.label()
            )));
        }
        let previous = self.speed;
        self.speed = speed;
        let desired = if self.write_phase_active {
            self.write_phase_clock()
        } else {
            self.speed
        };
        if let Err(err) = self.switch_wire_speed(desired) {
            self.speed = previous;
            return Err(err);
        }
        if self.mode == BusMode::I2c {
            // Re-initialize the SPI controller with the new clock on the next
            // SPI operation.
            self.mode = BusMode::None;
        }
        Ok(())
    }

    fn supports_spi_mode(&self) -> bool {
        true
    }

    fn spi_mode(&self) -> Option<SpiMode> {
        Some(self.spi_mode)
    }

    fn set_spi_mode(&mut self, spi_mode: SpiMode) -> Result<()> {
        if self.spi_mode == spi_mode {
            if self.mode == BusMode::I2c {
                self.mode = BusMode::None;
            }
            return Ok(());
        }
        let previous = self.spi_mode;
        self.spi_mode = spi_mode;
        if self.mode == BusMode::Spi {
            let speed = self.wire_speed;
            if let Err(err) = self.write_spi_config(speed) {
                self.spi_mode = previous;
                let _ = self.write_spi_config(speed);
                return Err(err);
            }
        }
        if self.mode == BusMode::I2c {
            // Re-initialize the SPI controller with the new mode on the next
            // SPI operation.
            self.mode = BusMode::None;
        }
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
        let original_speed = self.speed;
        let original_read_boost = self.read_boost_enabled;
        self.set_read_boost(false)?;
        let result = self.train_spi_speed_inner(chip, cancel, log);
        match result {
            Ok(outcome) => Ok(outcome),
            Err(err) => {
                let restore_speed = self.set_spi_speed(original_speed);
                let restore_boost = self.set_read_boost(original_read_boost);
                match (restore_speed, restore_boost) {
                    (Ok(()), Ok(())) => Err(err),
                    (Err(restore_err), _) => Err(Error::Protocol(format!(
                        "SPI 自动训练失败: {err}；恢复原 SPI 速率 {} 也失败: {restore_err}",
                        original_speed.label()
                    ))),
                    (Ok(()), Err(restore_err)) => Err(Error::Protocol(format!(
                        "SPI 自动训练失败: {err}；恢复原读取翻倍状态也失败: {restore_err}"
                    ))),
                }
            }
        }
    }

    fn supports_read_boost(&self) -> bool {
        true
    }

    fn set_read_boost(&mut self, enabled: bool) -> Result<()> {
        let previous = self.read_boost_enabled;
        if previous == enabled {
            return Ok(());
        }
        self.read_boost_enabled = enabled;
        if !self.write_phase_active
            && !enabled
            && let Err(err) = self.switch_wire_speed(self.speed)
        {
            self.read_boost_enabled = previous;
            return Err(err);
        }
        Ok(())
    }

    fn supports_write_boost(&self) -> bool {
        true
    }

    fn set_write_boost(&mut self, enabled: bool) -> Result<()> {
        let previous = self.write_boost_enabled;
        if previous == enabled {
            return Ok(());
        }
        self.write_boost_enabled = enabled;
        if self.write_phase_active {
            let desired = self.write_phase_clock();
            if let Err(err) = self.switch_wire_speed(desired) {
                self.write_boost_enabled = previous;
                return Err(err);
            }
        }
        Ok(())
    }

    fn set_write_phase(&mut self, active: bool) -> Result<()> {
        if self.write_phase_active == active {
            return Ok(());
        }
        let previous = self.write_phase_active;
        self.write_phase_active = active;
        let desired = if active {
            self.write_phase_clock()
        } else {
            self.speed
        };
        if let Err(err) = self.switch_wire_speed(desired) {
            self.write_phase_active = previous;
            return Err(err);
        }
        Ok(())
    }

    fn status_poll_initial_delay(&self) -> Duration {
        CH347_STATUS_POLL_INITIAL_DELAY
    }

    fn now(&mut self) -> Duration {
        self.clock.elapsed()
    }

    fn delay(&mut self, duration: Duration) {
        if duration.is_zero() {
            return;
        }
        let target = Instant::now() + duration;
        if duration >= Duration::from_millis(2) {
            let coarse = duration.saturating_sub(Duration::from_micros(500));
            std::thread::sleep(coarse);
        }
        while Instant::now() < target {
            std::hint::spin_loop();
        }
    }

    fn stats(&self) -> BusStats {
        self.stats
    }

    fn reset_stats(&mut self) {
        self.stats = BusStats::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ch347_path_filter_accepts_only_ch347_interfaces() {
        assert!(is_ch347_path(
            r"\\?\usb#vid_1a86&pid_55db&mi_02#6&2887b016&0&0002#{5446f048-98b4-4ef0-96e8-27994bac0d00}"
        ));
        assert!(is_ch347_path(
            r"\\?\usb#vid_1a86&pid_55de&mi_04#6&1&0&0004#{5446f048-98b4-4ef0-96e8-27994bac0d00}"
        ));
        assert!(!is_ch347_path(
            r"\\?\usb#vid_1a86&pid_5512#5&1&0&1#{5446f048-98b4-4ef0-96e8-27994bac0d00}"
        ));
    }

    #[test]
    fn spi_config_matches_ch347_register_layout() {
        let cfg = build_spi_config(SpiSpeed::Mhz15, DEFAULT_SPI_MODE).unwrap();
        assert_eq!(cfg.len(), 26);
        assert_eq!(u16::from_le_bytes([cfg[0], cfg[1]]), 0x0000);
        assert_eq!(u16::from_le_bytes([cfg[2], cfg[3]]), 0x0104);
        assert_eq!(u16::from_le_bytes([cfg[6], cfg[7]]), 0x0000);
        assert_eq!(u16::from_le_bytes([cfg[8], cfg[9]]), 0x0000);
        assert_eq!(u16::from_le_bytes([cfg[10], cfg[11]]), 0x0200);
        assert_eq!(u16::from_le_bytes([cfg[12], cfg[13]]), 16);
        assert_eq!(cfg[20], 0xFF);
        assert!(build_spi_config(SpiSpeed::Mhz36, DEFAULT_SPI_MODE).is_err());
    }

    #[test]
    fn selectable_ch347_speeds_cap_at_30_mhz_and_boost_doubles() {
        assert_eq!(SpiSpeed::CH347_STEPS[0], SpiSpeed::Mhz30);
        assert!(!SpiSpeed::CH347_STEPS.contains(&SpiSpeed::Mhz60));
        assert_eq!(SpiSpeed::Mhz30.ch347_boost(), Some(SpiSpeed::Mhz60));
        assert_eq!(SpiSpeed::Mhz15.ch347_boost(), Some(SpiSpeed::Mhz30));
        assert_eq!(SpiSpeed::Khz468_75.ch347_boost(), Some(SpiSpeed::Khz937_5));
        assert_eq!(SpiSpeed::Mhz60.ch347_boost(), None);
        assert_eq!(SpiSpeed::Mhz36.ch347_boost(), None);
        let boost = build_spi_config(SpiSpeed::Mhz60, DEFAULT_SPI_MODE).unwrap();
        assert_eq!(u16::from_le_bytes([boost[12], boost[13]]), 0);
        let base = build_spi_config(SpiSpeed::Mhz30, DEFAULT_SPI_MODE).unwrap();
        assert_eq!(u16::from_le_bytes([base[12], base[13]]), 8);
    }

    #[test]
    fn read_boost_classification_keeps_control_reads_at_base_clock() {
        assert!(transaction_uses_read_boost(&[0x03, 0, 0, 0], 4096));
        assert!(transaction_uses_read_boost(&[0x48, 0, 0x10, 0], 256));
        assert!(!transaction_uses_read_boost(&[0x05], 1));
        assert!(!transaction_uses_read_boost(&[0x35], 1));
        assert!(!transaction_uses_read_boost(&[0x9F], 3));
        assert!(!transaction_uses_read_boost(&[0x5A, 0, 0, 0, 0], 256));
        assert!(!transaction_uses_read_boost(&[0x02, 0, 0, 0], 0));
        assert!(!transaction_uses_read_boost(&[], 4));
    }

    #[test]
    fn transaction_clock_applies_boost_to_selected_phases_only() {
        let read = [0x03u8, 0, 0, 0];
        let status = [0x05u8];
        let pp = [0x02u8, 0, 0, 0];
        // Base clock: neither boost changes anything.
        assert_eq!(
            select_transaction_clock(SpiSpeed::Mhz30, false, false, false, &read, 4096),
            SpiSpeed::Mhz30
        );
        // Read boost affects data reads, never status polls or writes.
        assert_eq!(
            select_transaction_clock(SpiSpeed::Mhz30, true, false, false, &read, 4096),
            SpiSpeed::Mhz60
        );
        assert_eq!(
            select_transaction_clock(SpiSpeed::Mhz30, true, false, false, &status, 1),
            SpiSpeed::Mhz30
        );
        assert_eq!(
            select_transaction_clock(SpiSpeed::Mhz15, true, false, false, &read, 4096),
            SpiSpeed::Mhz30
        );
        // Write phase uses write boost for every transaction, including
        // status polls and page programs; read boost never leaks into it.
        assert_eq!(
            select_transaction_clock(SpiSpeed::Mhz30, true, true, true, &status, 1),
            SpiSpeed::Mhz60
        );
        assert_eq!(
            select_transaction_clock(SpiSpeed::Mhz30, false, true, true, &pp, 0),
            SpiSpeed::Mhz60
        );
        assert_eq!(
            select_transaction_clock(SpiSpeed::Mhz30, true, false, true, &read, 4096),
            SpiSpeed::Mhz30
        );
        // 60 MHz is already the hardware maximum, so boost is a no-op.
        assert_eq!(
            select_transaction_clock(SpiSpeed::Mhz60, true, true, true, &pp, 0),
            SpiSpeed::Mhz60
        );
    }

    #[test]
    fn spi_config_encodes_all_four_spi_modes() {
        let expected = [
            (SpiMode::Mode0, 0x0000, 0x0000),
            (SpiMode::Mode1, 0x0000, 0x0001),
            (SpiMode::Mode2, 0x0002, 0x0000),
            (SpiMode::Mode3, 0x0002, 0x0001),
        ];
        for (mode, cpol, cpha) in expected {
            let cfg = build_spi_config(SpiSpeed::Mhz15, mode).unwrap();
            assert_eq!(
                u16::from_le_bytes([cfg[6], cfg[7]]),
                cpol,
                "{}",
                mode.label()
            );
            assert_eq!(
                u16::from_le_bytes([cfg[8], cfg[9]]),
                cpha,
                "{}",
                mode.label()
            );
        }
    }

    #[test]
    fn spi_packets_match_wire_format() {
        assert_eq!(spi_cs_packet(SPI_CS_LOW)[3], 0x80);
        assert_eq!(spi_cs_packet(SPI_CS_HIGH)[3], 0xC0);
        let write = spi_block_write_packet(&[0x9F]);
        assert_eq!(write, vec![0xC4, 1, 0, 0x9F]);
        assert_eq!(
            spi_block_read_request(0x1234),
            [0xC3, 4, 0, 0x34, 0x12, 0, 0]
        );
    }

    #[test]
    fn i2c_streams_match_reference_layout() {
        let (stream, out_bytes) = i2c_write_stream(0x50, &[0x00, 0x12]);
        assert_eq!(stream, vec![0xAA, 0x74, 0x83, 0xA0, 0x00, 0x12, 0x75, 0x00]);
        assert_eq!(out_bytes, 3);

        let (stream, status_len) = i2c_write_read_stream(0x50, &[0x00], 4);
        assert_eq!(
            stream,
            vec![
                0xAA, 0x74, 0x82, 0xA0, 0x00, 0x74, 0x81, 0xA1, 0xC3, 0xC0, 0x75, 0x00
            ]
        );
        assert_eq!(status_len, 3);

        let (stream, status_len) = i2c_read_stream(0x50, 1);
        assert_eq!(stream, vec![0xAA, 0x74, 0x81, 0xA1, 0xC0, 0x75, 0x00]);
        assert_eq!(status_len, 1);

        // 70-byte read: 63 + 6 + final 1-byte command.
        let (stream, _) = i2c_write_read_stream(0x50, &[], 70);
        assert_eq!(
            &stream[4..],
            &[0x74, 0x81, 0xA1, 0xFF, 0xC6, 0xC0, 0x75, 0x00]
        );
    }

    #[test]
    fn i2c_out_chunks_at_63_bytes() {
        let data = vec![0u8; 64];
        let (stream, out_bytes) = i2c_write_stream(0x50, &data);
        assert_eq!(out_bytes, 65);
        assert_eq!(stream[2], 0x80 | 63);
        // second OUT command after 63 payload bytes
        assert_eq!(stream[3 + 63], 0x80 | 2);
    }
}
