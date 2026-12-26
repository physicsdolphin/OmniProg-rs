// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared dynamic binding for libusb-win32 (`libusb0.dll`, the 0.1 API).
//!
//! Devices bound to `libusb0.sys` are enumerated with `usb_find_devices`,
//! matched by VID/PID and opened with `usb_open` + `usb_claim_interface`. No
//! libusb DLL is linked at build time: `libusb0.dll` is installed with the
//! libusb-win32 driver (System32) or can be placed beside the executable.

use omniprog_core::error::{Error, Result};
use std::ffi::{CStr, c_char, c_int, c_ulong, c_void};
use std::mem::size_of;
use std::ptr;
use windows_sys::Win32::Foundation::{FreeLibrary, GetLastError, HMODULE};
use windows_sys::Win32::Globalization::{CP_ACP, MultiByteToWideChar};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryA};

pub(crate) const IO_TIMEOUT_MS: u32 = 10_000;
pub(crate) const LIBUSB0_PATH_MAX: usize = 512;
/// libusb-win32 maps timeout/abort errors to `-ETRANSFER_TIMEDOUT` (116).
pub(crate) const LIBUSB0_ERROR_TIMEDOUT: c_int = -116;
/// Queued IN transfers used by the CH341A stream pipeline (same count as
/// the reference IMSProg implementation).
pub(crate) const LIBUSB0_IN_TRANSFERS: usize = 32;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct DeviceDescriptor {
    pub b_length: u8,
    pub b_descriptor_type: u8,
    pub bcd_usb: u16,
    pub b_device_class: u8,
    pub b_device_sub_class: u8,
    pub b_device_protocol: u8,
    pub b_max_packet_size0: u8,
    pub id_vendor: u16,
    pub id_product: u16,
    pub bcd_device: u16,
    pub i_manufacturer: u8,
    pub i_product: u8,
    pub i_serial_number: u8,
    pub b_num_configurations: u8,
}

const _: () = assert!(size_of::<DeviceDescriptor>() == 18);

/// `struct usb_device` from libusb-win32's header. The header wraps all USB
/// structs in `pshpack1.h`, so the layout is byte-packed.
#[repr(C, packed(1))]
pub(crate) struct UsbDevice {
    pub next: *mut UsbDevice,
    pub prev: *mut UsbDevice,
    pub filename: [c_char; LIBUSB0_PATH_MAX],
    pub bus: *mut UsbBus,
    pub descriptor: DeviceDescriptor,
    pub config: *mut c_void,
    pub dev: *mut c_void,
    pub devnum: u8,
    pub num_children: u8,
    pub children: *mut *mut UsbDevice,
}

/// `struct usb_bus` from libusb-win32's byte-packed header.
#[repr(C, packed(1))]
pub(crate) struct UsbBus {
    pub next: *mut UsbBus,
    pub prev: *mut UsbBus,
    pub dirname: [c_char; LIBUSB0_PATH_MAX],
    pub devices: *mut UsbDevice,
    pub location: c_ulong,
    pub root_dev: *mut UsbDevice,
}

/// `struct usb_endpoint_descriptor` from libusb-win32's packed header.
#[repr(C, packed(1))]
pub(crate) struct UsbEndpointDescriptor {
    pub b_length: u8,
    pub b_descriptor_type: u8,
    pub b_endpoint_address: u8,
    pub bm_attributes: u8,
    pub w_max_packet_size: u16,
    pub b_interval: u8,
    pub b_refresh: u8,
    pub b_synch_address: u8,
    pub extra: *mut u8,
    pub extralen: c_int,
}

/// `struct usb_interface_descriptor` from libusb-win32's packed header.
#[repr(C, packed(1))]
pub(crate) struct UsbInterfaceDescriptor {
    pub b_length: u8,
    pub b_descriptor_type: u8,
    pub b_interface_number: u8,
    pub b_alternate_setting: u8,
    pub b_num_endpoints: u8,
    pub b_interface_class: u8,
    pub b_interface_sub_class: u8,
    pub b_interface_protocol: u8,
    pub i_interface: u8,
    pub endpoint: *mut UsbEndpointDescriptor,
    pub extra: *mut u8,
    pub extralen: c_int,
}

