//! Standard SPI NOR command engine.
//!
//! SPDX-License-Identifier: GPL-3.0-or-later
//! Command sequence and four-byte-addressing behaviour were cross-checked
//! against IMSProg's `IMSProg_programmer/spi_nor_flash.c` (GPL-3.0-or-later),
//! which derives from flashrom. This is an independent Rust implementation.

use crate::bus::Programmer;
use crate::control::{CancelToken, Phase, Progress};
use crate::error::{Error, Result};
use crate::model::{ChipGeometry, ChipSpec, EraseOp, EraseUnit, FourByteStyle, NorAddressing};
use crate::range::ByteRange;
use std::time::Duration;

const CMD_WREN: u8 = 0x06;
const CMD_WRDI: u8 = 0x04;
const CMD_RDSR1: u8 = 0x05;
const CMD_RDSR2: u8 = 0x35;
const CMD_RDSR3: u8 = 0x15;
const CMD_WRSR1: u8 = 0x01;
const CMD_READ: u8 = 0x03;
const CMD_PP: u8 = 0x02;
const CMD_RDID: u8 = 0x9F;
const CMD_SFDP: u8 = 0x5A;
const CMD_EN4B: u8 = 0xB7;
const CMD_EX4B: u8 = 0xE9;
const CMD_BRWR: u8 = 0x17;
const CMD_BRRD: u8 = 0x16;
const CMD_CHIP_ERASE: u8 = 0xC7;
const CMD_CHIP_ERASE_ALT: u8 = 0x60;
const CMD_CHIP_ERASE_ATMEL: u8 = 0x62;

const PAGE_PROGRAM_TIMEOUT: Duration = Duration::from_secs(10);
const ERASE_TIMEOUT: Duration = Duration::from_secs(60);
const CHIP_ERASE_TIMEOUT: Duration = Duration::from_secs(240);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageProgram {
    pub offset: u64,
    pub data: Vec<u8>,
}

pub struct SpiNor<'a> {
    prog: &'a mut dyn Programmer,
    chip: &'a ChipSpec,
    page_size: u32,
    addressing: NorAddressing,
    erase_map: crate::model::EraseMap,
    erase_ops: &'a [EraseOp],
    chip_erase: bool,
    mode_active: bool,
}

impl<'a> SpiNor<'a> {
    pub fn new(prog: &'a mut dyn Programmer, chip: &'a ChipSpec) -> Result<Self> {
        if !prog.info().capabilities.spi {
            return Err(Error::Unsupported(format!(
                "{} has no SPI bus",
                prog.info().name
            )));
        }
        let ChipGeometry::SpiNor {
            page_size,
            addressing,
            erase_map,
            erase_ops,
            chip_erase,
        } = &chip.geometry
        else {
            return Err(Error::Unsupported(format!(
                "{} is not an SPI NOR chip",
                chip.name
            )));
        };
        Ok(Self {
            prog,
            chip,
            page_size: *page_size,
            addressing: *addressing,
            erase_map: erase_map.clone(),
            erase_ops,
            chip_erase: *chip_erase,
            mode_active: false,
        })
    }

    pub fn chip(&self) -> &ChipSpec {
        self.chip
    }

    pub fn page_size(&self) -> u32 {
        self.page_size
    }

    pub fn programmer(&mut self) -> &mut dyn Programmer {
        self.prog
    }

    fn address_bytes(&self) -> usize {
        self.addressing.address_bytes()
    }

    fn command_with_address(&self, command: u8, address: u64) -> Vec<u8> {
        let n = self.address_bytes();
        let mut out = Vec::with_capacity(1 + n);
        out.push(command);
        for i in (0..n).rev() {
            out.push(((address >> (8 * i)) & 0xFF) as u8);
        }
        out
    }

    pub fn read_jedec_id(&mut self) -> Result<[u8; 3]> {
        let data = self.prog.spi_transfer(&[CMD_RDID], 3)?;
        if data.len() != 3 {
            return Err(Error::Protocol(format!(
                "short JEDEC ID response: {} bytes",
                data.len()
            )));
        }
        Ok([data[0], data[1], data[2]])
    }

    pub fn read_sfdp(&mut self, len: usize) -> Result<Vec<u8>> {
        let mut cmd = Vec::with_capacity(5);
        cmd.push(CMD_SFDP);
        cmd.extend_from_slice(&[0, 0, 0]);
        cmd.push(0); // dummy
        self.prog.spi_transfer(&cmd, len)
    }

