// SPDX-License-Identifier: GPL-3.0-or-later
//! CH341A over WinUSB through nusb.

use super::core::Link;
use super::{DeviceEntry, wire::*};
use nusb::transfer::{Bulk, In, Out, TransferError};
use nusb::{Endpoint, Interface, MaybeFuture};
use omniprog_core::bus::{BusStats, ProgrammerInfo, ProgrammerProfile};
use omniprog_core::error::{Error, Result};
use std::time::Duration;

const IO_TIMEOUT: Duration = Duration::from_secs(10);
const IN_QUEUE_DEPTH: usize = 32;

fn map_nusb(err: impl std::fmt::Display) -> Error {
    Error::Usb(err.to_string())
}

fn map_transfer_error(err: TransferError) -> Error {
    Error::Usb(format!("USB transfer failed: {err:?}"))
}

/// Enumerate CH341A/CH341B devices visible through WinUSB.
pub(super) fn list_devices() -> Result<Vec<DeviceEntry>> {
    let devices = nusb::list_devices().wait().map_err(map_nusb)?;
    let mut out = Vec::new();
    for info in devices {
        if info.vendor_id() != VID_WCH || info.product_id() != PID_CH341A {
            continue;
        }
        let index = out.len();
        let product = info.product_string().unwrap_or("CH341A");
        let serial = info.serial_number().unwrap_or("");
        out.push(DeviceEntry {
            index,
            id: format!("{}:{}", info.bus_id(), info.device_address()),
            name: product.to_string(),
            detail: if serial.is_empty() {
                format!("VID {:04x}:PID {:04x}", info.vendor_id(), info.product_id())
            } else {
                format!(
                    "VID {:04x}:PID {:04x}, serial {serial}",
                    info.vendor_id(),
                    info.product_id()
                )
            },
        });
    }
    Ok(out)
}

pub(super) fn open_link(index: Option<usize>, profile: &ProgrammerProfile) -> Result<WinUsbLink> {
    let wanted = index.unwrap_or(0);
    let devices = nusb::list_devices().wait().map_err(map_nusb)?;
    let mut matched = devices.filter(|d| d.vendor_id() == VID_WCH && d.product_id() == PID_CH341A);
    let info = matched
        .nth(wanted)
        .ok_or_else(|| Error::DeviceNotFound("CH341A (1a86:5512) not found".into()))?;
    let display = format!(
        "{} {:04x}:{:04x}",
        info.product_string().unwrap_or("CH341A"),
        info.vendor_id(),
        info.product_id()
    );
    let device = info.open().wait().map_err(|e| Error::DriverUnavailable {
        device: display.clone(),
        hint: format!(
            "WinUSB 打开失败：{e}。请用 Zadig 将接口 0 绑定 WinUSB；若已安装 WCH 或 libusb 驱动，可改选对应的驱动后端。"
        ),
    })?;
    let interface = device
        .claim_interface(0)
        .wait()
        .map_err(|e| Error::DriverUnavailable {
            device: display.clone(),
            hint: format!(
                "无法占用接口 0：{e}。请关闭其他占用设备的程序，并确认接口已绑定 WinUSB。"
            ),
        })?;
    let ep_out = interface
        .endpoint::<Bulk, Out>(EP_OUT)
        .map_err(|e| Error::Usb(format!("missing bulk OUT endpoint 0x{EP_OUT:02x}: {e}")))?;
    let ep_in = interface
        .endpoint::<Bulk, In>(EP_IN)
        .map_err(|e| Error::Usb(format!("missing bulk IN endpoint 0x{EP_IN:02x}: {e}")))?;
    Ok(WinUsbLink {
        info: ProgrammerInfo {
            id: "ch341a".into(),
            name: "CH341A".into(),
            detail: format!("{} via WinUSB (profile: {})", display, profile.name),
            capabilities: profile.capabilities,
        },
        _interface: interface,
        ep_out,
        ep_in,
    })
}

pub(super) struct WinUsbLink {
    info: ProgrammerInfo,
    _interface: Interface,
    ep_out: Endpoint<Bulk, Out>,
    ep_in: Endpoint<Bulk, In>,
}

impl WinUsbLink {
    fn cancel_and_drain(&mut self) {
        self.ep_in.cancel_all();
        while self.ep_in.pending() > 0 {
            if self
                .ep_in
                .wait_next_complete(Duration::from_millis(200))
                .is_none()
            {
                break;
            }
        }
        self.ep_out.cancel_all();
        while self.ep_out.pending() > 0 {
            if self
                .ep_out
                .wait_next_complete(Duration::from_millis(200))
                .is_none()
            {
                break;
            }
        }
    }

