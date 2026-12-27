//! SPI NAND protocol for on-die-ECC parts.
//!
//! SPDX-License-Identifier: GPL-3.0-or-later
//! Command framing is based on the standard SPI NAND command set and the
//! sequences in IMSProg's `spi_nor_flash.c` (`nand_*`).

use crate::bus::Programmer;
use crate::control::{CancelToken, Phase};
use crate::error::{Error, Result};
use crate::model::{ChipSpec, NandGeometry};
use std::time::Duration;

const CMD_RDID: u8 = 0x9F;
const CMD_WREN: u8 = 0x06;
const CMD_WRDI: u8 = 0x04;
const CMD_GET_FEATURE: u8 = 0x0F;
const CMD_SET_FEATURE: u8 = 0x1F;
const CMD_PAGE_READ: u8 = 0x13;
const CMD_READ_CACHE: u8 = 0x03;
const CMD_PROGRAM_LOAD: u8 = 0x02;
const CMD_PROGRAM_EXECUTE: u8 = 0x10;
const CMD_BLOCK_ERASE: u8 = 0xD8;

const FEATURE_PROTECTION: u8 = 0xA0;
const FEATURE_ECC: u8 = 0xB0;
const FEATURE_STATUS: u8 = 0xC0;

const PAGE_TIMEOUT: Duration = Duration::from_millis(100);
const ERASE_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NandPage {
    pub main: Vec<u8>,
    pub spare: Vec<u8>,
    pub status: u8,
}

pub struct SpiNand<'a> {
    prog: &'a mut dyn Programmer,
    chip: &'a ChipSpec,
    geom: NandGeometry,
}

impl<'a> SpiNand<'a> {
    pub fn new(prog: &'a mut dyn Programmer, chip: &'a ChipSpec) -> Result<Self> {
        if !prog.info().capabilities.spi {
            return Err(Error::Unsupported(format!(
                "{} has no SPI bus",
                prog.info().name
            )));
        }
        let geom = chip.nand_geometry().ok_or_else(|| {
            Error::Unsupported(format!("{} has no usable NAND geometry", chip.name))
        })?;
        if geom.oob_size < 2 {
            return Err(Error::Protocol(format!(
                "NAND spare area {} bytes is too small",
                geom.oob_size
            )));
        }
        Ok(Self { prog, chip, geom })
    }

    pub fn geometry(&self) -> NandGeometry {
        self.geom
    }

    fn page_row(&self, page: u64) -> Result<u32> {
        if page >= self.geom.block_count * u64::from(self.geom.pages_per_block) {
            return Err(Error::InvalidArgument(format!(
                "NAND page 0x{page:x} is out of range"
            )));
        }
        u32::try_from(page)
            .map_err(|_| Error::InvalidArgument("NAND page address too large".into()))
    }

    fn block_row(&self, block: u64) -> Result<u32> {
        if block >= self.geom.block_count {
            return Err(Error::InvalidArgument(format!(
                "NAND block 0x{block:x} is out of range"
            )));
        }
        let row = block * u64::from(self.geom.pages_per_block);
        u32::try_from(row)
            .map_err(|_| Error::InvalidArgument("NAND block address too large".into()))
    }

    fn row_bytes(row: u32) -> [u8; 3] {
        [
            ((row >> 16) & 0xFF) as u8,
            ((row >> 8) & 0xFF) as u8,
            (row & 0xFF) as u8,
        ]
    }

    pub fn read_id(&mut self) -> Result<[u8; 3]> {
        let data = self.prog.spi_transfer(&[CMD_RDID, 0x00], 3)?;
        if data.len() != 3 {
            return Err(Error::Protocol("short NAND ID response".into()));
        }
        Ok([data[0], data[1], data[2]])
    }

    pub fn read_feature(&mut self, register: u8) -> Result<u8> {
        let data = self.prog.spi_transfer(&[CMD_GET_FEATURE, register], 1)?;
        data.first()
            .copied()
            .ok_or_else(|| Error::Protocol("empty NAND feature response".into()))
    }

