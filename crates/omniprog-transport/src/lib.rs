//! USB transports.
//!
//! SPDX-License-Identifier: GPL-3.0-or-later
//! CH341A wire encoding is based on the protocol knowledge in IMSProg's
//! `ch341a_spi.c` (GPL, derived from flashrom).

pub mod ch341a;
pub mod ch347;
pub mod ezp2025;
mod iap;
mod libusb0;
pub mod minproi;
pub mod profiles;
pub mod xtw100;
pub mod xtw3;
pub mod xtw5;
mod yaojie;

pub use ch341a::{
    DeviceEntry, DriverBackend, list_devices, list_devices_with, open, open_device_with, open_with,
};
pub use profiles::{
    CH341A_PROFILES, CH347_PROFILES, EZP2025_PROFILES, MINPROI_PROFILES, XTW3_PROFILES,
    XTW5_PROFILES, XTW100_PROFILES, profile_by_id, profiles_for_backend,
    resolve_profile_for_backend,
};
pub use xtw5::{FirmwareFlashPhase, FirmwareFlashProgress, flash_firmware_file};
