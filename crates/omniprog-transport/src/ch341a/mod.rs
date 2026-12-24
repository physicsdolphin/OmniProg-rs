// SPDX-License-Identifier: GPL-3.0-or-later
//! CH341A transport with selectable USB driver backends.
//!
//! - `WinUsb`: direct nusb access to a WinUSB-bound interface (no vendor DLL).
//! - `Libusb`: dynamic load of `libusb0.dll` (libusb-win32 `libusb0.sys`
//!   driver binding, as used by IMSProg on Windows; async bulk IN pipeline).
//! - `Wch`: direct IOCTL access to the WCH CH341 kernel driver (CH341WDM /
//!   CH341W64). The official `CH341DLL.DLL` is 32-bit only, so a 64-bit Rust
//!   process implements the same driver IOCTLs directly.

pub mod wire;

mod core;
#[cfg(windows)]
mod libusb;
#[cfg(windows)]
mod wch;
mod winusb;

use crate::profiles::profile_by_id;
use omniprog_core::bus::{Programmer, ProgrammerProfile};
use omniprog_core::error::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DriverBackend {
    WinUsb,
    Libusb,
    Wch,
    Xtw5,
}

impl DriverBackend {
    pub const ALL: [Self; 4] = [Self::WinUsb, Self::Libusb, Self::Wch, Self::Xtw5];

    pub const fn id(self) -> &'static str {
        match self {
            Self::WinUsb => "winusb",
            Self::Libusb => "libusb",
            Self::Wch => "wch",
            Self::Xtw5 => "xtw5",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::WinUsb | Self::Xtw5 => crate::usb_stack_label(),
            Self::Libusb => "libusb",
            Self::Wch => "WCH 驱动",
        }
    }

    pub const fn combo_label(self) -> &'static str {
        match self {
            Self::WinUsb => {
                if cfg!(windows) {
                    "CH341A (WinUSB)"
                } else if cfg!(target_os = "linux") {
                    "CH341A (usbfs)"
                } else if cfg!(target_os = "macos") {
                    "CH341A (IOKit)"
                } else {
                    "CH341A (USB)"
                }
            }
            Self::Libusb => "CH341A (libusb)",
            Self::Wch => "CH341A (WCH 驱动)",
            Self::Xtw5 => {
                if cfg!(windows) {
                    "XTW-5 (WinUSB)"
                } else if cfg!(target_os = "linux") {
                    "XTW-5 (usbfs)"
                } else if cfg!(target_os = "macos") {
                    "XTW-5 (IOKit)"
                } else {
                    "XTW-5 (USB)"
                }
            }
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        match id.to_ascii_lowercase().as_str() {
            "winusb" | "win-usb" => Some(Self::WinUsb),
            "libusb" => Some(Self::Libusb),
            "wch" | "ch341dll" | "wchdll" => Some(Self::Wch),
            "xtw5" | "xtw-5" => Some(Self::Xtw5),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DeviceEntry {
    pub index: usize,
    pub id: String,
    pub name: String,
    pub detail: String,
}

fn profile_or_err(profile_id: &str) -> Result<&'static ProgrammerProfile> {
    profile_by_id(profile_id)
        .ok_or_else(|| Error::InvalidArgument(format!("unknown programmer profile {profile_id}")))
}

pub fn list_devices() -> Result<Vec<DeviceEntry>> {
    list_devices_with(DriverBackend::WinUsb)
}

#[cfg(not(windows))]
fn unsupported_backend(backend: DriverBackend) -> Error {
    Error::Unsupported(format!(
        "{} backend is only available on Windows",
        backend.id()
    ))
}

pub fn list_devices_with(backend: DriverBackend) -> Result<Vec<DeviceEntry>> {
    match backend {
        DriverBackend::WinUsb => winusb::list_devices(),
        #[cfg(windows)]
        DriverBackend::Libusb => libusb::list_devices(),
        #[cfg(not(windows))]
        DriverBackend::Libusb => Err(unsupported_backend(backend)),
        #[cfg(windows)]
        DriverBackend::Wch => wch::list_devices(),
        #[cfg(not(windows))]
        DriverBackend::Wch => Err(unsupported_backend(backend)),
        DriverBackend::Xtw5 => crate::xtw5::list_devices(),
    }
}

pub fn open(index: Option<usize>, profile_id: &str) -> Result<Box<dyn Programmer>> {
    open_with(DriverBackend::WinUsb, index, profile_id)
}

pub fn open_with(
    backend: DriverBackend,
    index: Option<usize>,
    profile_id: &str,
) -> Result<Box<dyn Programmer>> {
    if backend == DriverBackend::Xtw5 {
        return crate::xtw5::open(index);
    }
    let profile = profile_or_err(profile_id)?;
    match backend {
        DriverBackend::WinUsb => Ok(Box::new(core::ProtocolCore::new(winusb::open_link(
            index, profile,
        )?))),
        #[cfg(windows)]
        DriverBackend::Libusb => Ok(Box::new(core::ProtocolCore::new(libusb::open_link(
            index, profile,
        )?))),
        #[cfg(not(windows))]
        DriverBackend::Libusb => Err(unsupported_backend(backend)),
        #[cfg(windows)]
        DriverBackend::Wch => Ok(Box::new(core::ProtocolCore::new(wch::open_link(
            index, profile,
        )?))),
        #[cfg(not(windows))]
        DriverBackend::Wch => Err(unsupported_backend(backend)),
        DriverBackend::Xtw5 => unreachable!(),
    }
}
