// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure range planners. They make no hardware calls; the operation engine
//! supplies any data that had to be read back from the chip.

use crate::error::{Error, Result};
use crate::model::{ChipGeometry, ChipSpec, EraseUnit};
use crate::protocols::spi_nor::PageProgram;
use crate::range::ByteRange;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NorWritePlan {
    pub target: ByteRange,
    pub backup_ranges: Vec<ByteRange>,
    /// Units that must be erased before programming.
    pub erase_units: Vec<EraseUnit>,
    /// Full pages to program (data already merged with preserved bytes).
    pub program_pages: Vec<PageProgram>,
    pub verify_ranges: Vec<ByteRange>,
    /// Units that require no work because they already contain the target.
    pub unchanged_units: usize,
}

impl NorWritePlan {
    pub fn is_noop(&self) -> bool {
        self.erase_units.is_empty() && self.program_pages.is_empty()
    }
}

fn geometry_nor(chip: &ChipSpec) -> Result<(&crate::model::EraseMap, u32)> {
    match &chip.geometry {
        ChipGeometry::SpiNor {
            page_size,
            erase_map,
            ..
        } => Ok((erase_map, *page_size)),
        _ => Err(Error::Unsupported(format!("{} is not SPI NOR", chip.name))),
    }
}

fn find_current(units: &[(EraseUnit, Vec<u8>)], unit: EraseUnit) -> Result<&[u8]> {
    let (_, data) = units.iter().find(|(u, _)| *u == unit).ok_or_else(|| {
        Error::Internal(format!("missing backup data for unit 0x{:x}", unit.offset))
    })?;
    if data.len() as u64 != unit.len {
        return Err(Error::Internal(format!(
            "backup unit 0x{:x} has {} bytes, expected {}",
            unit.offset,
            data.len(),
            unit.len
        )));
    }
    Ok(data)
}

fn overlay(current: &[u8], unit: EraseUnit, target: ByteRange, desired: &[u8]) -> Result<Vec<u8>> {
    let mut merged = current.to_vec();
    if let Some(inter) = target.intersection(ByteRange::new(unit.offset, unit.len)) {
        let local = (inter.offset - unit.offset) as usize;
        let src = (inter.offset - target.offset) as usize;
        let len = inter.len as usize;
        merged[local..local + len].copy_from_slice(&desired[src..src + len]);
    }
    Ok(merged)
}

/// Plan a write that preserves every byte outside `target`.
///
/// * A page is only programmed if its merged contents differ from what is
///   already there.
/// * An erase unit is only erased if at least one bit must change 0 -> 1.
/// * `current_units` must contain the full current contents of every erase
///   unit intersecting `target`.
pub fn plan_nor_write(
    chip: &ChipSpec,
    target: ByteRange,
    desired: &[u8],
    current_units: &[(EraseUnit, Vec<u8>)],
    verify: bool,
) -> Result<NorWritePlan> {
    target.validate(chip.size_bytes, "SPI NOR write")?;
    if desired.len() as u64 != target.len {
        return Err(Error::InvalidArgument(
            "write data length does not match target range".into(),
        ));
    }
    let (erase_map, page_size) = geometry_nor(chip)?;
    let page = u64::from(page_size);
    let ops = match &chip.geometry {
        ChipGeometry::SpiNor { erase_ops, .. } => erase_ops,
        _ => unreachable!(),
    };
    let affected = erase_map.units_intersecting(target);
    let mut plan = NorWritePlan {
        target,
        backup_ranges: Vec::new(),
        erase_units: Vec::new(),
        program_pages: Vec::new(),
        verify_ranges: Vec::new(),
        unchanged_units: 0,
    };

    for unit in affected {
        let current = find_current(current_units, unit)?;
        let merged = overlay(current, unit, target, desired)?;
        let unit_range = ByteRange::new(unit.offset, unit.len);
        let intersection = target.intersection(unit_range);
        let erase_needed = merged
            .iter()
            .zip(current.iter())
            .any(|(new, old)| (new & !old) != 0);
        let mut unit_pages: Vec<PageProgram> = Vec::new();
        if erase_needed {
            if !ops.iter().any(|op| op.size == unit.len) {
                return Err(Error::Unsupported(format!(
                    "no erase opcode for {} byte units on {}",
                    unit.len, chip.name
                )));
            }
            plan.erase_units.push(unit);
            for (index, chunk) in merged.chunks(page as usize).enumerate() {
                if chunk.iter().all(|b| *b == 0xFF) {
                    continue;
                }
                unit_pages.push(PageProgram {
                    offset: unit.offset + index as u64 * page,
                    data: chunk.to_vec(),
                });
            }
        } else {
            let mut effective = current.to_vec();
            if let Some(inter) = intersection {
                let local = (inter.offset - unit.offset) as usize;
                let src = (inter.offset - target.offset) as usize;
                let len = inter.len as usize;
                effective[local..local + len].copy_from_slice(&desired[src..src + len]);
            }
            for (index, chunk) in effective.chunks(page as usize).enumerate() {
                let old = &current[index * page as usize..index * page as usize + chunk.len()];
                if chunk != old {
                    unit_pages.push(PageProgram {
                        offset: unit.offset + index as u64 * page,
                        data: chunk.to_vec(),
                    });
                }
            }
        }
        if unit_pages.is_empty() && !erase_needed {
            plan.unchanged_units += 1;
            continue;
        }
        plan.backup_ranges
            .push(ByteRange::new(unit.offset, unit.len));
        if verify {
            if erase_needed {
                plan.verify_ranges
                    .push(ByteRange::new(unit.offset, unit.len));
            } else {
                plan.verify_ranges.extend(
                    unit_pages
                        .iter()
                        .map(|p| ByteRange::new(p.offset, p.data.len() as u64)),
                );
            }
        }
        plan.program_pages.extend(unit_pages);
    }
    plan.verify_ranges = ByteRange::merge(plan.verify_ranges);
    Ok(plan)
}

