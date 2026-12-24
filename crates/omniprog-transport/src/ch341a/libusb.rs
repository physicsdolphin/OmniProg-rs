// SPDX-License-Identifier: GPL-3.0-or-later
//! CH341A over libusb-win32 (`libusb0.sys`).
//!
//! This mirrors IMSProg's Windows workflow: the CH341A interface is bound to
//! the libusb-win32 driver (`libusb0.sys`), and transfers go through the
//! dynamically loaded `libusb0.dll` 0.1 API. No libusb DLL is linked at build
//! time. `libusb0.dll` is installed with the libusb-win32 driver (System32) or
//! can be placed beside `omniprog-workbench.exe`.
//!
//! Large SPI transactions submit the bulk OUT stream and a queue of bulk IN
//! requests concurrently using libusb0's async API, matching the reference
//! IMSProg implementation. Without queued IN transfers the CH341A will stop
//! accepting a long OUT stream once its small IN response buffer fills up.

use super::core::Link;
use super::{DeviceEntry, wire::*};
use omniprog_core::bus::{BusStats, ProgrammerInfo, ProgrammerProfile};
use omniprog_core::error::{Error, Result};
use std::collections::VecDeque;
use std::ffi::{CStr, c_char, c_int, c_ulong, c_void};
use std::mem::size_of;
use std::ptr;
use windows_sys::Win32::Foundation::{FreeLibrary, GetLastError, HMODULE};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryA};

const IO_TIMEOUT_MS: u32 = 10_000;
const LIBUSB0_PATH_MAX: usize = 512;
/// libusb-win32 maps timeout/abort errors to `-ETRANSFER_TIMEDOUT` (116).
const LIBUSB0_ERROR_TIMEDOUT: c_int = -116;
/// Queued IN transfers, same count used by reference IMSProg.
const LIBUSB0_IN_TRANSFERS: usize = 32;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DeviceDescriptor {
    b_length: u8,
    b_descriptor_type: u8,
    bcd_usb: u16,
    b_device_class: u8,
    b_device_sub_class: u8,
    b_device_protocol: u8,
    b_max_packet_size0: u8,
    id_vendor: u16,
    id_product: u16,
    bcd_device: u16,
    i_manufacturer: u8,
    i_product: u8,
    i_serial_number: u8,
    b_num_configurations: u8,
}

const _: () = assert!(size_of::<DeviceDescriptor>() == 18);

/// `struct usb_device` from libusb-win32's header. The header wraps all USB
/// structs in `pshpack1.h`, so the layout is byte-packed.
#[repr(C, packed(1))]
struct UsbDevice {
    next: *mut UsbDevice,
    prev: *mut UsbDevice,
    filename: [c_char; LIBUSB0_PATH_MAX],
    bus: *mut UsbBus,
    descriptor: DeviceDescriptor,
    config: *mut c_void,
    dev: *mut c_void,
    devnum: u8,
    num_children: u8,
    children: *mut *mut UsbDevice,
}

/// `struct usb_bus` from libusb-win32's byte-packed header.
#[repr(C, packed(1))]
struct UsbBus {
    next: *mut UsbBus,
    prev: *mut UsbBus,
    dirname: [c_char; LIBUSB0_PATH_MAX],
    devices: *mut UsbDevice,
    location: c_ulong,
    root_dev: *mut UsbDevice,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<UsbDevice>() == 580);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<UsbBus>() == 548);

type InitFn = unsafe extern "system" fn();
type FindFn = unsafe extern "system" fn() -> c_int;
type GetBussesFn = unsafe extern "system" fn() -> *mut UsbBus;
type OpenFn = unsafe extern "system" fn(*mut UsbDevice) -> *mut c_void;
type CloseFn = unsafe extern "system" fn(*mut c_void) -> c_int;
type ClaimInterfaceFn = unsafe extern "system" fn(*mut c_void, c_int) -> c_int;
type ReleaseInterfaceFn = unsafe extern "system" fn(*mut c_void, c_int) -> c_int;
type BulkWriteFn =
    unsafe extern "system" fn(*mut c_void, c_int, *mut c_char, c_int, c_int) -> c_int;