/// `struct usb_interface` from libusb-win32's header (first two fields are
/// the ones needed to reach the active altsetting).
#[repr(C)]
pub(crate) struct UsbInterface {
    pub altsetting: *mut UsbInterfaceDescriptor,
    pub num_altsetting: c_int,
}

/// `struct usb_config_descriptor` from libusb-win32's packed header.
#[repr(C, packed(1))]
pub(crate) struct UsbConfigDescriptor {
    pub b_length: u8,
    pub b_descriptor_type: u8,
    pub w_total_length: u16,
    pub b_num_interfaces: u8,
    pub b_configuration_value: u8,
    pub i_configuration: u8,
    pub bm_attributes: u8,
    pub max_power: u8,
    pub interface: *mut UsbInterface,
    pub extra: *mut u8,
    pub extralen: c_int,
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(size_of::<UsbDevice>() == 580);
    assert!(size_of::<UsbBus>() == 548);
    assert!(size_of::<UsbEndpointDescriptor>() == 21);
    assert!(size_of::<UsbInterfaceDescriptor>() == 29);
    assert!(size_of::<UsbConfigDescriptor>() == 29);
};

pub(crate) type OpenFn = unsafe extern "system" fn(*mut UsbDevice) -> *mut c_void;
pub(crate) type CloseFn = unsafe extern "system" fn(*mut c_void) -> c_int;
pub(crate) type ClaimInterfaceFn = unsafe extern "system" fn(*mut c_void, c_int) -> c_int;
pub(crate) type ReleaseInterfaceFn = unsafe extern "system" fn(*mut c_void, c_int) -> c_int;
pub(crate) type BulkWriteFn =
    unsafe extern "system" fn(*mut c_void, c_int, *mut c_char, c_int, c_int) -> c_int;
pub(crate) type BulkReadFn =
    unsafe extern "system" fn(*mut c_void, c_int, *mut c_char, c_int, c_int) -> c_int;
pub(crate) type BulkSetupAsyncFn =
    unsafe extern "system" fn(*mut c_void, *mut *mut c_void, u8) -> c_int;
pub(crate) type SubmitAsyncFn = unsafe extern "system" fn(*mut c_void, *mut c_char, c_int) -> c_int;
pub(crate) type ReapAsyncFn = unsafe extern "system" fn(*mut c_void, c_int) -> c_int;
pub(crate) type CancelAsyncFn = unsafe extern "system" fn(*mut c_void) -> c_int;
pub(crate) type FreeAsyncFn = unsafe extern "system" fn(*mut *mut c_void) -> c_int;
pub(crate) type StrerrorFn = unsafe extern "system" fn() -> *const c_char;
pub(crate) type ClearHaltFn = unsafe extern "system" fn(*mut c_void, c_int) -> c_int;
pub(crate) type GetStringSimpleFn =
    unsafe extern "system" fn(*mut c_void, c_int, *mut c_char, usize) -> c_int;

type InitFn = unsafe extern "system" fn();
type FindFn = unsafe extern "system" fn() -> c_int;
type GetBussesFn = unsafe extern "system" fn() -> *mut UsbBus;

/// One enumerated device matching the requested VID/PID.
pub(crate) struct UsbDeviceMatch {
    pub device: *mut UsbDevice,
    pub descriptor: DeviceDescriptor,
    /// `bus- dirname : devnum`, unique while the device stays attached.
    pub id: String,
}

pub(crate) struct Libusb0Api {
    module: HMODULE,
    /// Device label used in driver error hints.
    device: &'static str,
    init: InitFn,
    find_busses: FindFn,
    find_devices: FindFn,
    get_busses: GetBussesFn,
    strerror: StrerrorFn,
    pub open: OpenFn,
    pub close: CloseFn,
    pub claim_interface: ClaimInterfaceFn,
    pub release_interface: ReleaseInterfaceFn,
    pub bulk_write: BulkWriteFn,
    pub bulk_read: BulkReadFn,
    pub bulk_setup_async: BulkSetupAsyncFn,
    pub submit_async: SubmitAsyncFn,
    pub reap_async: ReapAsyncFn,
    pub cancel_async: CancelAsyncFn,
    pub free_async: FreeAsyncFn,
    pub clear_halt: ClearHaltFn,
    /// `usb_get_string_simple`; absent in some libusb-win32 builds.
    pub get_string_simple: Option<GetStringSimpleFn>,
}

