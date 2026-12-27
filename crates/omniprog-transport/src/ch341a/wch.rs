// SPDX-License-Identifier: GPL-3.0-or-later
//! CH341A over the WCH kernel driver (CH341WDM / CH341W64).
//!
//! The official `CH341DLL.DLL` is 32-bit only, so this 64-bit backend speaks
//! the same driver IOCTL (`0x223CD0`) directly. Buffer layouts mirror the
//! operations used by the WCH DLL: command 7 (write stream), command 6 (read
//! stream), command 20 (write stream + read replies, up to 4096 bytes) and
//! command 9 (driver I/O timeouts, configured during open like the DLL).

use super::core::Link;
use super::{DeviceEntry, wire::*};
use omniprog_core::bus::{BusStats, ProgrammerInfo, ProgrammerProfile};
use omniprog_core::error::{Error, Result};
use std::ffi::{CString, c_void};
use std::mem::size_of;
use std::ptr;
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

/// Stable device-id prefix for SetupDi WCH interface paths.
const DEVICE_ID_PREFIX: &str = "wch:";

/// WCH CH341 device interface GUID (`{5446F048-98B4-4EF0-96E8-27994BAC0D00}`).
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
const WCH_CMD_WRITE_READ: u32 = 20;
const WCH_MAX_TRANSFER: usize = 0x1000;
/// The WCH DLL uses a fixed 0x208-byte in/out buffer for open/init IOCTLs.
const WCH_INIT_BUFFER_SIZE: usize = 0x208;
/// `CH341OpenDevice` configures 2000 ms read/write timeouts.
const WCH_DEFAULT_TIMEOUT_MS: u32 = 2000;
/// 128 A8 packets of 31 payload bytes = 4096 bytes of stream input.
const WCH_SPI_CHUNK_PACKETS: usize = 128;

#[repr(C, align(8))]
struct DetailBuffer([u8; 4096]);

fn last_error() -> u32 {
    unsafe { GetLastError() }
}

fn push_u32(buf: &mut Vec<u8>, value: u32) {
    buf.extend_from_slice(&value.to_le_bytes());
}

fn read_u32(buf: &[u8], offset: usize) -> Option<u32> {
    let bytes: [u8; 4] = buf.get(offset..offset + 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(bytes))
}

fn build_write_data_input(data: &[u8]) -> Vec<u8> {
    let mut input = Vec::with_capacity(data.len() + 8);
    push_u32(&mut input, WCH_CMD_WRITE_DATA);
    push_u32(&mut input, data.len() as u32);
    input.extend_from_slice(data);
    input
}

fn build_read_data_input(request: usize) -> Vec<u8> {
    let mut input = Vec::with_capacity(8);
    push_u32(&mut input, WCH_CMD_READ_DATA);
    push_u32(&mut input, request as u32);
    input
}

fn build_write_read_input(stream: &[u8], read_step: usize, read_times: usize) -> Vec<u8> {
    let mut input = Vec::with_capacity(stream.len() + 16);
    push_u32(&mut input, WCH_CMD_WRITE_READ);
    push_u32(&mut input, (stream.len() + 8) as u32);
    input.extend_from_slice(stream);
    push_u32(&mut input, read_step as u32);
    push_u32(&mut input, read_times as u32);
    input
}

fn build_set_timeout_input(timeout1_ms: u32, timeout2_ms: u32) -> Vec<u8> {
    let mut input = vec![0u8; WCH_INIT_BUFFER_SIZE];
    input[0..4].copy_from_slice(&WCH_CMD_SET_TIMEOUT.to_le_bytes());
    input[4..8].copy_from_slice(&8u32.to_le_bytes());
    input[8..12].copy_from_slice(&timeout1_ms.to_le_bytes());
    input[12..16].copy_from_slice(&timeout2_ms.to_le_bytes());
    input
}

