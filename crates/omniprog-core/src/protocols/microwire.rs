//! 93xx Microwire EEPROM protocol. Transports batch the bit sequence; this
//! module issues word-addressed READ/WRITE/ERASE/EWEN/EWDS requests.
//!
//! SPDX-License-Identifier: GPL-3.0-or-later

use crate::bus::{MicrowireRequest, Programmer};
use crate::control::{CancelToken, Phase, Progress};
use crate::error::{Error, Result};
use crate::model::{ChipGeometry, ChipSpec};
use crate::range::ByteRange;
use std::time::Duration;

const WRITE_TIMEOUT: Duration = Duration::from_millis(50);

pub struct Microwire<'a> {
    prog: &'a mut dyn Programmer,
    chip: &'a ChipSpec,
    org_bits: u8,
    address_bits: u8,
    word_bytes: u64,
    word_count: u64,
}

impl<'a> Microwire<'a> {
    pub fn new(prog: &'a mut dyn Programmer, chip: &'a ChipSpec) -> Result<Self> {
        if !prog.info().capabilities.microwire {
            return Err(Error::Unsupported(format!(
                "{} has no Microwire bus",
                prog.info().name
            )));
        }
        let ChipGeometry::Microwire {
            org_bits,
            address_bits,
        } = &chip.geometry
        else {
            return Err(Error::Unsupported(format!(
                "{} is not a Microwire EEPROM",
                chip.name
            )));
        };
        if *org_bits != 8 && *org_bits != 16 {
            return Err(Error::Protocol(format!(
                "invalid Microwire organization {org_bits}"
            )));
        }
        if *address_bits == 0 || *address_bits > 16 {
            return Err(Error::Protocol(format!(
                "invalid Microwire address width {address_bits}"
            )));
        }
        let word_bytes = u64::from(*org_bits / 8);
        if chip.size_bytes == 0 || !chip.size_bytes.is_multiple_of(word_bytes) {
            return Err(Error::Protocol(format!(
                "Microwire size 0x{:x} is not a whole number of words",
                chip.size_bytes
            )));
        }
        Ok(Self {
            prog,
            chip,
            org_bits: *org_bits,
            address_bits: *address_bits,
            word_bytes,
            word_count: chip.size_bytes / word_bytes,
        })
    }

    pub fn org_bits(&self) -> u8 {
        self.org_bits
    }

    pub fn address_bits(&self) -> u8 {
        self.address_bits
    }

    pub fn word_bytes(&self) -> u64 {
        self.word_bytes
    }

    pub fn word_count(&self) -> u64 {
        self.word_count
    }

    fn validate_words(&self, start_word: u64, count: u64) -> Result<()> {
        let limit = self.word_count.min(1u64 << self.address_bits);
        let end = start_word
            .checked_add(count)
            .ok_or_else(|| Error::InvalidArgument("Microwire word range overflows".into()))?;
        if end > limit {
            return Err(Error::InvalidArgument(format!(
                "Microwire words 0x{start_word:x}..0x{end:x} exceed device limit 0x{limit:x}"
            )));
        }
        Ok(())
    }

    fn request(&self, opcode: u8, address: u16) -> MicrowireRequest {
        MicrowireRequest {
            org_bits: self.org_bits,
            address_bits: self.address_bits,
            opcode,
            address,
            write_words: Vec::new(),
            read_words: 0,
        }
    }