type BulkReadFn = unsafe extern "system" fn(*mut c_void, c_int, *mut c_char, c_int, c_int) -> c_int;
type BulkSetupAsyncFn = unsafe extern "system" fn(*mut c_void, *mut *mut c_void, u8) -> c_int;
type SubmitAsyncFn = unsafe extern "system" fn(*mut c_void, *mut c_char, c_int) -> c_int;
type ReapAsyncFn = unsafe extern "system" fn(*mut c_void, c_int) -> c_int;
type CancelAsyncFn = unsafe extern "system" fn(*mut c_void) -> c_int;
type FreeAsyncFn = unsafe extern "system" fn(*mut *mut c_void) -> c_int;
type StrerrorFn = unsafe extern "system" fn() -> *const c_char;

struct Libusb0Api {
    module: HMODULE,
    init: InitFn,
    find_busses: FindFn,
    find_devices: FindFn,
    get_busses: GetBussesFn,
    open: OpenFn,
    close: CloseFn,
    claim_interface: ClaimInterfaceFn,
    release_interface: ReleaseInterfaceFn,
    bulk_write: BulkWriteFn,
    bulk_read: BulkReadFn,
    bulk_setup_async: BulkSetupAsyncFn,
    submit_async: SubmitAsyncFn,
    reap_async: ReapAsyncFn,
    cancel_async: CancelAsyncFn,
    free_async: FreeAsyncFn,
    strerror: StrerrorFn,
}