fn ioctl_buffer_capacity(input_len: usize, out_len: usize) -> Option<usize> {
    // The driver reports `IoStatus.Information = payload + 8` even for write
    // commands whose nominal output length is only the 8-byte status header.
    // The WCH DLL therefore passes one shared in/out buffer sized for the
    // input. Keep 8 bytes of headroom beyond the larger of input/output.
    input_len.max(out_len).checked_add(8)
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
                device: "CH341A".into(),
                hint: format!(
                    "无法枚举 WCH CH341 设备接口（Win32 错误 {}）。请安装 WCH CH341 驱动（CH341PAR/WDM，64 位系统为 CH341W64.SYS）。",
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
                if is_ch341a_path(&path) {
                    paths.push(path);
                }
            }
        }
        SetupDiDestroyDeviceInfoList(set);
    }
    paths.sort();
    Ok(paths)
}

/// The WCH interface GUID is shared by CH341A and CH347 devices; the device
/// path carries the USB hardware ID (`...&pid_5512...` for CH341A/CH341B).
fn is_ch341a_path(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    path.contains("vid_1a86&pid_5512") || path.contains("vid_4348&pid_5512")
}

pub(super) fn list_devices() -> Result<Vec<DeviceEntry>> {
    let paths = enumerate_paths()?;
    Ok(paths
        .into_iter()
        .enumerate()
        .map(|(index, path)| DeviceEntry {
            index,
            id: format!("{DEVICE_ID_PREFIX}{path}"),
            name: "CH341A".into(),
            detail: format!("WCH 驱动 · {path}"),
        })
        .collect())
}

fn open_link_path(path: &str, profile: &ProgrammerProfile) -> Result<WchLink> {
    let cpath =
        CString::new(path).map_err(|_| Error::Internal("WCH device path contains NUL".into()))?;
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
        return Err(Error::DriverUnavailable {
            device: "CH341A".into(),
            hint: format!(
                "打开 WCH CH341 设备失败（Win32 错误 {}）。请确认已安装 WCH CH341 驱动且设备未被其他程序占用。",
                last_error()
            ),
        });
    }
    let link = WchLink {
        info: ProgrammerInfo {
            id: "ch341a".into(),
            name: "CH341A".into(),
            detail: format!("WCH driver via IOCTL (profile: {})", profile.name),
            capabilities: profile.capabilities,
        },
        handle,
    };
    // Match CH341OpenDevice: configure the driver's read/write timeout.
    // Failure here is non-fatal, as in the vendor DLL.
    let _ = link.set_timeout(WCH_DEFAULT_TIMEOUT_MS, WCH_DEFAULT_TIMEOUT_MS);
    Ok(link)
}

pub(super) fn open_link(index: Option<usize>, profile: &ProgrammerProfile) -> Result<WchLink> {
    let wanted = index.unwrap_or(0);
    let paths = enumerate_paths()?;
    let Some(path) = paths.get(wanted) else {
        return Err(Error::DriverUnavailable {
            device: "CH341A".into(),
            hint: "未找到 WCH 驱动下的 CH341A 设备接口。请安装 WCH CH341 驱动（CH341PAR/WDM），或改用 WinUSB/libusb 后端。".into(),
        });
    };
    open_link_path(path, profile)
}

pub(super) fn open_link_by_id(id: &str, profile: &ProgrammerProfile) -> Result<WchLink> {
    let path = id
        .strip_prefix(DEVICE_ID_PREFIX)
        .filter(|path| !path.is_empty())
        .ok_or_else(|| Error::InvalidArgument(format!("无效的 WCH CH341 设备标识: {id}")))?;
    if !is_ch341a_path(path) {
        return Err(Error::InvalidArgument(format!(
            "设备路径不是 CH341A 接口: {path}"
        )));
    }
    open_link_path(path, profile)
}

pub(super) struct WchLink {
    info: ProgrammerInfo,
    handle: HANDLE,
}

