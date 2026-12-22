// SPDX-License-Identifier: GPL-3.0-or-later
use omniprog_core::model::{
    ChipFamily, ChipGeometry, ChipSpec, EraseMap, EraseOp, EraseUnit, FourByteStyle,
    I2cHighAddress, NorAddressing, Voltage,
};

fn base(
    family: ChipFamily,
    manufacturer: &str,
    name: &str,
    size: u64,
    geometry: ChipGeometry,
) -> ChipSpec {
    ChipSpec {
        id: 0,
        family,
        manufacturer: manufacturer.into(),
        name: name.into(),
        size_bytes: size,
        voltage: Voltage::V3_3,
        jedec_id: None,
        raw_algorithm: 0,
        speed_factor: 0,
        geometry,
        writable: true,
        source: "testkit".into(),
        metadata: Vec::new(),
    }
}

/// A uniform-erase SPI NOR chip. `erase_unit` must have a standard opcode
/// (4 KiB -> 0x20, 32 KiB -> 0x52, 64 KiB -> 0xD8).
pub fn spi_nor_chip(size: u64, erase_unit: u64, four_byte: bool) -> ChipSpec {
    let opcode = EraseUnit {
        offset: 0,
        len: erase_unit,
    }
    .opcode()
    .expect("test SPI NOR erase unit must have a standard opcode");
    let mut chip = base(
        ChipFamily::SpiNor,
        "MOCK",
        "MOCK25Q",
        size,
        ChipGeometry::SpiNor {
            page_size: 256,
            addressing: if four_byte {
                NorAddressing::FourByte(FourByteStyle::Standard)
            } else {
                NorAddressing::ThreeByte
            },
            erase_map: EraseMap::uniform(size, erase_unit).unwrap(),
            erase_ops: vec![EraseOp {
                size: erase_unit,
                opcode,
            }],
            chip_erase: true,
        },
    );
    chip.jedec_id = Some([0xEF, 0x40, 0x15]);
    chip
}

pub fn i2c_chip(size: u64, page: u32) -> ChipSpec {
    base(
        ChipFamily::I2cEeprom,
        "MOCK",
        "MOCK24C",
        size,
        ChipGeometry::I2cEeprom {
            address_bytes: 2,
            page_size: page,
            device_address_mask: 0,
            high_address: I2cHighAddress::None,
        },
    )
}

pub fn microwire_chip(size: u64, org_bits: u8, address_bits: u8) -> ChipSpec {
    base(
        ChipFamily::Microwire,
        "MOCK",
        "MOCK93C",
        size,
        ChipGeometry::Microwire {
            org_bits,
            address_bits,
        },
    )
}

/// Small NAND geometry for fast tests: 2 KiB pages, 64 B OOB, 4 pages/block,
/// 4 blocks (32 KiB total). Real parts commonly use 64 pages/block.
pub fn spi_nand_chip(blocks: u64, pages_per_block: u32) -> ChipSpec {
    let page = 2048u64;
    let oob = 64u64;
    let size = page * u64::from(pages_per_block) * blocks;
    let mut chip = base(
        ChipFamily::SpiNand,
        "MOCK",
        "MOCKNAND",
        size,
        ChipGeometry::SpiNand {
            page_size: page as u32,
            oob_size: oob as u32,
            pages_per_block,
            ecc_bytes: oob as u32,
            on_die_ecc: true,
        },
    );
    chip.jedec_id = Some([0xEF, 0xAA, 0x21]);
    chip
}
