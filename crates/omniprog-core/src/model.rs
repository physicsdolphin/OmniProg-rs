//! Typed chip descriptions.
//!
//! SPDX-License-Identifier: GPL-3.0-or-later
//! The 0x44-byte record layout originates from IMSProg (GPL-3.0-or-later).

use crate::error::{Error, Result};
use crate::range::ByteRange;
use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ChipFamily {
    SpiNor,
    I2cEeprom,
    Microwire,
    SpiEeprom25,
    SpiEeprom95,
    DataFlash45,
    SpiNand,
    SpiEc,
    SpiFram,
    I2cFram,
    I2cSpd,
    Avr,
    Mcu,
    SpiStack,
    SwdArm,
    Unknown(u8),
}

impl ChipFamily {
    pub const fn from_code(code: u8) -> Self {
        match code {
            0 => Self::SpiNor,
            1 => Self::I2cEeprom,
            2 => Self::Microwire,
            3 => Self::SpiEeprom25,
            4 => Self::SpiEeprom95,
            5 => Self::DataFlash45,
            6 => Self::SpiNand,
            7 => Self::SpiEc,
            8 => Self::SpiFram,
            9 => Self::I2cFram,
            10 => Self::I2cSpd,
            11 => Self::Avr,
            12 => Self::Mcu,
            13 => Self::SpiStack,
            14 => Self::SwdArm,
            other => Self::Unknown(other),
        }
    }

