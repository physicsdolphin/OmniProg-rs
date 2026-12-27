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
    Xtw100,
    MinproI,
    Ch347,
    Xtw3,
    Ezp2025,
}

impl DriverBackend {
    pub const ALL: [Self; 9] = [
        Self::WinUsb,
        Self::Libusb,
        Self::Wch,
        Self::Xtw5,
        Self::Xtw100,
        Self::MinproI,
        Self::Ch347,
        Self::Xtw3,
        Self::Ezp2025,
    ];

    pub const fn id(self) -> &'static str {
        match self {
            Self::WinUsb => "winusb",
            Self::Libusb => "libusb",
            Self::Wch => "wch",
            Self::Xtw5 => "xtw5",
            Self::Xtw100 => "xtw100",
            Self::MinproI => "minproi",
            Self::Ch347 => "ch347",
            Self::Xtw3 => "xtw3",
            Self::Ezp2025 => "ezp2025",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::WinUsb | Self::Xtw5 => crate::usb_stack_label(),
            Self::Libusb => "libusb",
            Self::Wch => "WCH 驱动",
            Self::Xtw100 | Self::MinproI => "libusb",
            Self::Ch347 => "WCH 驱动",
            Self::Xtw3 => "USB 大容量存储",
            Self::Ezp2025 => "HID",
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
            Self::Xtw100 => "XTW100 (libusb-win32)",
            Self::MinproI => "Minpro-I (libusb-win32)",
            Self::Ch347 => "CH347 (WCH 驱动)",
            Self::Xtw3 => "XTW-3 (U盘模式)",
            Self::Ezp2025 => "EZP2025 (HID)",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        match id.to_ascii_lowercase().as_str() {
            "winusb" | "win-usb" => Some(Self::WinUsb),
            "libusb" => Some(Self::Libusb),
            "wch" | "ch341dll" | "wchdll" => Some(Self::Wch),
            "xtw5" | "xtw-5" => Some(Self::Xtw5),
            "xtw100" | "xtw-100" | "xtw100pro" | "xtwpro" => Some(Self::Xtw100),
            "minproi" | "minpro-i" | "minpro_i" | "minpro" => Some(Self::MinproI),
            "ch347" | "ch347t" | "ch347f" | "ch347-wch" => Some(Self::Ch347),
            "xtw3" | "xtw-3" | "ch32v_msc" => Some(Self::Xtw3),
            "ezp2025" | "ezp-2025" | "ezp" => Some(Self::Ezp2025),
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
        #[cfg(windows)]
        DriverBackend::Xtw100 => crate::xtw100::list_devices(),
        #[cfg(windows)]
        DriverBackend::MinproI => crate::minproi::list_devices(),
        #[cfg(windows)]
        DriverBackend::Ch347 => crate::ch347::list_devices(),
        #[cfg(windows)]
        DriverBackend::Xtw3 => crate::xtw3::list_devices(),
        #[cfg(windows)]
        DriverBackend::Ezp2025 => crate::ezp2025::list_devices(),
        #[cfg(not(windows))]
        DriverBackend::Xtw100
        | DriverBackend::MinproI
        | DriverBackend::Ch347
        | DriverBackend::Xtw3
        | DriverBackend::Ezp2025 => Err(unsupported_backend(backend)),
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
    #[cfg(windows)]
    {
        if backend == DriverBackend::Xtw100 {
            return crate::xtw100::open(index);
        }
        if backend == DriverBackend::MinproI {
            return crate::minproi::open(index);
        }
        if backend == DriverBackend::Ch347 {
            return crate::ch347::open(index);
        }
        if backend == DriverBackend::Xtw3 {
            return crate::xtw3::open(index);
        }
        if backend == DriverBackend::Ezp2025 {
            return crate::ezp2025::open(index);
        }
    }
    #[cfg(not(windows))]
    if matches!(
        backend,
        DriverBackend::Xtw100
            | DriverBackend::MinproI
            | DriverBackend::Ch347
            | DriverBackend::Xtw3
            | DriverBackend::Ezp2025
    ) {
        return Err(unsupported_backend(backend));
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
        DriverBackend::Xtw5
        | DriverBackend::Xtw100
        | DriverBackend::MinproI
        | DriverBackend::Ch347
        | DriverBackend::Xtw3
        | DriverBackend::Ezp2025 => unreachable!(),
    }
}

/// Open a device by its stable [`DeviceEntry::id`] when available, falling
/// back to the numeric index. Path-based transports open directly from the
/// recorded identity so two identical programmers can stay open in separate
/// tabs; the remaining backends resolve the id against a fresh enumeration.
pub fn open_device_with(
    backend: DriverBackend,
    device_id: Option<&str>,
    index: Option<usize>,
    profile_id: &str,
) -> Result<Box<dyn Programmer>> {
    let Some(device_id) = device_id else {
        return open_with(backend, index, profile_id);
    };
    #[cfg(windows)]
    match backend {
        DriverBackend::Ezp2025 => return crate::ezp2025::open_by_id(device_id),
        DriverBackend::Ch347 => return crate::ch347::open_by_id(device_id),
        DriverBackend::Xtw3 => return crate::xtw3::open_by_id(device_id),
        DriverBackend::Wch => {
            let profile = profile_or_err(profile_id)?;
            return Ok(Box::new(core::ProtocolCore::new(wch::open_link_by_id(
                device_id, profile,
            )?)));
        }
        _ => {}
    }
    #[cfg(not(windows))]
    match backend {
        DriverBackend::Ezp2025
        | DriverBackend::Ch347
        | DriverBackend::Xtw3
        | DriverBackend::Wch
        | DriverBackend::Libusb
        | DriverBackend::Xtw100
        | DriverBackend::MinproI => return Err(unsupported_backend(backend)),
        _ => {}
    }
    let devices = list_devices_with(backend)?;
    let entry = devices
        .into_iter()
        .find(|entry| entry.id == device_id)
        .ok_or_else(|| {
            Error::DeviceNotFound(format!(
                "设备 {device_id} 已不在线（{}）",
                backend.combo_label()
            ))
        })?;
    open_with(backend, Some(entry.index), profile_id)
}
