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
    BusStats, Programmer, ProgrammerCapabilities, ProgrammerInfo, SpiSpeed, SpiTrainingResult,
};
use omniprog_core::control::{CancelToken, Progress};
use omniprog_core::error::{Error, Result};
use omniprog_core::model::ChipSpec;
use omniprog_core::training::host_train_spi_speed;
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
/// Default CH347 clock: 15 MHz is the vendor default for CH347T v1.1 and is
/// safe for most adapters; the user can raise it up to 60 MHz in the UI/CLI.
pub const DEFAULT_SPI_SPEED: SpiSpeed = SpiSpeed::Mhz15;

/// Host-side SPI speed training: start from the safe 1.875 MHz step and climb
/// through the CH347 steps, stopping at the first failing rate.
const CH347_TRAINING_BASELINE: SpiSpeed = SpiSpeed::Mhz1_875;
const CH347_TRAINING_CANDIDATES: [SpiSpeed; 5] = [
    SpiSpeed::Mhz3_75,
    SpiSpeed::Mhz7_5,
    SpiSpeed::Mhz15,
    SpiSpeed::Mhz30,
    SpiSpeed::Mhz60,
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
        mode: BusMode::None,
        clock: Instant::now(),
        stats: BusStats::default(),
    };
    dev.read_hardware_config()?;
    dev.ensure_spi()?;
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
    speed: SpiSpeed,
    mode: BusMode,
    clock: Instant,
    stats: BusStats,
}

fn put_u16(buf: &mut [u8], offset: usize, value: u16) {
    buf[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

/// Build the 26-byte SPI config block (mode 3, MSB first, 8-bit, software CS).
fn build_spi_config(speed: SpiSpeed) -> Result<[u8; 26]> {
    let index = speed.ch347_index().ok_or_else(|| {
        Error::Unsupported(format!(
            "CH347 不支持 SPI 速率 {}（可选 60/30/15/7.5/3.75/1.875 MHz、937.5/468.75 kHz）",
            speed.label()
        ))
    })?;
    let mut cfg = [0u8; 26];
    put_u16(&mut cfg, 0, 0x0000); // 2-line full duplex
    put_u16(&mut cfg, 2, 0x0104); // SPI master
    put_u16(&mut cfg, 4, 0x0000); // 8-bit data
    put_u16(&mut cfg, 6, 0x0002); // CPOL high
    put_u16(&mut cfg, 8, 0x0001); // CPHA second edge (mode 3)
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

    fn commit_spi_config(&mut self) -> Result<()> {
        let cfg = build_spi_config(self.speed)?;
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

    fn ensure_spi(&mut self) -> Result<()> {
        if self.mode == BusMode::Spi {
            return Ok(());
        }
        self.commit_spi_config()?;
        self.driver
            .write_bytes(&spi_cs_packet(SPI_CS_HIGH), &mut self.stats)?;
        self.mode = BusMode::Spi;
        Ok(())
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
        self.ensure_spi()?;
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
            return build_spi_config(speed).map(|_| ());
        }
        let previous = self.speed;
        self.speed = speed;
        if self.mode == BusMode::Spi
            && let Err(err) = self.commit_spi_config()
        {
            self.speed = previous;
            let _ = self.commit_spi_config();
            return Err(err);
        }
        if self.mode == BusMode::I2c {
            // Re-initialize the SPI controller with the new clock on the next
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
        let original_speed = self.speed;
        let result = host_train_spi_speed(
            self,
            chip,
            CH347_TRAINING_BASELINE,
            &CH347_TRAINING_CANDIDATES,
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
        let cfg = build_spi_config(SpiSpeed::Mhz15).unwrap();
        assert_eq!(cfg.len(), 26);
        assert_eq!(u16::from_le_bytes([cfg[0], cfg[1]]), 0x0000);
        assert_eq!(u16::from_le_bytes([cfg[2], cfg[3]]), 0x0104);
        assert_eq!(u16::from_le_bytes([cfg[6], cfg[7]]), 0x0002);
        assert_eq!(u16::from_le_bytes([cfg[8], cfg[9]]), 0x0001);
        assert_eq!(u16::from_le_bytes([cfg[10], cfg[11]]), 0x0200);
        assert_eq!(u16::from_le_bytes([cfg[12], cfg[13]]), 16);
        assert_eq!(cfg[20], 0xFF);
        assert!(build_spi_config(SpiSpeed::Mhz36).is_err());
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
