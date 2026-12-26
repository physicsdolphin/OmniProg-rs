// SPDX-License-Identifier: GPL-3.0-or-later
use crate::ch341a::DriverBackend;
use omniprog_core::bus::{ProgrammerCapabilities, ProgrammerProfile};
use omniprog_core::model::Voltage;

const CH341A_3V3: &[Voltage] = &[Voltage::V3_3];
const CH341A_5V: &[Voltage] = &[Voltage::V5_0];
const CH341A_EXTERNAL_1V8: &[Voltage] = &[Voltage::V3_3, Voltage::V1_8];

/// Board profiles are wiring/voltage declarations, not software voltage
/// switches. CH341A boards need a jumper, rework or an external adapter to
/// change VCC.
pub const CH341A_PROFILES: &[ProgrammerProfile] = &[
    ProgrammerProfile {
        id: "ch341a_3v3",
        name: "CH341A / CH341B (3.3 V configuration)",
        detail: "CH341A/CH341B board whose controller VCC and target socket VCC/IO are at 3.3 V (verified 3.3 V wiring or LDO mod).",
        capabilities: ProgrammerCapabilities::CH341A,
        voltages: CH341A_3V3,
        note: "Measure socket pin 8 (VCC) and idle CS/SCK/SI against GND: all must be about 3.3 V. Some boards supply 3.3 V on socket VCC while CH341A IO remains 5 V.",
    },
    ProgrammerProfile {
        id: "ch341a_5v",
        name: "CH341A / CH341B (5 V configuration)",
        detail: "CH341A/CH341B board running controller VCC and target socket VCC/IO at 5 V (typical unmodified black board or 5 V jumper).",
        capabilities: ProgrammerCapabilities::CH341A,
        voltages: CH341A_5V,
        note: "5 V VCC and IO can damage 3.3 V/1.8 V parts. Measure socket pin 8 (VCC) and idle signal lines before connecting a chip.",
    },
    ProgrammerProfile {
        id: "ch341a_1v8_adapter",
        name: "CH341A with 1.8 V adapter / level shifter",
        detail: "3.3 V programmer with an external 1.8 V level-shifting adapter for target VCC and signals.",
        capabilities: ProgrammerCapabilities::CH341A,
        voltages: CH341A_EXTERNAL_1V8,
        note: "The adapter must level-shift CS/SCK/SI/SO as well as VCC. A 1.8 V chip on a plain 3.3 V socket is not safe.",
    },
];

const XTW5_VOLTAGES: &[Voltage] = &[Voltage::V3_3, Voltage::V5_0, Voltage::V1_8];

/// XTW-5 is an ARM-based high-level programmer: chip timing, voltage code and
/// read/write/erase execute inside the programmer firmware. The profile only
/// identifies the board in the UI and carries its capability declaration.
pub const XTW5_PROFILES: &[ProgrammerProfile] = &[ProgrammerProfile {
    id: "xtw5",
    name: "XTW-5 (WinUSB high-level)",
    detail: "Yaojie XTW-5 ARM programmer over WinUSB with firmware-side chip timing and read/write/erase.",
    capabilities: ProgrammerCapabilities::XTW5,
    voltages: XTW5_VOLTAGES,
    note: "The XTW-5 configures timing and voltage code from the selected chip metadata; 1.8 V parts still require a 1.8 V adapter/socket.",
}];

/// XTW100/XTW100PRO: 2014 Yaojie programmer whose STM32F103 firmware runs
/// the 25-series SPI and 24-series I2C protocols itself. The protocol has no
/// voltage control, so the profile only records the board's fixed socket
/// supply.
pub const XTW100_PROFILES: &[ProgrammerProfile] = &[ProgrammerProfile {
    id: "xtw100",
    name: "XTW100 / XTW100PRO (libusb-win32 high-level)",
    detail: "Yaojie XTW100 STM32F103 programmer over libusb-win32 with firmware-side 25/24-series timing and read/write/erase.",
    capabilities: ProgrammerCapabilities::XTW100,
    voltages: CH341A_3V3,
    note: "The XTW100 protocol has no voltage selection. Measure socket VCC before connecting a chip; 1.8 V parts need a separate adapter.",
}];

