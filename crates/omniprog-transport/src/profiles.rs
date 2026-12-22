// SPDX-License-Identifier: GPL-3.0-or-later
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

pub fn profile_by_id(id: &str) -> Option<&'static ProgrammerProfile> {
    CH341A_PROFILES.iter().find(|p| p.id == id)
}