    pub fn read_status_register(&mut self, register: u8) -> Result<u8> {
        let command = match register {
            1 => CMD_RDSR1,
            2 => CMD_RDSR2,
            3 => CMD_RDSR3,
            _ => {
                return Err(Error::InvalidArgument(format!(
                    "unsupported SPI NOR status register {register}"
                )));
            }
        };
        let data = self.prog.spi_transfer(&[command], 1)?;
        data.first()
            .copied()
            .ok_or_else(|| Error::Protocol("empty status register response".into()))
    }

    pub fn read_status(&mut self) -> Result<u8> {
        self.read_status_register(1)
    }

    pub fn write_status_register1(&mut self, value: u8) -> Result<()> {
        self.with_write_phase(|this| {
            this.write_enable()?;
            this.prog.spi_transfer(&[CMD_WRSR1, value], 0)?;
            wait_ready(
                this.prog,
                Phase::Polling,
                PAGE_PROGRAM_TIMEOUT,
                &CancelToken::new(),
            )?;
            Ok(())
        })
    }

    pub fn write_enable(&mut self) -> Result<()> {
        self.prog.spi_transfer(&[CMD_WREN], 0).map(|_| ())
    }

    pub fn write_disable(&mut self) -> Result<()> {
        self.prog.spi_transfer(&[CMD_WRDI], 0).map(|_| ())
    }

    fn ensure_unprotected(&mut self) -> Result<()> {
        let status = self.read_status()?;
        // BP0-BP2 and SRP0 are conservative indicators that some region may be
        // protected. The application asks the user before clearing them.
        if status & 0x1C != 0 {
            return Err(Error::WriteProtected { status });
        }
        Ok(())
    }

    fn enter_address_mode(&mut self) -> Result<()> {
        if self.mode_active || !self.addressing.is_four_byte() {
            return Ok(());
        }
        let style = match self.addressing {
            NorAddressing::FourByte(style) => style,
            NorAddressing::ThreeByte => return Ok(()),
        };
        match style {
            FourByteStyle::Standard | FourByteStyle::Winbond => {
                self.prog.spi_transfer(&[CMD_EN4B], 0)?;
            }
            FourByteStyle::Spansion => {
                self.write_enable()?;
                self.prog.spi_transfer(&[CMD_BRWR, 0x81], 0)?;
                wait_ready(
                    self.prog,
                    Phase::Polling,
                    PAGE_PROGRAM_TIMEOUT,
                    &CancelToken::new(),
                )?;
                let br = self.prog.spi_transfer(&[CMD_BRRD], 1)?;
                if br.first().copied() != Some(0x81) {
                    return Err(Error::Protocol(format!(
                        "Spansion 4-byte bank register readback failed: {br:02x?}"
                    )));
                }
            }
        }
        self.mode_active = true;
        Ok(())
    }

    fn exit_address_mode(&mut self) -> Result<()> {
        if !self.mode_active {
            return Ok(());
        }
        let style = match self.addressing {
            NorAddressing::FourByte(style) => style,
            NorAddressing::ThreeByte => return Ok(()),
        };
        match style {
            FourByteStyle::Standard => {
                self.prog.spi_transfer(&[CMD_EX4B], 0)?;
            }
            FourByteStyle::Winbond => {
                self.prog.spi_transfer(&[CMD_EX4B], 0)?;
                self.write_enable()?;
                self.prog.spi_transfer(&[0xC5, 0x00], 0)?;
                wait_ready(
                    self.prog,
                    Phase::Polling,
                    PAGE_PROGRAM_TIMEOUT,
                    &CancelToken::new(),
                )?;
            }
            FourByteStyle::Spansion => {
                self.write_enable()?;
                self.prog.spi_transfer(&[CMD_BRWR, 0x00], 0)?;
                wait_ready(
                    self.prog,
                    Phase::Polling,
                    PAGE_PROGRAM_TIMEOUT,
                    &CancelToken::new(),
                )?;
            }
        }
        self.mode_active = false;
        Ok(())
    }