unsafe fn load_symbol<T: Copy>(module: HMODULE, name: &CStr) -> Result<T> {
    let proc = unsafe { GetProcAddress(module, name.as_ptr().cast()) };
    let Some(proc) = proc else {
        return Err(Error::DriverUnavailable {
            device: "CH341A".into(),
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
    fn load() -> Result<Self> {
        let module = unsafe { LoadLibraryA(c"libusb0.dll".as_ptr().cast()) };
        if module.is_null() {
            let code = unsafe { GetLastError() };
            return Err(Error::DriverUnavailable {
                device: "CH341A".into(),
                hint: format!(
                    "未找到 libusb0.dll（Win32 错误 {code}）。请安装 libusb-win32 驱动（libusb0.sys，驱动通常把 64 位 libusb0.dll 安装到 System32），或把 64 位 libusb0.dll 放到程序目录/PATH 中。"
                ),
            });
        }
        match unsafe { Self::load_symbols(module) } {
            Ok(api) => Ok(api),
            Err(err) => {
                unsafe {
                    FreeLibrary(module);
                }
                Err(err)
            }
        }
    }

    unsafe fn load_symbols(module: HMODULE) -> Result<Self> {
        Ok(Self {
            module,
            init: unsafe { load_symbol(module, c"usb_init")? },
            find_busses: unsafe { load_symbol(module, c"usb_find_busses")? },
            find_devices: unsafe { load_symbol(module, c"usb_find_devices")? },
            get_busses: unsafe { load_symbol(module, c"usb_get_busses")? },
            open: unsafe { load_symbol(module, c"usb_open")? },
            close: unsafe { load_symbol(module, c"usb_close")? },
            claim_interface: unsafe { load_symbol(module, c"usb_claim_interface")? },
            release_interface: unsafe { load_symbol(module, c"usb_release_interface")? },
            bulk_write: unsafe { load_symbol(module, c"usb_bulk_write")? },
            bulk_read: unsafe { load_symbol(module, c"usb_bulk_read")? },
            bulk_setup_async: unsafe { load_symbol(module, c"usb_bulk_setup_async")? },
            submit_async: unsafe { load_symbol(module, c"usb_submit_async")? },
            reap_async: unsafe { load_symbol(module, c"usb_reap_async")? },
            cancel_async: unsafe { load_symbol(module, c"usb_cancel_async")? },
            free_async: unsafe { load_symbol(module, c"usb_free_async")? },
            strerror: unsafe { load_symbol(module, c"usb_strerror")? },
        })
    }

    fn error_text(&self) -> String {
        let ptr = unsafe { (self.strerror)() };
        if ptr.is_null() {
            return String::new();
        }
        let text = unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .trim()
            .to_string();
        if text == "No error" {
            String::new()
        } else {
            text
        }
    }

    fn refresh(&self) -> Result<()> {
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

    fn driver_error(&self, action: &str, code: Option<c_int>) -> Error {
        let mut hint = format!("libusb0 {action}");
        if let Some(code) = code {
            hint.push_str(&format!("（错误码 {code}）"));
        }
        let detail = self.error_text();
        if !detail.is_empty() {
            hint.push('：');
            hint.push_str(&detail);
        }
        hint.push_str(
            "。请确认 CH341A 已绑定 libusb-win32 驱动（libusb0.sys），且未被其他程序占用。",
        );
        Error::DriverUnavailable {
            device: "CH341A".into(),
            hint,
        }
    }

    fn collect_matches(&self) -> Result<Vec<UsbDeviceMatch>> {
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
                if descriptor.id_vendor == VID_WCH && descriptor.id_product == PID_CH341A {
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
}

struct UsbDeviceMatch {
    device: *mut UsbDevice,
    descriptor: DeviceDescriptor,
    id: String,
}

unsafe fn c_field_to_string(field: *const c_char) -> String {
    if field.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(field) }
        .to_string_lossy()
        .into_owned()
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

fn map_bulk_error(api: &Libusb0Api, code: c_int) -> Error {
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

fn map_submit_error(api: &Libusb0Api, direction: &str, code: c_int) -> Error {
    let mut msg = format!("libusb0 提交 {direction} 异步传输失败（错误码 {code}）");
    let detail = api.error_text();
    if !detail.is_empty() {
        msg.push('：');
        msg.push_str(&detail);
    }
    Error::Usb(msg)
}

pub(super) fn list_devices() -> Result<Vec<DeviceEntry>> {
    let api = Libusb0Api::load()?;
    let matches = api.collect_matches()?;
    let mut out = Vec::with_capacity(matches.len());
    for (index, matched) in matches.iter().enumerate() {
        out.push(DeviceEntry {
            index,
            id: matched.id.clone(),
            name: "CH341A".into(),
            detail: format!(
                "VID {:04x}:PID {:04x} via libusb0 (libusb-win32/libusb0.sys)",
                matched.descriptor.id_vendor, matched.descriptor.id_product
            ),
        });
    }
    Ok(out)
}

pub(super) fn open_link(index: Option<usize>, profile: &ProgrammerProfile) -> Result<Libusb0Link> {
    let api = Libusb0Api::load()?;
    let matches = api.collect_matches()?;
    let wanted = index.unwrap_or(0);
    let Some(matched) = matches.get(wanted) else {
        return Err(Error::DeviceNotFound(
            "CH341A (1a86:5512) not found via libusb0.sys".into(),
        ));
    };
    let handle = unsafe { (api.open)(matched.device) };
    if handle.is_null() {
        return Err(api.driver_error("打开 CH341A 失败", None));
    }
    let claim_rc = unsafe { (api.claim_interface)(handle, 0) };
    if claim_rc != 0 {
        unsafe {
            (api.close)(handle);
        }
        return Err(api.driver_error("占用接口 0 失败", Some(claim_rc)));
    }
    let (out_ctx, in_ctxs) = match setup_async_contexts(&api, handle) {
        Ok(contexts) => contexts,
        Err(err) => {
            unsafe {
                (api.release_interface)(handle, 0);
                (api.close)(handle);
            }
            return Err(err);
        }
    };
    Ok(Libusb0Link {
        info: ProgrammerInfo {
            id: "ch341a".into(),
            name: "CH341A".into(),
            detail: format!("via libusb0/libusb-win32 (profile: {})", profile.name),
            capabilities: profile.capabilities,
        },
        api,
        handle,
        claimed: true,
        out_ctx,
        in_ctxs,
    })
}

fn setup_async_contexts(
    api: &Libusb0Api,
    handle: *mut c_void,
) -> Result<(*mut c_void, Vec<*mut c_void>)> {
    let setup = |endpoint: u8, direction: &str| -> Result<*mut c_void> {
        let mut ctx: *mut c_void = ptr::null_mut();
        let rc = unsafe { (api.bulk_setup_async)(handle, &mut ctx, endpoint) };
        if rc != 0 || ctx.is_null() {
            return Err(api.driver_error(&format!("创建 {direction} 异步传输失败"), Some(rc)));
        }
        Ok(ctx)
    };
    let out_ctx = setup(EP_OUT, "OUT")?;
    let mut in_ctxs: Vec<*mut c_void> = Vec::with_capacity(LIBUSB0_IN_TRANSFERS);
    for _ in 0..LIBUSB0_IN_TRANSFERS {
        match setup(EP_IN, "IN") {
            Ok(ctx) => in_ctxs.push(ctx),
            Err(err) => {
                for mut ctx in in_ctxs {
                    unsafe {
                        let _ = (api.free_async)(&mut ctx);
                    }
                }
                let mut out_ctx = out_ctx;
                unsafe {
                    let _ = (api.free_async)(&mut out_ctx);
                }
                return Err(err);
            }
        }
    }
    Ok((out_ctx, in_ctxs))
}

pub(super) struct Libusb0Link {
    info: ProgrammerInfo,
    api: Libusb0Api,
    handle: *mut c_void,
    claimed: bool,
    out_ctx: *mut c_void,
    in_ctxs: Vec<*mut c_void>,
}

impl Libusb0Link {
    fn bulk_sync(&self, endpoint: u8, data: &mut [u8], stats: &mut BusStats) -> Result<usize> {
        if data.len() > c_int::MAX as usize {
            return Err(Error::InvalidArgument("libusb0 transfer too large".into()));
        }
        let len = data.len() as c_int;
        let rc = if endpoint == EP_OUT {
            unsafe {
                (self.api.bulk_write)(
                    self.handle,
                    c_int::from(endpoint),
                    data.as_mut_ptr().cast(),
                    len,
                    IO_TIMEOUT_MS as c_int,
                )
            }
        } else {
            unsafe {
                (self.api.bulk_read)(
                    self.handle,
                    c_int::from(endpoint),
                    data.as_mut_ptr().cast(),
                    len,
                    IO_TIMEOUT_MS as c_int,
                )
            }
        };
        if rc < 0 {
            return Err(map_bulk_error(&self.api, rc));
        }
        let actual = rc as usize;
        stats.usb_transfers += 1;
        if endpoint == EP_OUT {
            stats.bytes_out += actual as u64;
        } else {
            stats.bytes_in += actual as u64;
        }
        Ok(actual)
    }

    fn submit_async(&self, ctx: *mut c_void, data: &mut [u8], direction: &str) -> Result<()> {
        if data.len() > c_int::MAX as usize {
            return Err(Error::InvalidArgument("libusb0 transfer too large".into()));
        }
        let rc = unsafe {
            (self.api.submit_async)(ctx, data.as_mut_ptr().cast::<c_char>(), data.len() as c_int)
        };
        if rc != 0 {
            return Err(map_submit_error(&self.api, direction, rc));
        }
        Ok(())
    }

    fn cancel_pending(&self, out_active: &mut bool, in_active: &mut [bool; LIBUSB0_IN_TRANSFERS]) {
        if *out_active {
            unsafe {
                let _ = (self.api.cancel_async)(self.out_ctx);
                let _ = (self.api.reap_async)(self.out_ctx, IO_TIMEOUT_MS as c_int);
            }
            *out_active = false;
        }
        let any_in = in_active.iter().any(|active| *active);
        if !any_in {
            return;
        }
        // Aborting the IN endpoint cancels every queued IN request on it.
        if let Some(slot) = in_active.iter().position(|active| *active) {
            unsafe {
                let _ = (self.api.cancel_async)(self.in_ctxs[slot]);
            }
        }
        for (slot, active) in in_active.iter_mut().enumerate() {
            if *active {
                unsafe {
                    let _ = (self.api.reap_async)(self.in_ctxs[slot], IO_TIMEOUT_MS as c_int);
                }
                *active = false;
            }
        }
    }

    fn run_async_pipeline(
        &self,
        out_data: &mut [u8],
        in_len: usize,
        stats: &mut BusStats,
        out_active: &mut bool,
        in_active: &mut [bool; LIBUSB0_IN_TRANSFERS],
    ) -> Result<Vec<u8>> {
        if out_data.is_empty() {
            return Err(Error::Protocol("empty CH341A SPI OUT stream".into()));
        }
        if in_len == 0 {
            return Err(Error::Protocol("empty CH341A SPI IN length".into()));
        }
        self.submit_async(self.out_ctx, out_data, "OUT")?;
        *out_active = true;

        let context_count = LIBUSB0_IN_TRANSFERS.min(in_len.div_ceil(CH341_PAYLOAD_PER_PACKET));
        let mut buffers = vec![[0u8; CH341_PAYLOAD_PER_PACKET]; context_count];
        let mut queue: VecDeque<(usize, usize)> = VecDeque::with_capacity(context_count);
        let mut requested = 0usize;

        while queue.len() < context_count && requested < in_len {
            let slot = queue.len();
            let segment = (in_len - requested).min(CH341_PAYLOAD_PER_PACKET);
            match self.submit_async(self.in_ctxs[slot], &mut buffers[slot][..segment], "IN") {
                Ok(()) => {
                    in_active[slot] = true;
                    queue.push_back((slot, segment));
                    requested += segment;
                }
                Err(err) => return Err(err),
            }
        }

        let mut response = Vec::with_capacity(in_len);
        while let Some((slot, expected)) = queue.pop_front() {
            let rc = unsafe { (self.api.reap_async)(self.in_ctxs[slot], IO_TIMEOUT_MS as c_int) };
            in_active[slot] = false;
            if rc < 0 {
                return Err(map_bulk_error(&self.api, rc));
            }
            let actual = rc as usize;
            if actual != expected {
                return Err(Error::Protocol(format!(
                    "libusb0 IN 包长度不匹配：期望 {expected}，实际 {actual}"
                )));
            }
            response.extend_from_slice(&buffers[slot][..actual]);
            stats.usb_transfers += 1;
            stats.bytes_in += actual as u64;

            if requested < in_len {
                let segment = (in_len - requested).min(CH341_PAYLOAD_PER_PACKET);
                match self.submit_async(self.in_ctxs[slot], &mut buffers[slot][..segment], "IN") {
                    Ok(()) => {
                        in_active[slot] = true;
                        queue.push_back((slot, segment));
                        requested += segment;
                    }
                    Err(err) => return Err(err),
                }
            }
        }

        let rc = unsafe { (self.api.reap_async)(self.out_ctx, IO_TIMEOUT_MS as c_int) };
        *out_active = false;
        if rc < 0 {
            return Err(map_bulk_error(&self.api, rc));
        }
        let actual = rc as usize;
        if actual != out_data.len() {
            return Err(Error::Usb(format!(
                "libusb0 OUT short transfer: {actual} of {} bytes",
                out_data.len()
            )));
        }
        stats.usb_transfers += 1;
        stats.bytes_out += actual as u64;
        Ok(response)
    }
}

impl Drop for Libusb0Link {
    fn drop(&mut self) {
        unsafe {
            for ctx in &mut self.in_ctxs {
                if !ctx.is_null() {
                    let mut ptr = *ctx;
                    let _ = (self.api.free_async)(&mut ptr);
                    *ctx = ptr::null_mut();
                }
            }
            if !self.out_ctx.is_null() {
                let mut ptr = self.out_ctx;
                let _ = (self.api.free_async)(&mut ptr);
                self.out_ctx = ptr::null_mut();
            }
            if !self.handle.is_null() {
                if self.claimed {
                    (self.api.release_interface)(self.handle, 0);
                    self.claimed = false;
                }
                (self.api.close)(self.handle);
                self.handle = ptr::null_mut();
            }
        }
    }
}

impl Link for Libusb0Link {
    fn info(&self) -> &ProgrammerInfo {
        &self.info
    }

    fn write_raw(&mut self, data: &[u8], stats: &mut BusStats) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let mut buf = data.to_vec();
        let actual = self.bulk_sync(EP_OUT, &mut buf, stats)?;
        if actual != data.len() {
            return Err(Error::Usb(format!(
                "libusb0 OUT short transfer: {actual} of {} bytes",
                data.len()
            )));
        }
        Ok(())
    }

    fn read_raw(&mut self, len: usize, stats: &mut BusStats) -> Result<Vec<u8>> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let mut buf = vec![0u8; len];
        let actual = self.bulk_sync(EP_IN, &mut buf, stats)?;
        buf.truncate(actual);
        Ok(buf)
    }

    fn spi_pipeline(
        &mut self,
        out_data: &[u8],
        in_len: usize,
        stats: &mut BusStats,
    ) -> Result<Vec<u8>> {
        if out_data.len() > c_int::MAX as usize || in_len > c_int::MAX as usize {
            return Err(Error::InvalidArgument("libusb0 transfer too large".into()));
        }
        let mut out_buf = out_data.to_vec();
        let mut out_active = false;
        let mut in_active = [false; LIBUSB0_IN_TRANSFERS];
        let result =
            self.run_async_pipeline(&mut out_buf, in_len, stats, &mut out_active, &mut in_active);
        if result.is_err() {
            self.cancel_pending(&mut out_active, &mut in_active);
        }
        result
    }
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