impl WchLink {
    fn ioctl(&self, input: &[u8], out_len: usize) -> Result<Vec<u8>> {
        let capacity = ioctl_buffer_capacity(input.len(), out_len)
            .ok_or_else(|| Error::InvalidArgument("WCH CH341 IOCTL buffer size overflow".into()))?;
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
            let err = last_error();
            return Err(Error::Usb(format!(
                "WCH CH341 驱动 IOCTL 0x{WCH_IOCTL:08X} 失败（Win32 错误 {err}）"
            )));
        }
        buffer.truncate(out_len);
        Ok(buffer)
    }

    fn set_timeout(&self, timeout1_ms: u32, timeout2_ms: u32) -> Result<()> {
        let input = build_set_timeout_input(timeout1_ms, timeout2_ms);
        let _ = self.ioctl(&input, WCH_INIT_BUFFER_SIZE)?;
        Ok(())
    }

    fn write_data(&self, data: &[u8], stats: &mut BusStats) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        if data.len() > WCH_MAX_TRANSFER {
            return Err(Error::InvalidArgument(format!(
                "WCH stream write is {} bytes (max {WCH_MAX_TRANSFER})",
                data.len()
            )));
        }
        let input = build_write_data_input(data);
        let out = self.ioctl(&input, 8)?;
        let sent = read_u32(&out, 4).unwrap_or(data.len() as u32) as usize;
        stats.usb_transfers += 1;
        stats.bytes_out += sent.min(data.len()) as u64;
        Ok(())
    }

    fn read_data(&self, len: usize, stats: &mut BusStats) -> Result<Vec<u8>> {
        if len == 0 {
            return Ok(Vec::new());
        }
        if len > WCH_MAX_TRANSFER {
            return Err(Error::InvalidArgument(format!(
                "WCH stream read is {len} bytes (max {WCH_MAX_TRANSFER})"
            )));
        }
        // The WCH DLL requests at least 32 bytes and truncates to the caller's
        // requested length using the returned count.
        let request = len.max(32);
        let input = build_read_data_input(request);
        let out = self.ioctl(&input, request + 8)?;
        let actual = read_u32(&out, 4).unwrap_or(0) as usize;
        let take = actual.min(len);
        stats.usb_transfers += 1;
        stats.bytes_in += take as u64;
        Ok(out[8..8 + take].to_vec())
    }

    fn write_read(
        &self,
        stream: &[u8],
        read_step: usize,
        read_times: usize,
        stats: &mut BusStats,
    ) -> Result<Vec<u8>> {
        let read_capacity = read_step
            .checked_mul(read_times)
            .ok_or_else(|| Error::InvalidArgument("WCH read size overflow".into()))?;
        if read_capacity == 0 {
            return Ok(Vec::new());
        }
        if stream.len().max(read_capacity) > WCH_MAX_TRANSFER {
            return Err(Error::InvalidArgument(format!(
                "WCH write/read request exceeds {WCH_MAX_TRANSFER} bytes (stream {}, read {})",
                stream.len(),
                read_capacity
            )));
        }
        let input = build_write_read_input(stream, read_step, read_times);
        let out = self.ioctl(&input, read_capacity + 8)?;
        let actual = read_u32(&out, 4).unwrap_or(0) as usize;
        let take = actual.min(read_capacity);
        stats.usb_transfers += 1;
        stats.bytes_out += stream.len() as u64;
        stats.bytes_in += take as u64;
        Ok(out[8..8 + take].to_vec())
    }
}