    fn with_address_mode<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        self.enter_address_mode()?;
        let result = f(self);
        let exit = self.exit_address_mode();
        match (result, exit) {
            (Err(e), _) => Err(e),
            (Ok(_), Err(e)) => Err(e),
            (Ok(v), Ok(())) => Ok(v),
        }
    }

    fn with_write_phase<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        self.prog.set_write_phase(true)?;
        let result = f(self);
        let end = self.prog.set_write_phase(false);
        match (result, end) {
            (Err(e), _) => Err(e),
            (Ok(_), Err(e)) => Err(e),
            (Ok(v), Ok(())) => Ok(v),
        }
    }

    /// Read a byte range. The four-byte address mode is entered once for the
    /// whole operation, not once per chunk.
    pub fn read(
        &mut self,
        range: ByteRange,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<Vec<u8>> {
        range.validate(self.chip.size_bytes, "SPI NOR read")?;
        if range.len == 0 {
            return Ok(Vec::new());
        }
        const CHUNK: u64 = 64 * 1024;
        self.with_address_mode(|this| {
            let mut out = Vec::with_capacity(range.len as usize);
            let mut pos = range.offset;
            let end = range.offset + range.len;
            while pos < end {
                cancel.checkpoint()?;
                let len = (end - pos).min(CHUNK) as usize;
                let cmd = this.command_with_address(CMD_READ, pos);
                let data = this.prog.spi_transfer(&cmd, len)?;
                if data.len() != len {
                    return Err(Error::Protocol(format!(
                        "read returned {} bytes, expected {len}",
                        data.len()
                    )));
                }
                out.extend_from_slice(&data);
                pos += len as u64;
                progress(Progress::new(Phase::Reading, pos - range.offset, range.len));
            }
            Ok(out)
        })
    }

    /// Program a list of pages. Each entry must start at a page boundary and
    /// must not be larger than one page. The caller's planner ensures full
    /// page data is supplied so bytes outside the requested range are preserved.
    pub fn program_pages(
        &mut self,
        pages: &[PageProgram],
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<()> {
        if pages.is_empty() {
            return Ok(());
        }
        self.ensure_unprotected()?;
        let total: u64 = pages.iter().map(|p| p.data.len() as u64).sum();
        let mut done = 0u64;
        self.with_write_phase(|this| {
            this.with_address_mode(|this| {
                for page in pages {
                    cancel.checkpoint()?;
                    if page.data.is_empty() || page.data.len() > this.page_size as usize {
                        return Err(Error::InvalidArgument(format!(
                            "page program length {} is invalid for page size {}",
                            page.data.len(),
                            this.page_size
                        )));
                    }
                    if page.offset % u64::from(this.page_size) != 0 {
                        return Err(Error::InvalidArgument(format!(
                            "page program at 0x{:x} is not page aligned",
                            page.offset
                        )));
                    }
                    let _ = ByteRange::new(page.offset, page.data.len() as u64)
                        .validate(this.chip.size_bytes, "page program")?;
                    let mut cmd = this.command_with_address(CMD_PP, page.offset);
                    cmd.extend_from_slice(&page.data);
                    this.write_enable()?;
                    this.prog.spi_transfer(&cmd, 0)?;
                    wait_ready(this.prog, Phase::Programming, PAGE_PROGRAM_TIMEOUT, cancel)?;
                    done += page.data.len() as u64;
                    progress(Progress::new(Phase::Programming, done, total));
                }
                Ok(())
            })
        })
    }

    fn opcode_for_erase_size(&self, size: u64) -> Option<u8> {
        self.erase_ops
            .iter()
            .find(|op| op.size == size)
            .map(|op| op.opcode)
    }

    /// True when the requested erase units cover the entire chip exactly once.
    fn units_cover_whole_chip(&self, units: &[EraseUnit]) -> bool {
        let mut ranges: Vec<(u64, u64)> = units
            .iter()
            .map(|unit| (unit.offset, unit.offset + unit.len))
            .collect();
        ranges.sort_unstable();
        let mut cursor = 0u64;
        for (start, end) in ranges {
            if start != cursor {
                return false;
            }
            cursor = end;
        }
        cursor == self.chip.size_bytes
    }

    pub fn erase_units(
        &mut self,
        units: &[EraseUnit],
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<()> {
        if units.is_empty() {
            return Ok(());
        }
        for unit in units {
            if unit.len == 0 || unit.offset % unit.len != 0 {
                return Err(Error::InvalidArgument(format!(
                    "erase unit at 0x{:x} with size 0x{:x} is not aligned",
                    unit.offset, unit.len
                )));
            }
            unit.offset
                .checked_add(unit.len)
                .filter(|end| *end <= self.chip.size_bytes)
                .ok_or_else(|| {
                    Error::InvalidArgument(format!(
                        "erase unit 0x{:x}+0x{:x} exceeds chip size",
                        unit.offset, unit.len
                    ))
                })?;
        }
        // Whole-chip erase uses the dedicated chip-erase command when the
        // programming profile allows it. This matches NeoProgrammer and avoids
        // relying on the database's block-erase geometry for small parts whose
        // 0xD8 block is smaller than the table's unit (for example PMC
        // PM25LQ512B, whose 0xD8 erases only 32 KiB).
        if self.chip_erase
            && self.units_cover_whole_chip(units)
            && self.try_erase_chip(cancel, progress)?
        {
            return Ok(());
        }
        self.ensure_unprotected()?;
        let total: u64 = units.iter().map(|u| u.len).sum();
        let mut done = 0u64;
        self.with_write_phase(|this| {
            this.with_address_mode(|this| {
                for unit in units {
                    cancel.checkpoint()?;
                    let opcode = this.opcode_for_erase_size(unit.len).ok_or_else(|| {
                        Error::Unsupported(format!(
                            "no erase opcode for {} byte units on {}",
                            unit.len, this.chip.name
                        ))
                    })?;
                    let cmd = this.command_with_address(opcode, unit.offset);
                    this.write_enable()?;
                    this.prog.spi_transfer(&cmd, 0)?;
                    wait_ready(this.prog, Phase::Erasing, ERASE_TIMEOUT, cancel)?;
                    done += unit.len;
                    progress(Progress::new(Phase::Erasing, done, total));
                }
                Ok(())
            })
        })
    }

    pub fn erase_chip(
        &mut self,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<()> {
        if !self.chip_erase {
            return Err(Error::Unsupported(format!(
                "chip erase is not enabled for {}",
                self.chip.name
            )));
        }
        if self.try_erase_chip(cancel, progress)? {
            return Ok(());
        }
        Err(Error::Unsupported(format!(
            "{} did not accept any chip-erase opcode",
            self.chip.name
        )))
    }

    /// Send the standard chip-erase opcodes and report whether the chip
    /// actually entered a busy erase state. Some parts accept only 0x62
    /// (Atmel/Adesto), some 0x60 (SST25), most 0xC7; an unsupported opcode is
    /// ignored. If none starts an erase, the caller can fall back to block
    /// erase instead of silently reporting success.
    fn try_erase_chip(
        &mut self,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<bool> {
        self.ensure_unprotected()?;
        progress(Progress::new(Phase::Erasing, 0, 1));
        self.with_write_phase(|this| {
            cancel.checkpoint()?;
            this.write_enable()?;
            for opcode in [CMD_CHIP_ERASE_ATMEL, CMD_CHIP_ERASE_ALT, CMD_CHIP_ERASE] {
                this.prog.spi_transfer(&[opcode], 0)?;
            }
            let sr = this.prog.spi_transfer(&[CMD_RDSR1], 1)?;
            let sr = sr.first().copied().unwrap_or(0xFF);
            if sr & 0x01 == 0 {
                return Ok(false);
            }
            wait_ready(this.prog, Phase::Erasing, CHIP_ERASE_TIMEOUT, cancel)?;
            progress(Progress::new(Phase::Erasing, 1, 1));
            Ok(true)
        })
    }

    pub fn erase_map(&self) -> &crate::model::EraseMap {
        &self.erase_map
    }
}

/// Poll SR1 until WIP and EPE are clear. Uses a monotonic deadline and an
/// adaptive backoff instead of fixed sleeps.
pub fn wait_ready(
    prog: &mut dyn Programmer,
    phase: Phase,
    timeout: Duration,
    cancel: &CancelToken,
) -> Result<()> {
    let start = prog.now();
    let initial = prog.status_poll_initial_delay();
    if !initial.is_zero() {
        prog.delay(initial);
    }
    let mut interval = Duration::from_micros(50);
    loop {
        cancel.check()?;
        let sr = prog.spi_transfer(&[CMD_RDSR1], 1)?;
        let sr = sr.first().copied().unwrap_or(0xFF);
        if sr & 0x21 == 0 {
            return Ok(());
        }
        let elapsed = prog.now().saturating_sub(start);
        if elapsed >= timeout {
            return Err(Error::Timeout {
                phase: phase.label(),
                timeout_ms: timeout.as_millis() as u64,
            });
        }
        prog.delay(interval.min(timeout.saturating_sub(elapsed)));
        interval = (interval * 2).min(Duration::from_millis(5));
    }
}
