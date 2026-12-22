// SPDX-License-Identifier: GPL-3.0-or-later
//! JESD216 Serial Flash Discoverable Parameters parser.
//!
//! Parses the SFDP header, parameter headers, and the fields of the Basic
//! Flash Parameter Table needed for geometry: density, address width, page
//! size and erase types. Sector-map tables are recorded as headers but not
//! interpreted yet; the smallest erase type forms a uniform erase map.

use crate::error::{Error, Result};
use crate::model::{ChipGeometry, ChipSpec, EraseMap, EraseOp, FourByteStyle, NorAddressing};
use serde::{Deserialize, Serialize};

pub const BFPT_ID: u16 = 0xFF00;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SfdpParamHeader {
    pub id: u16,
    pub minor: u8,
    pub major: u8,
    pub length_dwords: u8,
    pub pointer: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sfdp {
    pub major: u8,
    pub minor: u8,
    pub params: Vec<SfdpParamHeader>,
    pub density_bytes: Option<u64>,
    pub address_bytes: Option<u8>,
    pub page_size: u32,
    pub erase_ops: Vec<EraseOp>,
    pub has_sector_map: bool,
}

fn le_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let b = bytes.get(offset..offset + 4)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

impl Sfdp {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 8 || &bytes[0..4] != b"SFDP" {
            return Err(Error::Protocol("SFDP signature not present".into()));
        }
        let minor = bytes[4];
        let major = bytes[5];
        let header_count = usize::from(bytes[6]) + 1;
        if 8 + header_count * 8 > bytes.len() {
            return Err(Error::Protocol(format!(
                "SFDP header count {header_count} exceeds read buffer"
            )));
        }
        let mut params = Vec::with_capacity(header_count);
        for i in 0..header_count {
            let base = 8 + i * 8;
            let h = &bytes[base..base + 8];
            params.push(SfdpParamHeader {
                id: (u16::from(h[7]) << 8) | u16::from(h[0]),
                minor: h[1],
                major: h[2],
                length_dwords: h[3],
                pointer: u32::from_le_bytes([h[4], h[5], h[6], 0]),
            });
        }
        let has_sector_map = params.iter().any(|p| p.id == 0xFF81);
        let bfpt = params
            .iter()
            .find(|p| p.id == BFPT_ID)
            .ok_or_else(|| Error::Protocol("SFDP basic parameter table missing".into()))?;
        let table_len = usize::from(bfpt.length_dwords) * 4;
        let start = bfpt.pointer as usize;
        let end = start
            .checked_add(table_len)
            .ok_or_else(|| Error::Protocol("SFDP table pointer overflow".into()))?;
        let table = bytes
            .get(start..end)
            .ok_or_else(|| Error::Protocol("SFDP basic table is outside read buffer".into()))?;
        let dword = |n: usize| -> u32 {
            // BFPT DWORD numbers are 1-based.
            le_u32(table, (n - 1) * 4).unwrap_or(0)
        };

        let d1 = dword(1);
        let d2 = dword(2);
        let density_bytes = if d2 & 0x8000_0000 == 0 {
            let bits = u64::from(d2) + 1;
            Some(bits / 8).filter(|v| *v != 0)
        } else {
            let exponent = d2 & 0x7FFF_FFFF;
            if (3..32).contains(&exponent) {
                Some(1u64 << (exponent - 3))
            } else {
                None
            }
        };
        let address_bytes = match (d1 >> 17) & 0b11 {
            0b00 => Some(3),
            0b01 => None, // 3 or 4: database/config decides
            0b10 => Some(4),
            _ => None,
        };
        let page_size = {
            let d11 = dword(11);
            let exp = (d11 >> 4) & 0xF;
            if (7..=14).contains(&exp) {
                1u32 << exp
            } else {
                256
            }
        };

        let mut erase_ops: Vec<EraseOp> = Vec::new();
        for d in [dword(8), dword(9)] {
            for half in [d & 0xFFFF, d >> 16] {
                let size_exp = half & 0xFF;
                let opcode = ((half >> 8) & 0xFF) as u8;
                if size_exp != 0 && size_exp < 32 && opcode != 0 && opcode != 0xFF {
                    let size = 1u64 << size_exp;
                    if !erase_ops
                        .iter()
                        .any(|e| e.size == size && e.opcode == opcode)
                    {
                        erase_ops.push(EraseOp { size, opcode });
                    }
                }
            }
        }
        erase_ops.sort_by_key(|e| (e.size, e.opcode));

        Ok(Self {
            major,
            minor,
            params,
            density_bytes,
            address_bytes,
            page_size,
            erase_ops,
            has_sector_map,
        })
    }

    /// Combine SFDP facts with a database record, refusing contradictions that
    /// would make writes unsafe.
    pub fn apply_to_chip(&self, chip: &ChipSpec) -> Result<ChipSpec> {
        let ChipGeometry::SpiNor {
            page_size,
            addressing,
            erase_map,
            erase_ops,
            chip_erase,
        } = &chip.geometry
        else {
            return Err(Error::Unsupported(
                "SFDP can only refine SPI NOR chips".into(),
            ));
        };
        if let Some(density) = self.density_bytes
            && chip.size_bytes != 0
            && chip.size_bytes != density
        {
            return Err(Error::ChipMismatch(format!(
                "SFDP density 0x{density:x} differs from database size 0x{:x} for {}",
                chip.size_bytes, chip.name
            )));
        }
        let size = chip.size_bytes;
        let mut out = chip.clone();

        let new_page_size = if self.page_size.is_power_of_two()
            && (16..=4096).contains(&self.page_size)
            && u64::from(self.page_size) <= size
        {
            self.page_size
        } else {
            *page_size
        };

        let mut new_addressing = *addressing;
        if self.address_bytes == Some(4) && !addressing.is_four_byte() {
            new_addressing = NorAddressing::FourByte(FourByteStyle::Standard);
        }

        let mut new_ops = erase_ops.clone();
        if !self.erase_ops.is_empty() {
            let usable: Vec<EraseOp> = self
                .erase_ops
                .iter()
                .copied()
                .filter(|op| {
                    op.size != 0
                        && op.size <= size
                        && size.is_multiple_of(op.size)
                        && op.opcode != 0
                        && op.opcode != 0xFF
                })
                .collect();
            if !usable.is_empty() {
                new_ops = usable;
            }
        }
        let min = new_ops.iter().map(|op| op.size).min();
        let (new_map, new_ops) = if let Some(min) = min {
            if size.is_multiple_of(min) {
                (EraseMap::uniform(size, min)?, new_ops)
            } else {
                (erase_map.clone(), new_ops)
            }
        } else {
            (erase_map.clone(), new_ops)
        };

        out.geometry = ChipGeometry::SpiNor {
            page_size: new_page_size,
            addressing: new_addressing,
            erase_map: new_map,
            erase_ops: new_ops,
            chip_erase: *chip_erase,
        };
        out.writable = !matches!(out.geometry, ChipGeometry::SpiNor { ref erase_ops, .. } if erase_ops.is_empty());
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_sfdp(dword1: u32, dword2: u32, d8: u32, d9: u32, d11: u32) -> Vec<u8> {
        let mut buf = vec![0u8; 256];
        buf[0..4].copy_from_slice(b"SFDP");
        buf[4] = 6; // minor
        buf[5] = 1; // major
        buf[6] = 1; // 2 parameter headers
        // Basic table at 0x40.
        let h = &mut buf[8..16];
        h[0] = 0x00;
        h[1] = 6;
        h[2] = 1;
        h[3] = 16;
        h[4] = 0x40;
        h[7] = 0xFF;
        // A sector map header at 0x80.
        let h2 = &mut buf[16..24];
        h2[0] = 0x81;
        h2[1] = 0;
        h2[2] = 1;
        h2[3] = 2;
        h2[4] = 0x80;
        h2[7] = 0xFF;
        let t = &mut buf[0x40..];
        t[0..4].copy_from_slice(&dword1.to_le_bytes());
        t[4..8].copy_from_slice(&dword2.to_le_bytes());
        t[28..32].copy_from_slice(&d8.to_le_bytes());
        t[32..36].copy_from_slice(&d9.to_le_bytes());
        t[40..44].copy_from_slice(&d11.to_le_bytes());
        buf
    }

    #[test]
    fn parses_basic_fields() {
        // 64 Mbit = 8 MiB: dword2 + 1 = 64 Mi bits.
        let d2 = 64 * 1024 * 1024 - 1;
        let d1 = 2 << 17;
        // erase slots: 4K/0x20, 32K/0x52, 64K/0xD8
        let d8 = ((0x0Cu32) | (0x20 << 8)) | (((0x0Fu32) | (0x52 << 8)) << 16);
        let d9 = (0x10u32) | (0xD8 << 8);
        let d11 = 8u32 << 4; // 256 byte page
        let buf = make_sfdp(d1, d2, d8, d9, d11);
        let sfdp = Sfdp::parse(&buf).unwrap();
        assert_eq!(sfdp.density_bytes, Some(8 * 1024 * 1024));
        assert_eq!(sfdp.address_bytes, Some(4));
        assert_eq!(sfdp.page_size, 256);
        assert_eq!(
            sfdp.erase_ops,
            vec![
                EraseOp {
                    size: 4096,
                    opcode: 0x20
                },
                EraseOp {
                    size: 32768,
                    opcode: 0x52
                },
                EraseOp {
                    size: 65536,
                    opcode: 0xD8
                }
            ]
        );
        assert!(sfdp.has_sector_map);
    }

    #[test]
    fn exponent_density() {
        // 2^27 bytes = 128 MiB -> exponent = 27 + 3 = 30, bit31 set.
        let d2 = 0x8000_0000 | 30;
        let buf = make_sfdp(0, d2, 0, 0, 0);
        let sfdp = Sfdp::parse(&buf).unwrap();
        assert_eq!(sfdp.density_bytes, Some(128 * 1024 * 1024));
        assert_eq!(sfdp.page_size, 256);
    }

    #[test]
    fn rejects_bad_signature() {
        let mut buf = make_sfdp(0, 0, 0, 0, 0);
        buf[0] = b'X';
        assert!(Sfdp::parse(&buf).is_err());
    }
}