impl Drop for WchLink {
    fn drop(&mut self) {
        if self.handle != INVALID_HANDLE_VALUE && !self.handle.is_null() {
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}

impl Link for WchLink {
    fn info(&self) -> &ProgrammerInfo {
        &self.info
    }

    fn write_raw(&mut self, data: &[u8], stats: &mut BusStats) -> Result<()> {
        self.write_data(data, stats)
    }

    fn read_raw(&mut self, len: usize, stats: &mut BusStats) -> Result<Vec<u8>> {
        self.read_data(len, stats)
    }

    fn spi_pipeline(
        &mut self,
        out_data: &[u8],
        in_len: usize,
        stats: &mut BusStats,
    ) -> Result<Vec<u8>> {
        if out_data.len() < CH341_PACKET_LENGTH
            || !out_data[..CH341_PACKET_LENGTH].iter().all(|b| *b == 0)
        {
            return Err(Error::Protocol(
                "WCH SPI stream is missing the leading zero block".into(),
            ));
        }
        let stream = &out_data[CH341_PACKET_LENGTH..];
        let mut response = Vec::with_capacity(in_len);
        let mut payload_remaining = in_len;
        let mut stream_pos = 0usize;
        while payload_remaining > 0 {
            let mut chunk = Vec::new();
            let mut chunk_payload = 0usize;
            let mut packets = 0usize;
            while packets < WCH_SPI_CHUNK_PACKETS && payload_remaining > 0 {
                let packet_payload = payload_remaining.min(CH341_PAYLOAD_PER_PACKET);
                let packet_len = 1 + packet_payload;
                let packet = stream
                    .get(stream_pos..stream_pos + packet_len)
                    .ok_or_else(|| {
                        Error::Protocol("WCH SPI stream is shorter than expected".into())
                    })?;
                if packet[0] != CMD_SPI_STREAM {
                    return Err(Error::Protocol(format!(
                        "unexpected CH341A SPI stream command 0x{:02X}",
                        packet[0]
                    )));
                }
                chunk.extend_from_slice(packet);
                stream_pos += packet_len;
                payload_remaining -= packet_payload;
                chunk_payload += packet_payload;
                packets += 1;
            }
            let read_times = chunk_payload.div_ceil(CH341_PAYLOAD_PER_PACKET);
            let returned = self.write_read(&chunk, CH341_PAYLOAD_PER_PACKET, read_times, stats)?;
            if returned.len() < chunk_payload {
                return Err(Error::Protocol(format!(
                    "WCH SPI chunk returned {} bytes, expected {chunk_payload}",
                    returned.len()
                )));
            }
            response.extend_from_slice(&returned[..chunk_payload]);
        }
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_read_buffer_matches_wch_dll_layout() {
        let stream = [0xA8u8, 0x55, 0xAA];
        let input = build_write_read_input(&stream, 31, 1);
        assert_eq!(input.len(), stream.len() + 16);
        assert_eq!(read_u32(&input, 0), Some(20));
        assert_eq!(read_u32(&input, 4), Some((stream.len() + 8) as u32));
        assert_eq!(&input[8..11], &stream);
        assert_eq!(read_u32(&input, 11), Some(31));
        assert_eq!(read_u32(&input, 15), Some(1));
    }

    #[test]
    fn write_and_read_headers_match_wch_dll_layout() {
        let input = build_write_data_input(&[0xAB, 0x00, 0x20]);
        assert_eq!(read_u32(&input, 0), Some(7));
        assert_eq!(read_u32(&input, 4), Some(3));
        assert_eq!(&input[8..], &[0xAB, 0x00, 0x20]);

        let input = build_read_data_input(32);
        assert_eq!(read_u32(&input, 0), Some(6));
        assert_eq!(read_u32(&input, 4), Some(32));
        assert_eq!(input.len(), 8);
    }

    #[test]
    fn init_timeout_header_matches_wch_dll_layout() {
        let input = build_set_timeout_input(2000, 2000);
        assert_eq!(input.len(), 0x208);
        assert_eq!(read_u32(&input, 0), Some(9));
        assert_eq!(read_u32(&input, 4), Some(8));
        assert_eq!(read_u32(&input, 8), Some(2000));
        assert_eq!(read_u32(&input, 12), Some(2000));
        assert!(input[16..].iter().all(|b| *b == 0));
    }

    #[test]
    fn ioctl_buffer_has_room_for_driver_copy_back() {
        // Write command 7 replies with `payload + 8` bytes even though the
        // nominal output length is only 8; one in-place buffer must fit it.
        assert_eq!(ioctl_buffer_capacity(0x1000 + 8, 8), Some(0x1000 + 16));
        // Read command 6 output carries the 8-byte status header plus data.
        assert_eq!(ioctl_buffer_capacity(8, 0x1000 + 8), Some(0x1000 + 16));
        // Write/read command 20 input and output both fit the shared buffer.
        assert_eq!(
            ioctl_buffer_capacity(0x1000 + 16, 0x800 + 8),
            Some(0x1000 + 24)
        );
    }
}
