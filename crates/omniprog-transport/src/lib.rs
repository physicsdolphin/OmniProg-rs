//! USB transports.
//!
//! SPDX-License-Identifier: GPL-3.0-or-later
//! CH341A wire encoding is based on the protocol knowledge in IMSProg's
//! `ch341a_spi.c` (GPL, derived from flashrom).

pub mod ch341a;
pub mod profiles;
pub mod xtw5;

pub use ch341a::{DeviceEntry, DriverBackend, list_devices, list_devices_with, open, open_with};
pub use profiles::{CH341A_PROFILES, XTW5_PROFILES, profile_by_id};
pub use xtw5::{FirmwareFlashPhase, FirmwareFlashProgress, flash_firmware_file};