/// Plan an erase. With `preserve_outside`, bytes in the affected units but
/// outside `target` are read back and restored after the erase. Otherwise the
/// erase covers whole erase units and data around the range in those units is
/// intentionally left erased.
pub fn plan_nor_erase(
    chip: &ChipSpec,
    target: ByteRange,
    preserve_outside: bool,
    current_units: &[(EraseUnit, Vec<u8>)],
    verify: bool,
) -> Result<NorWritePlan> {
    target.validate(chip.size_bytes, "SPI NOR erase")?;
    let (erase_map, page_size) = geometry_nor(chip)?;
    let page = u64::from(page_size);
    let ops = match &chip.geometry {
        ChipGeometry::SpiNor { erase_ops, .. } => erase_ops,
        _ => unreachable!(),
    };
    let mut plan = NorWritePlan {
        target,
        backup_ranges: Vec::new(),
        erase_units: Vec::new(),
        program_pages: Vec::new(),
        verify_ranges: Vec::new(),
        unchanged_units: 0,
    };
    for unit in erase_map.units_intersecting(target) {
        let current = find_current(current_units, unit)?;
        let merged = if preserve_outside {
            let mut m = current.to_vec();
            if let Some(inter) = target.intersection(ByteRange::new(unit.offset, unit.len)) {
                let local = (inter.offset - unit.offset) as usize;
                m[local..local + inter.len as usize].fill(0xFF);
            }
            m
        } else {
            vec![0xFF; unit.len as usize]
        };
        if merged == current {
            plan.unchanged_units += 1;
            continue;
        }
        if !ops.iter().any(|op| op.size == unit.len) {
            return Err(Error::Unsupported(format!(
                "no erase opcode for {} byte units on {}",
                unit.len, chip.name
            )));
        }
        plan.erase_units.push(unit);
        plan.backup_ranges
            .push(ByteRange::new(unit.offset, unit.len));
        if preserve_outside {
            for (index, chunk) in merged.chunks(page as usize).enumerate() {
                if chunk.iter().all(|b| *b == 0xFF) {
                    continue;
                }
                plan.program_pages.push(PageProgram {
                    offset: unit.offset + index as u64 * page,
                    data: chunk.to_vec(),
                });
            }
        }
        if verify {
            plan.verify_ranges
                .push(ByteRange::new(unit.offset, unit.len));
        }
    }
    plan.verify_ranges = ByteRange::merge(plan.verify_ranges);
    Ok(plan)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlanMode {
    Write,
    Erase,
}

/// A read-free estimate shown in confirmation dialogs before the actual
/// backup/diff pass. Exact erase/program counts are decided once the affected
/// units have been read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanPreview {
    pub mode: PlanMode,
    pub target: ByteRange,
    pub affected_units: u64,
    pub unit_bytes: u64,
    pub backup_bytes: u64,
    pub program_bytes_estimate: u64,
    pub verify_bytes_estimate: u64,
    pub preserve_outside: bool,
    pub notes: Vec<String>,
}