    pub const fn code(self) -> u8 {
        match self {
            Self::SpiNor => 0,
            Self::I2cEeprom => 1,
            Self::Microwire => 2,
            Self::SpiEeprom25 => 3,
            Self::SpiEeprom95 => 4,
            Self::DataFlash45 => 5,
            Self::SpiNand => 6,
            Self::SpiEc => 7,
            Self::SpiFram => 8,
            Self::I2cFram => 9,
            Self::I2cSpd => 10,
            Self::Avr => 11,
            Self::Mcu => 12,
            Self::SpiStack => 13,
            Self::SwdArm => 14,
            Self::Unknown(v) => v,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::SpiNor => "SPI NOR",
            Self::I2cEeprom => "I2C EEPROM",
            Self::Microwire => "Microwire EEPROM",
            Self::SpiEeprom25 => "SPI EEPROM 25xx",
            Self::SpiEeprom95 => "SPI EEPROM 95xx",
            Self::DataFlash45 => "DataFlash 45xx",
            Self::SpiNand => "SPI NAND",
            Self::SpiEc => "SPI EC",
            Self::SpiFram => "SPI F-RAM",
            Self::I2cFram => "I2C F-RAM",
            Self::I2cSpd => "I2C SPD",
            Self::Avr => "AVR MCU",
            Self::Mcu => "Vendor MCU",
            Self::SpiStack => "SPI Stack",
            Self::SwdArm => "SWD ARM",
            Self::Unknown(_) => "Unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Voltage {
    V1_2,
    V1_8,
    V2_5,
    V3_3,
    V5_0,
    Unknown,
}

impl Voltage {
    pub const fn from_code(code: u8) -> Self {
        match code {
            0 => Self::V3_3,
            1 => Self::V1_8,
            2 => Self::V5_0,
            3 => Self::V2_5,
            4 => Self::V1_2,
            _ => Self::Unknown,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::V1_2 => "1.2 V",
            Self::V1_8 => "1.8 V",
            Self::V2_5 => "2.5 V",
            Self::V3_3 => "3.3 V",
            Self::V5_0 => "5.0 V",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FourByteStyle {
    /// Enter with 0xB7, exit with 0xE9.
    Standard,
    /// Winbond: same entry/exit, clear 0xC5 on exit.
    Winbond,
    /// Spansion: BRWR 0x17 / BRRD 0x16 with 0x81.
    Spansion,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum NorAddressing {
    ThreeByte,
    FourByte(FourByteStyle),
}

impl NorAddressing {
    pub const fn address_bytes(self) -> usize {
        match self {
            Self::ThreeByte => 3,
            Self::FourByte(_) => 4,
        }
    }

    pub const fn is_four_byte(self) -> bool {
        matches!(self, Self::FourByte(_))
    }
}

/// A concrete erase instruction supported by a chip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EraseOp {
    pub size: u64,
    pub opcode: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EraseUnit {
    pub offset: u64,
    pub len: u64,
}

impl EraseUnit {
    /// Standard SPI NOR erase opcodes for the erase sizes we can validate.
    pub const fn opcode(self) -> Option<u8> {
        match self.len {
            4096 => Some(0x20),
            32768 => Some(0x52),
            65536 => Some(0xD8),
            _ => None,
        }
    }

    pub const fn end(self) -> u64 {
        self.offset + self.len
    }
}

/// A contiguous run of erase units of one size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EraseBand {
    pub start: u64,
    pub unit_size: u64,
    pub count: u64,
}

impl EraseBand {
    pub const fn end(self) -> u64 {
        self.start + self.unit_size * self.count
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EraseMap {
    bands: Vec<EraseBand>,
    total_size: u64,
}

impl EraseMap {
    pub fn uniform(total_size: u64, unit_size: u64) -> Result<Self> {
        if unit_size == 0 || total_size == 0 || !total_size.is_multiple_of(unit_size) {
            return Err(Error::InvalidArgument(format!(
                "invalid uniform erase map: size 0x{total_size:x}, unit 0x{unit_size:x}"
            )));
        }
        Ok(Self {
            bands: vec![EraseBand {
                start: 0,
                unit_size,
                count: total_size / unit_size,
            }],
            total_size,
        })
    }

    pub fn from_bands(bands: Vec<EraseBand>, total_size: u64) -> Result<Self> {
        if total_size == 0 || bands.is_empty() {
            return Err(Error::InvalidArgument(
                "erase map requires a non-empty layout".into(),
            ));
        }
        let mut cursor = 0u64;
        for band in &bands {
            if band.unit_size == 0 || band.count == 0 || band.start != cursor {
                return Err(Error::InvalidArgument(
                    "erase map bands must be contiguous and non-empty".into(),
                ));
            }
            let end = band
                .start
                .checked_add(
                    band.unit_size
                        .checked_mul(band.count)
                        .ok_or_else(|| Error::InvalidArgument("erase map band overflows".into()))?,
                )
                .ok_or_else(|| Error::InvalidArgument("erase map band overflows".into()))?;
            cursor = end;
        }
        if cursor != total_size {
            return Err(Error::InvalidArgument(format!(
                "erase map covers 0x{cursor:x}, chip size is 0x{total_size:x}"
            )));
        }
        Ok(Self { bands, total_size })
    }

    pub fn total_size(&self) -> u64 {
        self.total_size
    }

    pub fn bands(&self) -> &[EraseBand] {
        &self.bands
    }

    pub fn unit_at(&self, offset: u64) -> Option<EraseUnit> {
        if offset >= self.total_size {
            return None;
        }
        for band in &self.bands {
            if offset >= band.start && offset < band.end() {
                let index = (offset - band.start) / band.unit_size;
                return Some(EraseUnit {
                    offset: band.start + index * band.unit_size,
                    len: band.unit_size,
                });
            }
        }
        None
    }

    /// All units intersecting `range`, in address order.
    pub fn units_intersecting(&self, range: ByteRange) -> Vec<EraseUnit> {
        if range.len == 0 {
            return Vec::new();
        }
        let end = range.offset.saturating_add(range.len).min(self.total_size);
        let mut out = Vec::new();
        for band in &self.bands {
            let band_end = band.end();
            let lo = range.offset.max(band.start);
            let hi = end.min(band_end);
            if lo >= hi {
                continue;
            }
            let first = (lo - band.start) / band.unit_size;
            let last = (hi - 1 - band.start) / band.unit_size;
            for index in first..=last {
                out.push(EraseUnit {
                    offset: band.start + index * band.unit_size,
                    len: band.unit_size,
                });
            }
        }
        out
    }

    pub fn is_aligned(&self, range: ByteRange) -> bool {
        if range.len == 0 {
            return true;
        }
        let Some(first) = self.unit_at(range.offset) else {
            return false;
        };
        let end = range.offset + range.len;
        first.offset == range.offset
            && self.unit_at(end - 1).is_some_and(|u| u.end() == end)
            && self
                .units_intersecting(range)
                .iter()
                .all(|u| range.offset <= u.offset && u.end() <= end)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum I2cHighAddress {
    /// Bits above the memory address bytes are not placed in the device address.
    None,
    /// 24LC1025-style: bit 16 goes to device address bit 2 (after shifting).
    C1025,
    /// 24LC515-style: bit 15 goes to device address bit 2.
    C515,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChipGeometry {
    SpiNor {
        page_size: u32,
        addressing: NorAddressing,
        /// Smallest-granularity erase map used for range planning.
        erase_map: EraseMap,
        /// Erase instructions the chip accepts. Larger ops may be used to
        /// coalesce aligned runs of smaller units.
        erase_ops: Vec<EraseOp>,
        /// True when a *whole-chip* chip-erase opcode is safe to offer.
        chip_erase: bool,
    },
    I2cEeprom {
        address_bytes: u8,
        page_size: u32,
        /// Address bits placed into the I2C device address (from the legacy
        /// algorithm high nibble).
        device_address_mask: u8,
        high_address: I2cHighAddress,
    },
    Microwire {
        org_bits: u8,
        address_bits: u8,
    },
    /// 25-series SPI EEPROM (AT250x0, 25AA/25LC, FRAM and flash-like AT25F).
    SpiEeprom25 {
        page_size: u32,
        /// Instruction address bytes (1, 2 or 3).
        address_bytes: u8,
        /// Uses 0x0B/0x0A (with the address-8 bit) for accesses above 255.
        a8_command: bool,
        /// Supports the 0x62 whole-chip erase command (AT25F-style parts).
        chip_erase: bool,
    },
    /// 95-series SPI EEPROM (ST M95xx / BR95xx).
    SpiEeprom95 {
        page_size: u32,
        /// Instruction address bytes (1, 2 or 3).
        address_bytes: u8,
        /// Uses 0x0B/0x0A (with the address-8 bit) for accesses above 255.
        a8_command: bool,
    },
    /// Atmel/Adesto AT45DB DataFlash.
    DataFlash45 {
        /// Full page size including the reserved trailing bytes (264 or 528).
        page_size: u32,
        /// Page-number address bits carried in the DataFlash address field.
        page_address_bits: u8,
        /// Prefer the whole-chip erase sequence instead of 8-page sectors.
        full_erase: bool,
    },
    /// ARM Cortex-M SWD target flash exposed by the XTW-3 SWD ARM mode.
    SwdArm {
        /// Programming/read alignment unit reported for the target flash.
        page_size: u32,
    },
    SpiNand {
        page_size: u32,
        /// Bytes appended to every page, including ECC parity.
        oob_size: u32,
        pages_per_block: u32,
        ecc_bytes: u32,
        /// Writes are only allowed when on-die ECC is available.
        on_die_ecc: bool,
    },
    Unsupported {
        reason: String,
    },
}

impl ChipGeometry {
    pub const fn kind_name(&self) -> &'static str {
        match self {
            Self::SpiNor { .. } => "SPI NOR",
            Self::I2cEeprom { .. } => "I2C EEPROM",
            Self::Microwire { .. } => "Microwire",
            Self::SpiEeprom25 { .. } => "SPI EEPROM 25xx",
            Self::SpiEeprom95 { .. } => "SPI EEPROM 95xx",
            Self::DataFlash45 { .. } => "DataFlash 45xx",
            Self::SwdArm { .. } => "SWD ARM",
            Self::SpiNand { .. } => "SPI NAND",
            Self::Unsupported { .. } => "unsupported",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChipSpec {
    /// Index in the loaded database.
    pub id: usize,
    pub family: ChipFamily,
    pub manufacturer: String,
    pub name: String,
    pub size_bytes: u64,
    pub voltage: Voltage,
    /// Normalized JEDEC ID: [manufacturer, device, capacity].
    pub jedec_id: Option<[u8; 3]>,
    pub raw_algorithm: u8,
    pub speed_factor: u16,
    pub geometry: ChipGeometry,
    pub writable: bool,
    pub source: String,
    /// Additional factual metadata from imported databases (raw attributes).
    #[serde(default)]
    pub metadata: Vec<String>,
}

impl ChipSpec {
    pub fn display_name(&self) -> String {
        format!("{} {}", self.manufacturer, self.name)
    }

    /// Model aliases merged into this entry because they share a JEDEC ID.
    pub fn aliases(&self) -> Vec<&str> {
        self.metadata
            .iter()
            .find_map(|line| line.strip_prefix("同 ID 别名: "))
            .map(|rest| rest.split(" / ").filter(|s| !s.is_empty()).collect())
            .unwrap_or_default()
    }

    pub fn search_matches(&self, query: &str) -> bool {
        if query.trim().is_empty() {
            return true;
        }
        let q = query.to_ascii_lowercase();
        self.name.to_ascii_lowercase().contains(&q)
            || self.manufacturer.to_ascii_lowercase().contains(&q)
            || self.family.label().to_ascii_lowercase().contains(&q)
            || self.voltage.label().to_ascii_lowercase().contains(&q)
            || self.source.to_ascii_lowercase().contains(&q)
            || self
                .metadata
                .iter()
                .any(|line| line.to_ascii_lowercase().contains(&q))
    }

    pub fn erase_map(&self) -> Option<&EraseMap> {
        match &self.geometry {
            ChipGeometry::SpiNor { erase_map, .. } => Some(erase_map),
            _ => None,
        }
    }

    pub fn page_size(&self) -> Option<u32> {
        match &self.geometry {
            ChipGeometry::SpiNor { page_size, .. }
            | ChipGeometry::I2cEeprom { page_size, .. }
            | ChipGeometry::SpiEeprom25 { page_size, .. }
            | ChipGeometry::SpiEeprom95 { page_size, .. }
            | ChipGeometry::DataFlash45 { page_size, .. }
            | ChipGeometry::SwdArm { page_size }
            | ChipGeometry::SpiNand { page_size, .. } => Some(*page_size),
            ChipGeometry::Microwire { org_bits, .. } => Some((*org_bits / 8) as u32),
            ChipGeometry::Unsupported { .. } => None,
        }
    }

    pub fn is_supported(&self) -> bool {
        !matches!(self.geometry, ChipGeometry::Unsupported { .. })
    }

    pub fn is_nand(&self) -> bool {
        matches!(self.geometry, ChipGeometry::SpiNand { .. })
    }

    pub fn nand_geometry(&self) -> Option<NandGeometry> {
        match &self.geometry {
            ChipGeometry::SpiNand {
                page_size,
                oob_size,
                pages_per_block,
                ecc_bytes,
                on_die_ecc,
            } => {
                let page = u64::from(*page_size);
                let ppb = u64::from(*pages_per_block);
                let block_size = page * ppb;
                if page == 0
                    || ppb == 0
                    || block_size == 0
                    || !self.size_bytes.is_multiple_of(block_size)
                {
                    return None;
                }
                Some(NandGeometry {
                    page_size: *page_size,
                    oob_size: *oob_size,
                    pages_per_block: *pages_per_block,
                    block_size,
                    block_count: self.size_bytes / block_size,
                    ecc_bytes: *ecc_bytes,
                    on_die_ecc: *on_die_ecc,
                })
            }
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NandGeometry {
    pub page_size: u32,
    pub oob_size: u32,
    pub pages_per_block: u32,
    pub block_size: u64,
    pub block_count: u64,
    pub ecc_bytes: u32,
    pub on_die_ecc: bool,
}

impl NandGeometry {
    pub fn block_for_offset(&self, offset: u64) -> u64 {
        offset / self.block_size
    }

    pub fn main_size(&self, chips: &ChipSpec) -> u64 {
        chips.size_bytes
    }

    pub fn spare_size(&self, total_main: u64) -> u64 {
        let pages = total_main / u64::from(self.page_size);
        pages * u64::from(self.oob_size)
    }
}

impl fmt::Display for ChipSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {} ({}, {}, {})",
            self.manufacturer,
            self.name,
            self.family.label(),
            self.voltage.label(),
            crate::fmt_size(self.size_bytes)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uniform_erase_map_units() {
        let map = EraseMap::uniform(16 * 4096, 4096).unwrap();
        let units = map.units_intersecting(ByteRange::new(100, 5000));
        assert_eq!(
            units,
            vec![
                EraseUnit {
                    offset: 0,
                    len: 4096
                },
                EraseUnit {
                    offset: 4096,
                    len: 4096
                }
            ]
        );
        assert_eq!(units[0].opcode(), Some(0x20));
    }

    #[test]
    fn non_uniform_bands() {
        let map = EraseMap::from_bands(
            vec![
                EraseBand {
                    start: 0,
                    unit_size: 4096,
                    count: 4,
                },
                EraseBand {
                    start: 16384,
                    unit_size: 65536,
                    count: 1,
                },
            ],
            81920,
        )
        .unwrap();
        let units = map.units_intersecting(ByteRange::new(16384, 1));
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].len, 65536);
        assert_eq!(units[0].opcode(), Some(0xD8));
    }
}