    pub fn read_words(
        &mut self,
        start_word: u64,
        count: u64,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<Vec<u16>> {
        self.validate_words(start_word, count)?;
        if count == 0 {
            return Ok(Vec::new());
        }
        let mut out = Vec::with_capacity(count as usize);
        let mut done = 0u64;
        const CHUNK_WORDS: u64 = 1024;
        while done < count {
            cancel.checkpoint()?;
            let now = (count - done).min(CHUNK_WORDS);
            let req = MicrowireRequest::read(
                self.org_bits,
                self.address_bits,
                (start_word + done) as u16,
                now as usize,
            );
            let words = self.prog.microwire_transfer(&req)?;
            if words.len() != now as usize {
                return Err(Error::Protocol(format!(
                    "Microwire read returned {} words, expected {now}",
                    words.len()
                )));
            }
            out.extend_from_slice(&words);
            done += now;
            progress(Progress::new(Phase::Reading, done, count));
        }
        Ok(out)
    }

    /// Read an arbitrary byte range. Partial words are returned in full and
    /// sliced to the requested bytes.
    pub fn read_bytes(
        &mut self,
        range: ByteRange,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<Vec<u8>> {
        range.validate(self.chip.size_bytes, "Microwire read")?;
        if range.len == 0 {
            return Ok(Vec::new());
        }
        let wb = self.word_bytes;
        let start = range.offset / wb * wb;
        let end = (range.offset + range.len).div_ceil(wb) * wb;
        let words = self.read_words(start / wb, (end - start) / wb, cancel, progress)?;
        let mut bytes = Vec::with_capacity(words.len() * wb as usize);
        for word in words {
            if wb == 1 {
                bytes.push((word & 0xFF) as u8);
            } else {
                bytes.push((word & 0xFF) as u8);
                bytes.push((word >> 8) as u8);
            }
        }
        let from = (range.offset - start) as usize;
        Ok(bytes[from..from + range.len as usize].to_vec())
    }

    pub fn enable_write(&mut self, enable: bool) -> Result<()> {
        let all_ones = ((1u32 << self.address_bits) - 1) as u16;
        // EWEN = opcode 00 with all address bits set; EWDS = opcode 00 with
        // all address bits clear.
        let req = self.request(0b00, if enable { all_ones } else { 0 });
        self.prog.microwire_transfer(&req)?;
        self.prog.delay(Duration::from_millis(1));
        Ok(())
    }

    pub fn write_words(
        &mut self,
        start_word: u64,
        words: &[u16],
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<()> {
        self.validate_words(start_word, words.len() as u64)?;
        if words.is_empty() {
            return Ok(());
        }
        self.enable_write(true)?;
        let total = words.len() as u64;
        for (index, word) in words.iter().enumerate() {
            cancel.checkpoint()?;
            let mut req = MicrowireRequest::write(
                self.org_bits,
                self.address_bits,
                (start_word + index as u64) as u16,
                vec![*word],
            );
            // Keep the request address in bounds (validated above).
            req.read_words = 0;
            self.prog.microwire_transfer(&req)?;
            wait_ready(self.prog, WRITE_TIMEOUT, cancel)?;
            progress(Progress::new(Phase::Programming, index as u64 + 1, total));
        }
        self.enable_write(false)?;
        Ok(())
    }

    pub fn erase_words(
        &mut self,
        start_word: u64,
        count: u64,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<()> {
        self.validate_words(start_word, count)?;
        if count == 0 {
            return Ok(());
        }
        self.enable_write(true)?;
        for index in 0..count {
            cancel.checkpoint()?;
            // ERASE opcode is 11.
            let req = self.request(0b11, (start_word + index) as u16);
            self.prog.microwire_transfer(&req)?;
            wait_ready(self.prog, WRITE_TIMEOUT, cancel)?;
            progress(Progress::new(Phase::Erasing, index + 1, count));
        }
        self.enable_write(false)?;
        Ok(())
    }
}

pub fn wait_ready(
    prog: &mut dyn Programmer,
    timeout: Duration,
    cancel: &CancelToken,
) -> Result<()> {
    let start = prog.now();
    let mut interval = Duration::from_micros(20);
    loop {
        cancel.check()?;
        if prog.microwire_ready()? {
            return Ok(());
        }
        let elapsed = prog.now().saturating_sub(start);
        if elapsed >= timeout {
            return Err(Error::Timeout {
                phase: "Microwire write cycle",
                timeout_ms: timeout.as_millis() as u64,
            });
        }
        prog.delay(interval.min(timeout.saturating_sub(elapsed)));
        interval = (interval * 2).min(Duration::from_millis(2));
    }
}
