//! 24xx I2C EEPROM protocol (byte/page writes, random/sequential reads).
//!
//! SPDX-License-Identifier: GPL-3.0-or-later
//! Address-layout formulas match IMSProg's `ch34x_i2c.c` (GPL-3.0-or-later).

use crate::bus::Programmer;
use crate::control::{CancelToken, Phase, Progress};
use crate::error::{Error, Result};
use crate::model::{ChipGeometry, ChipSpec, I2cHighAddress};
use crate::range::ByteRange;
use std::time::Duration;

const WRITE_CYCLE_TIMEOUT: Duration = Duration::from_millis(50);

pub struct I2cEeprom<'a> {
    prog: &'a mut dyn Programmer,
    chip: &'a ChipSpec,
    address_bytes: u8,
    page_size: u32,
    mask: u8,
    high_address: I2cHighAddress,
    /// Largest address span that shares one I2C device address.
    bank_size: u64,
}

impl<'a> I2cEeprom<'a> {
    pub fn new(prog: &'a mut dyn Programmer, chip: &'a ChipSpec) -> Result<Self> {
        if !prog.info().capabilities.i2c {
            return Err(Error::Unsupported(format!(
                "{} has no I2C bus",
                prog.info().name
            )));
        }
        let ChipGeometry::I2cEeprom {
            address_bytes,
            page_size,
            device_address_mask,
            high_address,
        } = &chip.geometry
        else {
            return Err(Error::Unsupported(format!(
                "{} is not a 24xx I2C EEPROM",
                chip.name
            )));
        };
        let bank_size = match high_address {
            I2cHighAddress::C1025 => 64 * 1024,
            I2cHighAddress::C515 => 32 * 1024,
            I2cHighAddress::None => chip.size_bytes.max(1),
        };
        if *address_bytes == 0 || !(1..=4096).contains(page_size) {
            return Err(Error::Protocol(format!(
                "invalid I2C geometry for {}",
                chip.name
            )));
        }
        Ok(Self {
            prog,
            chip,
            address_bytes: *address_bytes,
            page_size: *page_size,
            mask: *device_address_mask,
            high_address: *high_address,
            bank_size,
        })
    }

    pub fn page_size(&self) -> u32 {
        self.page_size
    }

    /// 7-bit I2C device address for a byte offset. Mirrors IMSProg's 8-bit
    /// formula (base 0xA0) and then drops the R/W bit.
    pub fn device_address(&self, offset: u64) -> u8 {
        let bank_bits: u8 = match self.high_address {
            I2cHighAddress::C1025 => ((offset >> 14) as u8) & self.mask,
            I2cHighAddress::C515 => ((offset >> 13) as u8) & self.mask,
            I2cHighAddress::None => {
                if self.address_bytes == 1 {
                    ((offset >> 8) as u8) & self.mask
                } else {
                    ((offset >> 16) as u8) & self.mask
                }
            }
        };
        0x50 | bank_bits
    }

    fn word_address(&self, offset: u64) -> Vec<u8> {
        if self.address_bytes == 1 {
            vec![(offset & 0xFF) as u8]
        } else {
            vec![((offset >> 8) & 0xFF) as u8, (offset & 0xFF) as u8]
        }
    }

    pub fn probe(&mut self, addr7: u8) -> Result<bool> {
        self.prog.i2c_probe(addr7)
    }

    pub fn read(
        &mut self,
        range: ByteRange,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<Vec<u8>> {
        range.validate(self.chip.size_bytes, "I2C read")?;
        if range.len == 0 {
            return Ok(Vec::new());
        }
        let mut out = Vec::with_capacity(range.len as usize);
        let mut pos = range.offset;
        let end = range.offset + range.len;
        while pos < end {
            cancel.checkpoint()?;
            let bank_left = self.bank_size - (pos % self.bank_size);
            // CH341A stream transfers hold at most 16 data bytes per I2C command.
            let len = (end - pos).min(bank_left).min(16) as usize;
            let addr = self.device_address(pos);
            let word = self.word_address(pos);
            let mut buf = vec![0u8; len];
            self.prog.i2c_write_read(addr, &word, &mut buf)?;
            out.extend_from_slice(&buf);
            pos += len as u64;
            progress(Progress::new(Phase::Reading, pos - range.offset, range.len));
        }
        Ok(out)
    }

    /// Write `data` at `range.offset`. Pages are never crossed; bytes outside
    /// the requested range are not touched by page writes.
    pub fn write(
        &mut self,
        range: ByteRange,
        data: &[u8],
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<()> {
        range.validate(self.chip.size_bytes, "I2C write")?;
        if data.len() as u64 != range.len {
            return Err(Error::InvalidArgument(format!(
                "I2C write data length {} != range length {}",
                data.len(),
                range.len
            )));
        }
        if range.len == 0 {
            return Ok(());
        }
        let page = u64::from(self.page_size);
        let mut pos = range.offset;
        let mut index = 0usize;
        let end = range.offset + range.len;
        while pos < end {
            cancel.checkpoint()?;
            let page_left = page - (pos % page);
            let bank_left = self.bank_size - (pos % self.bank_size);
            let len = (end - pos).min(page_left).min(bank_left).min(16) as usize;
            let addr = self.device_address(pos);
            let mut packet = self.word_address(pos);
            packet.extend_from_slice(&data[index..index + len]);
            self.prog.i2c_write(addr, &packet)?;
            if self.prog.info().capabilities.i2c_ack_polling {
                wait_ack(self.prog, addr, WRITE_CYCLE_TIMEOUT, cancel)?;
            } else {
                // Conservative fallback for programmers without reliable ACK
                // reporting (CH341A stream mode).
                self.prog.delay(Duration::from_millis(5));
            }
            pos += len as u64;
            index += len;
            progress(Progress::new(
                Phase::Programming,
                pos - range.offset,
                range.len,
            ));
        }
        Ok(())
    }

    pub fn fill(
        &mut self,
        range: ByteRange,
        value: u8,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<()> {
        range.validate(self.chip.size_bytes, "I2C fill")?;
        let data = vec![value; range.len as usize];
        self.write(range, &data, cancel, progress)
    }
}

pub fn wait_ack(
    prog: &mut dyn Programmer,
    addr7: u8,
    timeout: Duration,
    cancel: &CancelToken,
) -> Result<()> {
    let start = prog.now();
    let mut interval = Duration::from_micros(50);
    loop {
        cancel.check()?;
        if prog.i2c_probe(addr7)? {
            return Ok(());
        }
        let elapsed = prog.now().saturating_sub(start);
        if elapsed >= timeout {
            return Err(Error::Timeout {
                phase: "I2C write cycle",
                timeout_ms: timeout.as_millis() as u64,
            });
        }
        prog.delay(interval.min(timeout.saturating_sub(elapsed)));
        interval = (interval * 2).min(Duration::from_millis(2));
    }
}
