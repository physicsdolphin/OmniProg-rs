// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared USB identity helpers for Yaojie libusb-win32 programmers.
//!
//! XTW100 and Minpro-I both enumerate as `1fc8:300b` with the same
//! manufacturer/product strings and the same libusb-win32 driver INF. They
//! differ in their bulk endpoint layout, which lets the host pick the right
//! protocol without relying on the Windows driver name.

use crate::libusb0::{UsbDeviceMatch, interface_endpoint_addresses};

pub(crate) const VID_YAOJIE: u16 = 0x1FC8;
pub(crate) const PID_YAOJIE: u16 = 0x300B;

/// Multi-byte command packet byte order. The reference host selects this
/// from the IN endpoint: `0x82` (`WinUSBComm`) swaps every multi-byte field
/// to big-endian, while `0x81` (`WinUSB1`) leaves the x86 native
/// little-endian values untouched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ByteOrder {
    Big,
    Little,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Layout {
    /// Command OUT 0x04, data OUT 0x05, response/data IN 0x85.
    Xtw100,
    /// Command OUT, data OUT, response/data IN (Minpro-I CH552G).
    MinproI {
        cmd_out: u8,
        data_out: u8,
        in_ep: u8,
        byte_order: ByteOrder,
    },
    Unknown,
}

/// Classify one of the two known Yaojie device layouts from its endpoint
/// address set.
pub(crate) fn classify_endpoints(endpoints: &[u8]) -> Layout {
    if endpoints.len() != 3 {
        return Layout::Unknown;
    }
    let mut sorted = [endpoints[0], endpoints[1], endpoints[2]];
    sorted.sort_unstable();
    match sorted {
        [0x04, 0x05, 0x85] => Layout::Xtw100,
        // Descriptor order in the Minpro-I WinUSBComm build: IN 0x82,
        // data OUT 0x01, command OUT 0x02. MinproI.exe byte-swaps command
        // fields when the IN endpoint is 130 (0x82).
        [0x01, 0x02, 0x82] => Layout::MinproI {
            cmd_out: 0x02,
            data_out: 0x01,
            in_ep: 0x82,
            byte_order: ByteOrder::Big,
        },
        // The "WinUSB1" variant in MinproI.exe swaps command/data endpoints
        // and uses IN 0x81; that branch does not byte-swap command fields.
        [0x01, 0x02, 0x81] => Layout::MinproI {
            cmd_out: 0x01,
            data_out: 0x02,
            in_ep: 0x81,
            byte_order: ByteOrder::Little,
        },
        _ => Layout::Unknown,
    }
}

/// Classify an enumerated `1fc8:300b` device from libusb-win32's cached
/// configuration descriptor.
pub(crate) fn layout_of(matched: &UsbDeviceMatch) -> Layout {
    interface_endpoint_addresses(matched)
        .map(|endpoints| classify_endpoints(&endpoints))
        .unwrap_or(Layout::Unknown)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_the_two_yaojie_layouts() {
        assert_eq!(classify_endpoints(&[0x85, 0x05, 0x04]), Layout::Xtw100);
        assert_eq!(
            classify_endpoints(&[0x82, 0x02, 0x01]),
            Layout::MinproI {
                cmd_out: 0x02,
                data_out: 0x01,
                in_ep: 0x82,
                byte_order: ByteOrder::Big,
            }
        );
        assert_eq!(
            classify_endpoints(&[0x81, 0x01, 0x02]),
            Layout::MinproI {
                cmd_out: 0x01,
                data_out: 0x02,
                in_ep: 0x81,
                byte_order: ByteOrder::Little,
            }
        );
        assert_eq!(classify_endpoints(&[0x82, 0x01]), Layout::Unknown);
    }
}