    pub fn write_enable(&mut self) -> Result<()> {
        self.prog.spi_transfer(&[CMD_WREN], 0).map(|_| ())
    }

    pub fn write_disable(&mut self) -> Result<()> {
        self.prog.spi_transfer(&[CMD_WRDI], 0).map(|_| ())
    }

    pub fn set_feature(&mut self, register: u8, value: u8) -> Result<()> {
        self.write_enable()?;
        self.prog
            .spi_transfer(&[CMD_SET_FEATURE, register, value], 0)
            .map(|_| ())
    }

    fn wait_ready_status(
        &mut self,
        phase: Phase,
        timeout: Duration,
        cancel: &CancelToken,
    ) -> Result<u8> {
        let start = self.prog.now();
        let mut interval = Duration::from_micros(50);
        loop {
            cancel.check()?;
            let status = self.read_feature(FEATURE_STATUS)?;
            if status & 0x01 == 0 {
                return Ok(status);
            }
            let elapsed = self.prog.now().saturating_sub(start);
            if elapsed >= timeout {
                return Err(Error::Timeout {
                    phase: phase.label(),
                    timeout_ms: timeout.as_millis() as u64,
                });
            }
            self.prog
                .delay(interval.min(timeout.saturating_sub(elapsed)));
            interval = (interval * 2).min(Duration::from_millis(2));
        }
    }

    /// ECC status lives in bits 5:4 of the status feature on the parts we
    /// support. 0 = clean, 1 = corrected, 2 = uncorrectable.
    pub fn ecc_status(status: u8) -> u8 {
        (status >> 4) & 0x03
    }

    fn check_ecc(&self, status: u8, page: u64) -> Result<()> {
        if !self.geom.on_die_ecc {
            return Ok(());
        }
        match Self::ecc_status(status) {
            0b10 => Err(Error::EccUncorrectable {
                offset: page * u64::from(self.geom.page_size),
            }),
            _ => Ok(()),
        }
    }

    fn load_page(&mut self, page: u64, cancel: &CancelToken) -> Result<u8> {
        let row = self.page_row(page)?;
        let rb = Self::row_bytes(row);
        cancel.checkpoint()?;
        self.prog
            .spi_transfer(&[CMD_PAGE_READ, rb[0], rb[1], rb[2]], 0)?;
        self.wait_ready_status(Phase::Reading, PAGE_TIMEOUT, cancel)
    }

    /// Read one page including spare/ECC bytes. With on-die ECC, an
    /// uncorrectable status is an error unless `check_ecc` is false (used for
    /// bad-block marker scanning).
    pub fn read_page(
        &mut self,
        page: u64,
        check_ecc: bool,
        cancel: &CancelToken,
    ) -> Result<NandPage> {
        let status = self.load_page(page, cancel)?;
        if check_ecc {
            self.check_ecc(status, page)?;
        }
        let total = self.geom.page_size as usize + self.geom.oob_size as usize;
        // Read from cache: opcode + dummy bytes, then data. Three zero bytes
        // keep the framing compatible with IMSProg's implementation.
        let mut cmd = Vec::with_capacity(4);
        cmd.extend_from_slice(&[CMD_READ_CACHE, 0x00, 0x00, 0x00]);
        cancel.check()?;
        let data = self.prog.spi_transfer(&cmd, total)?;
        if data.len() != total {
            return Err(Error::Protocol(format!(
                "NAND cache read returned {} bytes, expected {total}",
                data.len()
            )));
        }
        let (main, spare) = data.split_at(self.geom.page_size as usize);
        Ok(NandPage {
            main: main.to_vec(),
            spare: spare.to_vec(),
            status,
        })
    }