    /// Submit one OUT transfer and drain the IN response as a pipeline of
    /// 31-byte transfers (the CH341A emits one reply packet per stream packet).
    fn spi_pipeline_inner(
        &mut self,
        out_data: &[u8],
        in_len: usize,
        stats: &mut BusStats,
    ) -> Result<Vec<u8>> {
        let mut out_buf = self.ep_out.allocate(out_data.len());
        out_buf.extend_from_slice(out_data);
        self.ep_out.submit(out_buf);
        stats.usb_transfers += 1;
        stats.bytes_out += out_data.len() as u64;

        let mut response = Vec::with_capacity(in_len);
        let mut remaining = in_len;
        let mut pending_in = 0usize;
        let mut failure: Option<Error> = None;

        loop {
            while pending_in < IN_QUEUE_DEPTH && remaining > 0 {
                let len = remaining.min(31);
                let mut buf = self.ep_in.allocate(len);
                buf.set_requested_len(len);
                self.ep_in.submit(buf);
                pending_in += 1;
                remaining -= len;
                stats.usb_transfers += 1;
            }
            if pending_in == 0 {
                break;
            }
            match self.ep_in.wait_next_complete(IO_TIMEOUT) {
                Some(completion) => {
                    pending_in -= 1;
                    if let Err(err) = completion.status {
                        failure = Some(map_transfer_error(err));
                        break;
                    }
                    if completion.actual_len == 0 {
                        failure = Some(Error::Protocol("empty CH341A IN response".into()));
                        break;
                    }
                    stats.bytes_in += completion.actual_len as u64;
                    response.extend_from_slice(&completion.buffer[..completion.actual_len]);
                }
                None => {
                    failure = Some(Error::Timeout {
                        phase: "USB IN",
                        timeout_ms: IO_TIMEOUT.as_millis() as u64,
                    });
                    break;
                }
            }
        }

        let out_completion = self.ep_out.wait_next_complete(IO_TIMEOUT);
        let out_error = match out_completion {
            Some(c) => match c.status {
                Ok(()) if c.actual_len == out_data.len() => None,
                Ok(()) => Some(Error::Usb(format!(
                    "USB OUT short transfer: {} of {} bytes",
                    c.actual_len,
                    out_data.len()
                ))),
                Err(err) => Some(map_transfer_error(err)),
            },
            None => Some(Error::Timeout {
                phase: "USB OUT",
                timeout_ms: IO_TIMEOUT.as_millis() as u64,
            }),
        };
        if failure.is_some() || out_error.is_some() || remaining > 0 || pending_in > 0 {
            self.cancel_and_drain();
            return Err(failure
                .or(out_error)
                .unwrap_or_else(|| Error::Usb("CH341A SPI pipeline failed".into())));
        }
        if response.len() != in_len {
            return Err(Error::Protocol(format!(
                "CH341A SPI response length {} != expected {in_len}",
                response.len()
            )));
        }
        Ok(response)
    }
}

impl Link for WinUsbLink {
    fn info(&self) -> &ProgrammerInfo {
        &self.info
    }

    fn write_raw(&mut self, data: &[u8], stats: &mut BusStats) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let mut buf = self.ep_out.allocate(data.len());
        buf.extend_from_slice(data);
        let completion = self.ep_out.transfer_blocking(buf, IO_TIMEOUT);
        stats.usb_transfers += 1;
        stats.bytes_out += data.len() as u64;
        match completion.status {
            Ok(()) if completion.actual_len == data.len() => Ok(()),
            Ok(()) => Err(Error::Usb(format!(
                "USB OUT short transfer: {} of {} bytes",
                completion.actual_len,
                data.len()
            ))),
            Err(err) => Err(map_transfer_error(err)),
        }
    }

    fn read_raw(&mut self, len: usize, stats: &mut BusStats) -> Result<Vec<u8>> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let mut buf = self.ep_in.allocate(len);
        buf.set_requested_len(len);
        let completion = self.ep_in.transfer_blocking(buf, IO_TIMEOUT);
        stats.usb_transfers += 1;
        stats.bytes_in += completion.actual_len as u64;
        match completion.status {
            Ok(()) => Ok(completion.buffer[..completion.actual_len].to_vec()),
            Err(err) => Err(map_transfer_error(err)),
        }
    }

    fn spi_pipeline(
        &mut self,
        out_data: &[u8],
        in_len: usize,
        stats: &mut BusStats,
    ) -> Result<Vec<u8>> {
        self.spi_pipeline_inner(out_data, in_len, stats)
    }
}