/// Minpro-I: Yaojie's low-cost CH552G programmer. It shares the XTW100
/// `1fc8:300b` USB identity and libusb-win32 driver but uses its own endpoint
/// layout and big-endian command packets. The protocol has no voltage
/// selection, so the profile records the fixed socket supply.
pub const MINPROI_PROFILES: &[ProgrammerProfile] = &[ProgrammerProfile {
    id: "minproi",
    name: "Minpro-I (libusb-win32 high-level)",
    detail: "Yaojie Minpro-I CH552G programmer over libusb-win32 with firmware-side 25/24-series timing and read/write/erase.",
    capabilities: ProgrammerCapabilities::MINPROI,
    voltages: CH341A_3V3,
    note: "The Minpro-I protocol has no voltage selection. Measure socket VCC before connecting a chip; 1.8 V parts need a separate adapter.",
}];

/// EZP2025: Yaojie's HID vendor-defined programmer with an on-device
/// high-level engine for 25/24/93/95-series memory chips. The protocol has no
/// software voltage switch; 1.8 V parts require the physical 1.8 V adapter.
pub const EZP2025_PROFILES: &[ProgrammerProfile] = &[
    ProgrammerProfile {
        id: "ezp2025_3v3",
        name: "EZP2025 (3.3 V configuration)",
        detail: "Yaojie EZP2025 HID programmer (VID c251:PID 1c01) with firmware-side 25/24/93/95-series timing and a 3.3 V socket configuration.",
        capabilities: ProgrammerCapabilities::EZP2025,
        voltages: CH341A_3V3,
        note: "The EZP2025 uses the in-box HidUsb driver and has no software voltage selection. For 1.8 V parts select the EZP2025 1.8 V adapter profile and install the adapter.",
    },
    ProgrammerProfile {
        id: "ezp2025_1v8_adapter",
        name: "EZP2025 with 1.8 V adapter",
        detail: "Yaojie EZP2025 HID programmer with the physical 1.8 V adapter/level shifter fitted for 1.8 V target chips.",
        capabilities: ProgrammerCapabilities::EZP2025,
        voltages: CH341A_EXTERNAL_1V8,
        note: "The EZP2025 1.8 V adapter is required for 1.8 V chips; a plain 3.3 V socket can damage them. The protocol has no software voltage switch.",
    },
];

/// CH347T/CH347F exposes raw SPI/I2C transfers through the WCH CH341WDM
/// kernel driver. Target voltage is selected by the board (jumper/adapter),
/// not by this protocol, so the profiles mirror the CH341A declarations.
pub const CH347_PROFILES: &[ProgrammerProfile] = &[
    ProgrammerProfile {
        id: "ch347_3v3",
        name: "CH347T / CH347F (3.3 V configuration)",
        detail: "WCH CH347 USB2.0 High-Speed SPI/I2C programmer over the WCH CH341WDM driver with a 3.3 V target socket.",
        capabilities: ProgrammerCapabilities::CH347,
        voltages: CH341A_3V3,
        note: "Measure socket VCC before connecting a chip. CH347 IO is 3.3 V in this configuration; 1.8 V parts need an adapter or board voltage selection.",
    },
    ProgrammerProfile {
        id: "ch347_1v8_adapter",
        name: "CH347T / CH347F with 1.8 V adapter / level shifter",
        detail: "CH347 programmer with target VCC and signals shifted to 1.8 V through an external adapter or board voltage selection.",
        capabilities: ProgrammerCapabilities::CH347,
        voltages: CH341A_EXTERNAL_1V8,
        note: "The adapter must level-shift CS/SCK/SI/SO as well as VCC. A 1.8 V chip on a plain 3.3 V socket is not safe.",
    },
];

const XTW3_VOLTAGES: &[Voltage] = &[Voltage::V3_3, Voltage::V5_0, Voltage::V1_8];