impl PlanPreview {
    pub fn for_range(
        chip: &ChipSpec,
        mode: PlanMode,
        target: ByteRange,
        preserve_outside: bool,
        verify: bool,
    ) -> Result<Self> {
        target.validate(chip.size_bytes, "plan preview")?;
        match &chip.geometry {
            ChipGeometry::SpiNor { erase_map, .. } => {
                let units = erase_map.units_intersecting(target);
                let unit_bytes: u64 = units.iter().map(|u| u.len).sum();
                let program_est = match mode {
                    PlanMode::Write => target.len,
                    PlanMode::Erase if preserve_outside => unit_bytes.saturating_sub(target.len),
                    PlanMode::Erase => 0,
                };
                let mut notes = Vec::new();
                if !erase_map.is_aligned(target) && mode == PlanMode::Erase && !preserve_outside {
                    notes.push(
                        "范围未对齐到擦除单元：同一擦除单元内、范围外的数据也会被擦除。".into(),
                    );
                }
                if unit_bytes > target.len && mode == PlanMode::Write {
                    notes.push(
                        "写操作未对齐到擦除单元：如果出现 0→1 位变化，需要擦除并回写整个受影响单元，范围外数据会自动保留。"
                            .into(),
                    );
                }
                Ok(Self {
                    mode,
                    target,
                    affected_units: units.len() as u64,
                    unit_bytes,
                    backup_bytes: unit_bytes,
                    program_bytes_estimate: program_est,
                    verify_bytes_estimate: if verify {
                        if mode == PlanMode::Erase {
                            unit_bytes
                        } else {
                            target.len.max(units.len() as u64)
                        }
                    } else {
                        0
                    },
                    preserve_outside,
                    notes,
                })
            }
            ChipGeometry::I2cEeprom { page_size, .. }
            | ChipGeometry::SpiEeprom25 { page_size, .. }
            | ChipGeometry::SpiEeprom95 { page_size, .. }
            | ChipGeometry::DataFlash45 { page_size, .. }
            | ChipGeometry::SwdArm { page_size } => {
                let pages = split_pages(target, u64::from(*page_size));
                Ok(Self {
                    mode,
                    target,
                    affected_units: pages,
                    unit_bytes: target.len,
                    backup_bytes: target.len,
                    program_bytes_estimate: target.len,
                    verify_bytes_estimate: if verify { target.len } else { 0 },
                    preserve_outside: true,
                    notes: vec![],
                })
            }
            ChipGeometry::Microwire {
                org_bits,
                address_bits: _,
            } => {
                let wb = u64::from(*org_bits / 8);
                let aligned_start = target.offset / wb * wb;
                let aligned_end = (target.offset + target.len).div_ceil(wb) * wb;
                let aligned = ByteRange::new(aligned_start, aligned_end - aligned_start);
                Ok(Self {
                    mode,
                    target,
                    affected_units: aligned.len / wb,
                    unit_bytes: aligned.len,
                    backup_bytes: aligned.len,
                    program_bytes_estimate: aligned.len,
                    verify_bytes_estimate: if verify { aligned.len } else { 0 },
                    preserve_outside: true,
                    notes: if aligned.len != target.len {
                        vec!["范围按 Microwire 字宽扩展；同一字内的其他字节会保留。".into()]
                    } else {
                        vec![]
                    },
                })
            }
            ChipGeometry::SpiNand { .. } => {
                let geom = chip
                    .nand_geometry()
                    .ok_or_else(|| Error::Protocol("invalid NAND geometry".into()))?;
                let first = geom.block_for_offset(target.offset);
                let last = geom.block_for_offset(target.offset + target.len.saturating_sub(1));
                let blocks = last - first + 1;
                Ok(Self {
                    mode,
                    target,
                    affected_units: blocks,
                    unit_bytes: blocks * geom.block_size,
                    backup_bytes: blocks
                        * (geom.block_size
                            + u64::from(geom.oob_size) * u64::from(geom.pages_per_block)),
                    program_bytes_estimate: blocks * geom.block_size,
                    verify_bytes_estimate: if verify { blocks * geom.block_size } else { 0 },
                    preserve_outside: true,
                    notes: vec![
                        "SPI NAND 以块为擦除单位；局部写入需要读改写整块，并保持 spare/ECC。"
                            .into(),
                    ],
                })
            }
            ChipGeometry::Unsupported { reason } => Err(Error::Unsupported(reason.clone())),
        }
    }
}