unsafe fn load_symbol<T: Copy>(device: &str, module: HMODULE, name: &CStr) -> Result<T> {
    let proc = unsafe { GetProcAddress(module, name.as_ptr().cast()) };
    let Some(proc) = proc else {
        return Err(Error::DriverUnavailable {
            device: device.to_string(),
            hint: format!(
                "libusb0.dll 缺少导出函数 {}；请安装/更新 libusb-win32 驱动（libusb0.sys）",
                name.to_string_lossy()
            ),
        });
    };
    if size_of::<T>() != size_of::<usize>() {
        return Err(Error::Internal("unexpected function pointer size".into()));
    }
    let raw = proc as usize;
    Ok(unsafe { std::mem::transmute_copy(&raw) })
}

impl Libusb0Api {
    /// Load `libusb0.dll` and resolve the 0.1 API. `device` names the
    /// programmer in error hints.
    pub(crate) fn load(device: &'static str) -> Result<Self> {
        let module = unsafe { LoadLibraryA(c"libusb0.dll".as_ptr().cast()) };
        if module.is_null() {
            let code = unsafe { GetLastError() };
            return Err(Error::DriverUnavailable {
                device: device.to_string(),
                hint: format!(
                    "未找到 libusb0.dll（Win32 错误 {code}）。请安装 libusb-win32 驱动（libusb0.sys，驱动通常把 64 位 libusb0.dll 安装到 System32），或把 64 位 libusb0.dll 放到程序目录/PATH 中。"
                ),
            });
        }
        match unsafe { Self::load_symbols(device, module) } {
            Ok(api) => Ok(api),
            Err(err) => {
                unsafe {
                    FreeLibrary(module);
                }
                Err(err)
            }
        }
    }

    unsafe fn load_symbols(device: &'static str, module: HMODULE) -> Result<Self> {
        Ok(Self {
            module,
            device,
            init: unsafe { load_symbol(device, module, c"usb_init")? },
            find_busses: unsafe { load_symbol(device, module, c"usb_find_busses")? },
            find_devices: unsafe { load_symbol(device, module, c"usb_find_devices")? },
            get_busses: unsafe { load_symbol(device, module, c"usb_get_busses")? },
            open: unsafe { load_symbol(device, module, c"usb_open")? },
            close: unsafe { load_symbol(device, module, c"usb_close")? },
            claim_interface: unsafe { load_symbol(device, module, c"usb_claim_interface")? },
            release_interface: unsafe { load_symbol(device, module, c"usb_release_interface")? },
            bulk_write: unsafe { load_symbol(device, module, c"usb_bulk_write")? },
            bulk_read: unsafe { load_symbol(device, module, c"usb_bulk_read")? },
            bulk_setup_async: unsafe { load_symbol(device, module, c"usb_bulk_setup_async")? },
            submit_async: unsafe { load_symbol(device, module, c"usb_submit_async")? },
            reap_async: unsafe { load_symbol(device, module, c"usb_reap_async")? },
            cancel_async: unsafe { load_symbol(device, module, c"usb_cancel_async")? },
            free_async: unsafe { load_symbol(device, module, c"usb_free_async")? },
            clear_halt: unsafe { load_symbol(device, module, c"usb_clear_halt")? },
            strerror: unsafe { load_symbol(device, module, c"usb_strerror")? },
            get_string_simple: unsafe {
                GetProcAddress(module, c"usb_get_string_simple".as_ptr().cast()).map(|proc| {
                    let raw = proc as usize;
                    std::mem::transmute_copy(&raw)
                })
            },
        })
    }