/// XTW-3 enumerates as a small USB mass-storage volume and executes chip
/// protocols in its CH32V firmware. The voltage code is sent per chip from
/// the selected chip metadata.
pub const XTW3_PROFILES: &[ProgrammerProfile] = &[ProgrammerProfile {
    id: "xtw3",
    name: "XTW-3 (USB mass-storage high-level)",
    detail: "XTW-3 CH32V programmer over its USB mass-storage mailbox protocol with firmware-side block read/write/erase.",
    capabilities: ProgrammerCapabilities::XTW3,
    voltages: XTW3_VOLTAGES,
    note: "The XTW-3 sends the chip metadata voltage code to the device. Confirm the board/socket supports the selected chip voltage and close the vendor app before connecting.",
}];

pub fn profile_by_id(id: &str) -> Option<&'static ProgrammerProfile> {
    CH341A_PROFILES
        .iter()
        .chain(XTW5_PROFILES)
        .chain(XTW100_PROFILES)
        .chain(MINPROI_PROFILES)
        .chain(EZP2025_PROFILES)
        .chain(CH347_PROFILES)
        .chain(XTW3_PROFILES)
        .find(|p| p.id == id)
}

/// Board-profile families owned by each driver backend. Keeping this mapping
/// next to the profile declarations makes multi-device probing generic: every
/// backend resolves and validates its board profile from the same source.
pub fn profiles_for_backend(backend: DriverBackend) -> &'static [ProgrammerProfile] {
    match backend {
        DriverBackend::WinUsb | DriverBackend::Libusb | DriverBackend::Wch => CH341A_PROFILES,
        DriverBackend::Xtw5 => XTW5_PROFILES,
        DriverBackend::Xtw100 => XTW100_PROFILES,
        DriverBackend::MinproI => MINPROI_PROFILES,
        DriverBackend::Ch347 => CH347_PROFILES,
        DriverBackend::Xtw3 => XTW3_PROFILES,
        DriverBackend::Ezp2025 => EZP2025_PROFILES,
    }
}

/// Resolve the board profile for a backend during a scan/auto-connect. A
/// compatible profile selected by the user (for example a 1.8 V adapter on
/// CH341A, CH347 or EZP2025) is kept; otherwise the backend's default profile
/// is used so profiles can never leak across incompatible backends.
pub fn resolve_profile_for_backend(backend: DriverBackend, requested: &str) -> &'static str {
    let profiles = profiles_for_backend(backend);
    profiles
        .iter()
        .find(|profile| profile.id == requested)
        .map(|profile| profile.id)
        .unwrap_or_else(|| profiles[0].id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_profile_resolution_keeps_compatible_board_choice() {
        for backend in DriverBackend::ALL {
            let profiles = profiles_for_backend(backend);
            assert!(!profiles.is_empty());
            for profile in profiles {
                assert_eq!(resolve_profile_for_backend(backend, profile.id), profile.id);
            }
            assert_eq!(
                resolve_profile_for_backend(backend, "not-a-profile"),
                profiles[0].id
            );
        }
    }

    #[test]
    fn backend_profile_families_stay_isolated() {
        assert_eq!(
            resolve_profile_for_backend(DriverBackend::Ezp2025, "ezp2025_1v8_adapter"),
            "ezp2025_1v8_adapter"
        );
        assert_eq!(
            resolve_profile_for_backend(DriverBackend::Ezp2025, "ch341a_1v8_adapter"),
            "ezp2025_3v3"
        );
        assert_eq!(
            resolve_profile_for_backend(DriverBackend::Ch347, "ch347_1v8_adapter"),
            "ch347_1v8_adapter"
        );
        assert_eq!(
            resolve_profile_for_backend(DriverBackend::WinUsb, "ch341a_1v8_adapter"),
            "ch341a_1v8_adapter"
        );
        assert_eq!(
            resolve_profile_for_backend(DriverBackend::Xtw5, "ch341a_3v3"),
            "xtw5"
        );
    }
}
