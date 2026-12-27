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
use crate::libusb0::{
    IO_TIMEOUT_MS, LIBUSB0_IN_TRANSFERS, Libusb0Api, map_bulk_error, map_submit_error,
};
use omniprog_core::bus::{BusStats, ProgrammerInfo, ProgrammerProfile};
use omniprog_core::error::{Error, Result};
use std::collections::VecDeque;
use std::ffi::{c_char, c_int, c_void};
use std::ptr;

pub(super) fn list_devices() -> Result<Vec<DeviceEntry>> {
    let api = Libusb0Api::load("CH341A")?;
    let matches = api.collect_matches(VID_WCH, PID_CH341A)?;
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
    let api = Libusb0Api::load("CH341A")?;
    let matches = api.collect_matches(VID_WCH, PID_CH341A)?;
    let wanted = index.unwrap_or(0);
    let Some(matched) = matches.get(wanted) else {
        return Err(Error::DeviceNotFound(
            "CH341A (1a86:5512) not found via libusb0.sys".into(),
        ));
    };
    let handle = api.open_claimed(matched)?;
    let (out_ctx, in_ctxs) = match setup_async_contexts(&api, handle) {
        Ok(contexts) => contexts,
        Err(err) => {
            api.release_close(handle);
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