    /// Read one USB string descriptor as plain text.
    pub(crate) fn string_simple(&self, handle: *mut c_void, index: u8) -> Option<String> {
        let get = self.get_string_simple?;
        let mut buffer = [0 as c_char; 256];
        let len = unsafe {
            get(
                handle,
                c_int::from(index),
                buffer.as_mut_ptr(),
                buffer.len(),
            )
        };
        if len <= 0 {
            return None;
        }
        let bytes: Vec<u8> = buffer[..len as usize]
            .iter()
            .map(|&c| c as u8)
            .take_while(|&b| b != 0)
            .collect();
        Some(decode_windows_ansi(&bytes).trim().to_string())
    }

    pub(crate) fn error_text(&self) -> String {
        let ptr = unsafe { (self.strerror)() };
        if ptr.is_null() {
            return String::new();
        }
        let raw = unsafe { CStr::from_ptr(ptr) }.to_bytes();
        let text = decode_windows_ansi(raw).trim().to_string();
        if text == "No error" {
            String::new()
        } else {
            text
        }
    }

    pub(crate) fn refresh(&self) -> Result<()> {
        unsafe {
            (self.init)();
        }
        let busses = unsafe { (self.find_busses)() };
        if busses < 0 {
            return Err(self.driver_error("枚举 USB 总线失败", Some(busses)));
        }
        let devices = unsafe { (self.find_devices)() };
        if devices < 0 {
            return Err(self.driver_error("枚举 USB 设备失败", Some(devices)));
        }
        Ok(())
    }

    pub(crate) fn driver_error(&self, action: &str, code: Option<c_int>) -> Error {
        let mut hint = format!("libusb0 {action}");
        if let Some(code) = code {
            hint.push_str(&format!("（错误码 {code}）"));
        }
        let detail = self.error_text();
        if !detail.is_empty() {
            hint.push('：');
            hint.push_str(&detail);
        }
        hint.push_str(&format!(
            "。请确认 {} 已绑定 libusb-win32 驱动（libusb0.sys），且未被其他程序占用。",
            self.device
        ));
        Error::DriverUnavailable {
            device: self.device.to_string(),
            hint,
        }
    }

    pub(crate) fn collect_matches(&self, vid: u16, pid: u16) -> Result<Vec<UsbDeviceMatch>> {
        self.refresh()?;
        let mut matches = Vec::new();
        let mut bus = unsafe { (self.get_busses)() };
        let mut bus_guard = 0usize;
        while !bus.is_null() && bus_guard < 1024 {
            bus_guard += 1;
            let bus_name = unsafe { c_field_to_string(ptr::addr_of!((*bus).dirname).cast()) };
            let mut device = unsafe { ptr::addr_of!((*bus).devices).read_unaligned() };
            let mut device_guard = 0usize;
            while !device.is_null() && device_guard < 4096 {
                device_guard += 1;
                let descriptor = unsafe { ptr::addr_of!((*device).descriptor).read_unaligned() };
                if descriptor.id_vendor == vid && descriptor.id_product == pid {
                    let devnum = unsafe { ptr::addr_of!((*device).devnum).read_unaligned() };
                    matches.push(UsbDeviceMatch {
                        device,
                        descriptor,
                        id: format!("{bus_name}:{devnum}"),
                    });
                }
                device = unsafe { ptr::addr_of!((*device).next).read_unaligned() };
            }
            bus = unsafe { ptr::addr_of!((*bus).next).read_unaligned() };
        }
        Ok(matches)
    }

    /// Open the matched device and claim interface 0, the sequence the
    /// libusb-win32 reference clients use before bulk transfers.
    pub(crate) fn open_claimed(&self, matched: &UsbDeviceMatch) -> Result<*mut c_void> {
        let handle = unsafe { (self.open)(matched.device) };
        if handle.is_null() {
            return Err(self.driver_error(&format!("打开 {} 失败", self.device), None));
        }
        let claim_rc = unsafe { (self.claim_interface)(handle, 0) };
        if claim_rc != 0 {
            unsafe {
                (self.close)(handle);
            }
            return Err(self.driver_error("占用接口 0 失败", Some(claim_rc)));
        }
        Ok(handle)
    }