    pub fn program_page(
        &mut self,
        page: u64,
        main: &[u8],
        spare: &[u8],
        cancel: &CancelToken,
    ) -> Result<()> {
        if main.len() != self.geom.page_size as usize || spare.len() != self.geom.oob_size as usize
        {
            return Err(Error::InvalidArgument(format!(
                "NAND page data must be {} + {} bytes, got {} + {}",
                self.geom.page_size,
                self.geom.oob_size,
                main.len(),
                spare.len()
            )));
        }
        let row = self.page_row(page)?;
        let rb = Self::row_bytes(row);
        cancel.checkpoint()?;
        self.write_enable()?;
        let mut cmd = Vec::with_capacity(4 + main.len() + spare.len());
        cmd.extend_from_slice(&[CMD_PROGRAM_LOAD, 0x00, 0x00, 0x00]);
        cmd.extend_from_slice(main);
        cmd.extend_from_slice(spare);
        self.prog.spi_transfer(&cmd, 0)?;
        self.prog
            .spi_transfer(&[CMD_PROGRAM_EXECUTE, rb[0], rb[1], rb[2]], 0)?;
        self.wait_ready_status(Phase::Programming, PAGE_TIMEOUT, cancel)?;
        Ok(())
    }

    /// Program every non-erased page of a block from block-sized main/spare
    /// buffers. Pages that are all 0xFF in both areas are already erased.
    pub fn program_block(
        &mut self,
        block: u64,
        main: &[u8],
        spare: &[u8],
        cancel: &CancelToken,
    ) -> Result<usize> {
        let page_size = self.geom.page_size as usize;
        let oob = self.geom.oob_size as usize;
        let ppb = self.geom.pages_per_block as usize;
        if main.len() != page_size * ppb || spare.len() != oob * ppb {
            return Err(Error::InvalidArgument(
                "NAND block data has the wrong size".into(),
            ));
        }
        let first = block * u64::from(self.geom.pages_per_block);
        let mut programmed = 0usize;
        for index in 0..ppb {
            let m = &main[index * page_size..(index + 1) * page_size];
            let s = &spare[index * oob..(index + 1) * oob];
            if m.iter().all(|b| *b == 0xFF) && s.iter().all(|b| *b == 0xFF) {
                continue;
            }
            self.program_page(first + index as u64, m, s, cancel)?;
            programmed += 1;
        }
        Ok(programmed)
    }

    pub fn erase_block(&mut self, block: u64, cancel: &CancelToken) -> Result<()> {
        let row = self.block_row(block)?;
        let rb = Self::row_bytes(row);
        cancel.checkpoint()?;
        self.write_enable()?;
        self.prog
            .spi_transfer(&[CMD_BLOCK_ERASE, rb[0], rb[1], rb[2]], 0)?;
        self.wait_ready_status(Phase::Erasing, ERASE_TIMEOUT, cancel)?;
        Ok(())
    }

    pub fn is_bad_block(&mut self, block: u64, cancel: &CancelToken) -> Result<bool> {
        let first_page = block * u64::from(self.geom.pages_per_block);
        let page = self.read_page(first_page, false, cancel)?;
        // Factory bad-block marker: first two spare bytes not both 0xFF.
        Ok(page.spare[0] != 0xFF || page.spare[1] != 0xFF)
    }

    pub fn scan_bad_blocks(&mut self, cancel: &CancelToken) -> Result<Vec<u64>> {
        let mut bad = Vec::new();
        for block in 0..self.geom.block_count {
            cancel.checkpoint()?;
            if self.is_bad_block(block, cancel)? {
                bad.push(block);
            }
        }
        Ok(bad)
    }

    pub fn enable_on_die_ecc(&mut self, enable: bool) -> Result<()> {
        if !self.geom.on_die_ecc {
            return Err(Error::Unsupported(format!(
                "{} does not report on-die ECC",
                self.chip.name
            )));
        }
        let value = self.read_feature(FEATURE_ECC)?;
        let value = if enable { value | 0x10 } else { value & !0x10 };
        self.set_feature(FEATURE_ECC, value)
    }

    pub fn read_protection(&mut self) -> Result<u8> {
        self.read_feature(FEATURE_PROTECTION)
    }

    pub fn clear_protection(&mut self) -> Result<()> {
        let value = self.read_feature(FEATURE_PROTECTION)?;
        self.set_feature(FEATURE_PROTECTION, value & 0x83)
    }
}
