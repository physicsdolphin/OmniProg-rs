//! USB transports.
//!
//! SPDX-License-Identifier: GPL-3.0-or-later
//! CH341A wire encoding is based on the protocol knowledge in IMSProg's
//! `ch341a_spi.c` (GPL, derived from flashrom).

pub mod ch341a;
#[cfg(windows)]
pub mod ch347;
pub mod diag;
#[cfg(windows)]
pub mod ezp2025;
mod iap;
#[cfg(windows)]
mod libusb0;
#[cfg(windows)]
pub mod minproi;
pub mod profiles;
#[cfg(windows)]
pub mod xtw100;
#[cfg(windows)]
pub mod xtw3;
pub mod xtw5;
#[cfg(windows)]
mod yaojie;

pub use ch341a::{
    DeviceEntry, DriverBackend, list_devices, list_devices_with, open, open_device_with, open_with,
};
pub use diag::{
    NodeAccess, UsbDeviceDiagnostic, UsbInterfaceDiagnostic, UsbOpenProblem, device_hints,
    inspect_usb_devices,
};
pub use profiles::{
    CH341A_PROFILES, CH347_PROFILES, EZP2025_PROFILES, MINPROI_PROFILES, XTW3_PROFILES,
    XTW5_PROFILES, XTW100_PROFILES, profile_by_id, profiles_for_backend,
    resolve_profile_for_backend,
};
pub use xtw5::{
    FirmwareFlashPhase, FirmwareFlashProgress, Xtw5Probe, flash_firmware_file, probe_readonly,
};

/// Name of the native USB stack used by the `nusb` backend on this platform.
pub const fn usb_stack_label() -> &'static str {
    if cfg!(windows) {
        "WinUSB"
    } else if cfg!(target_os = "linux") {
        "usbfs"
    } else if cfg!(target_os = "macos") {
        "IOKit"
    } else {
        "USB"
    }
}