    /// Release interface 0 and close the handle.
    pub(crate) fn release_close(&self, handle: *mut c_void) {
        if handle.is_null() {
            return;
        }
        unsafe {
            (self.release_interface)(handle, 0);
            (self.close)(handle);
        }
    }
}

/// Endpoint addresses of the active altsetting from libusb-win32's already
/// parsed configuration descriptor cache. Reading this structure issues no
/// USB traffic, so device discovery cannot disturb hotplug endpoint state.
pub(crate) fn interface_endpoint_addresses(matched: &UsbDeviceMatch) -> Option<Vec<u8>> {
    unsafe {
        let config =
            ptr::addr_of!((*matched.device).config).read_unaligned() as *const UsbConfigDescriptor;
        if config.is_null() {
            return None;
        }
        let interface = ptr::addr_of!((*config).interface).read_unaligned();
        if interface.is_null() {
            return None;
        }
        let num_altsetting = ptr::addr_of!((*interface).num_altsetting).read_unaligned();
        if num_altsetting <= 0 {
            return None;
        }
        let alt = ptr::addr_of!((*interface).altsetting).read_unaligned();
        if alt.is_null() {
            return None;
        }
        let count = ptr::addr_of!((*alt).b_num_endpoints).read_unaligned() as usize;
        let endpoints = ptr::addr_of!((*alt).endpoint).read_unaligned();
        if endpoints.is_null() {
            return None;
        }
        let mut addresses = Vec::with_capacity(count);
        for index in 0..count {
            let endpoint = endpoints.add(index);
            addresses.push(ptr::addr_of!((*endpoint).b_endpoint_address).read_unaligned());
        }
        Some(addresses)
    }
}

pub(crate) unsafe fn c_field_to_string(field: *const c_char) -> String {
    if field.is_null() {
        return String::new();
    }
    decode_windows_ansi(unsafe { CStr::from_ptr(field) }.to_bytes())
}

/// libusb-win32 formats Windows error strings in the active ANSI code page
/// (for example GBK on Chinese Windows). Decode them as such instead of
/// treating the bytes as UTF-8, which produced replacement-character mojibake.
fn decode_windows_ansi(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    let Ok(len) = i32::try_from(bytes.len()) else {
        return String::from_utf8_lossy(bytes).into_owned();
    };
    let required =
        unsafe { MultiByteToWideChar(CP_ACP, 0, bytes.as_ptr(), len, ptr::null_mut(), 0) };
    if required <= 0 {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let mut wide = vec![0u16; required as usize];
    let written =
        unsafe { MultiByteToWideChar(CP_ACP, 0, bytes.as_ptr(), len, wide.as_mut_ptr(), required) };
    if written <= 0 {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    String::from_utf16_lossy(&wide[..written as usize])
}

impl Drop for Libusb0Api {
    fn drop(&mut self) {
        if !self.module.is_null() {
            unsafe {
                FreeLibrary(self.module);
            }
        }
    }
}

pub(crate) fn map_bulk_error(api: &Libusb0Api, code: c_int) -> Error {
    if code == LIBUSB0_ERROR_TIMEDOUT {
        Error::Timeout {
            phase: "libusb0 bulk transfer",
            timeout_ms: u64::from(IO_TIMEOUT_MS),
        }
    } else {
        let mut msg = format!("libusb0 批量传输失败（错误码 {code}）");
        let detail = api.error_text();
        if !detail.is_empty() {
            msg.push('：');
            msg.push_str(&detail);
        }
        Error::Usb(msg)
    }
}

pub(crate) fn map_submit_error(api: &Libusb0Api, direction: &str, code: c_int) -> Error {
    let mut msg = format!("libusb0 提交 {direction} 异步传输失败（错误码 {code}）");
    let detail = api.error_text();
    if !detail.is_empty() {
        msg.push('：');
        msg.push_str(&detail);
    }
    Error::Usb(msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn libusb0_struct_sizes_match_header_packing() {
        assert_eq!(size_of::<DeviceDescriptor>(), 18);
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(size_of::<UsbDevice>(), 580);
            assert_eq!(size_of::<UsbBus>(), 548);
        }
    }
}