fn split_pages(range: ByteRange, page_size: u64) -> u64 {
    if range.len == 0 {
        return 0;
    }
    let mut pos = range.offset;
    let end = range.offset + range.len;
    let mut count = 0;
    while pos < end {
        let left = page_size - (pos % page_size);
        pos += (end - pos).min(left);
        count += 1;
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ChipFamily, ChipGeometry, EraseMap, EraseOp, NorAddressing, Voltage};

    fn test_chip(unit: u64) -> ChipSpec {
        let size = 16 * 4096u64;
        ChipSpec {
            id: 0,
            family: ChipFamily::SpiNor,
            manufacturer: "TEST".into(),
            name: "TESTNOR".into(),
            size_bytes: size,
            voltage: Voltage::V3_3,
            jedec_id: Some([0xEF, 0x40, 0x15]),
            raw_algorithm: 0,
            speed_factor: 0,
            geometry: ChipGeometry::SpiNor {
                page_size: 256,
                addressing: NorAddressing::ThreeByte,
                erase_map: EraseMap::uniform(size, unit).unwrap(),
                erase_ops: vec![EraseOp {
                    size: unit,
                    opcode: 0xD8,
                }],
                chip_erase: true,
            },
            writable: true,
            source: "test".into(),
            metadata: Vec::new(),
        }
    }

    fn units(chip: &ChipSpec, data: &[u8], range: ByteRange) -> Vec<(EraseUnit, Vec<u8>)> {
        chip.erase_map()
            .unwrap()
            .units_intersecting(range)
            .into_iter()
            .map(|u| {
                let start = u.offset as usize;
                (u, data[start..start + u.len as usize].to_vec())
            })
            .collect()
    }

    #[test]
    fn unaligned_write_preserves_outside_data() {
        let chip = test_chip(4096);
        let mut current = vec![0xA5u8; chip.size_bytes as usize];
        let target = ByteRange::new(100, 1000);
        let desired = vec![0x5Au8; 1000];
        let cur = units(&chip, &current, target);
        let plan = plan_nor_write(&chip, target, &desired, &cur, true).unwrap();
        assert_eq!(plan.erase_units.len(), 1);
        // Simulate plan on the model.
        for unit in &plan.erase_units {
            current[unit.offset as usize..(unit.offset + unit.len) as usize].fill(0xFF);
        }
        for page in &plan.program_pages {
            current[page.offset as usize..page.offset as usize + page.data.len()]
                .copy_from_slice(&page.data);
        }
        assert!(
            current[..100].iter().all(|b| *b == 0xA5) && current[1100..].iter().all(|b| *b == 0xA5)
        );
        assert!(current[100..1100].iter().all(|b| *b == 0x5A));
    }

    #[test]
    fn bit_clear_only_does_not_erase() {
        let chip = test_chip(4096);
        let current = vec![0xFFu8; chip.size_bytes as usize];
        let target = ByteRange::new(256, 10);
        let desired = vec![0xF0u8; 10];
        let cur = units(&chip, &current, target);
        let plan = plan_nor_write(&chip, target, &desired, &cur, true).unwrap();
        assert!(plan.erase_units.is_empty());
        assert_eq!(plan.program_pages.len(), 1);
        assert_eq!(plan.program_pages[0].offset, 256);
        assert_eq!(plan.verify_ranges, vec![ByteRange::new(256, 256)]);
    }

    #[test]
    fn erase_preserve_restores_outside() {
        let chip = test_chip(4096);
        let mut current: Vec<u8> = (0..chip.size_bytes).map(|i| (i % 251) as u8).collect();
        let target = ByteRange::new(100, 50);
        let cur = units(&chip, &current, target);
        let plan = plan_nor_erase(&chip, target, true, &cur, true).unwrap();
        assert_eq!(plan.erase_units.len(), 1);
        for unit in &plan.erase_units {
            current[unit.offset as usize..(unit.offset + unit.len) as usize].fill(0xFF);
        }
        for page in &plan.program_pages {
            current[page.offset as usize..page.offset as usize + page.data.len()]
                .copy_from_slice(&page.data);
        }
        assert!(current[100..150].iter().all(|b| *b == 0xFF));
        assert!(
            current[..100]
                .iter()
                .enumerate()
                .all(|(i, b)| *b == (i % 251) as u8)
        );
    }
}
