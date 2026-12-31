// SPDX-License-Identifier: GPL-3.0-or-later
//! In-memory programmers. They implement the same transaction-level trait as
//! real transports, so protocol and planner tests exercise real code paths.

use omniprog_core::bus::{
    BusStats, MicrowireRequest, Programmer, ProgrammerCapabilities, ProgrammerInfo,
};
use omniprog_core::error::{Error, Result};
use omniprog_core::model::{ChipGeometry, ChipSpec};
use omniprog_core::security::security_register_profile;
use std::collections::HashSet;
use std::time::Duration;

fn parse_addr(bytes: &[u8], n: usize) -> Result<u64> {
    if bytes.len() < n {
        return Err(Error::Protocol("truncated address".into()));
    }
    let mut addr = 0u64;
    for b in &bytes[..n] {
        addr = (addr << 8) | u64::from(*b);
    }
    Ok(addr)
}

fn reply_from(data: &[u8], read_len: usize) -> Vec<u8> {
    let mut out = vec![0xFFu8; read_len];
    let n = read_len.min(data.len());
    out[..n].copy_from_slice(&data[..n]);
    out
}

pub struct SpiNorModel {
    pub chip: ChipSpec,
    pub memory: Vec<u8>,
    pub status: u8,
    pub sfdp: Option<Vec<u8>>,
    pub security: Vec<Vec<u8>>,
    /// Simulate a chip that ignores the 0x62/0x60/0xC7 chip-erase opcodes.
    pub ignore_chip_erase: bool,
    wel: bool,
    wip_polls: u32,
    four_byte: bool,
    otp_mode: bool,
    bank_register: u8,
}

impl SpiNorModel {
    pub fn new(chip: ChipSpec) -> Self {
        let size = chip.size_bytes as usize;
        let security = security_register_profile(&chip)
            .map(|profile| {
                profile
                    .registers
                    .into_iter()
                    .map(|reg| vec![0xFFu8; reg.size])
                    .collect()
            })
            .unwrap_or_default();
        Self {
            chip,
            memory: vec![0xFF; size],
            status: 0,
            sfdp: None,
            security,
            ignore_chip_erase: false,
            wel: false,
            wip_polls: 0,
            four_byte: false,
            otp_mode: false,
            bank_register: 0,
        }
    }

    pub fn fill_pattern(&mut self) {
        for (i, b) in self.memory.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(31) ^ 0x5A;
        }
        for (reg_index, reg) in self.security.iter_mut().enumerate() {
            for (i, b) in reg.iter_mut().enumerate() {
                *b = ((reg_index as u8 + 1).wrapping_mul(0x53))
                    ^ ((i as u8).wrapping_mul(29))
                    ^ 0x3C;
            }
        }
    }

    fn security_data_for_addr(
        &self,
        address_with_low_zero: u64,
        read_len: usize,
    ) -> Option<Vec<u8>> {
        let profile = security_register_profile(&self.chip)?;
        let reg_addr = u32::try_from(address_with_low_zero >> 8).ok()?;
        let index = profile
            .registers
            .iter()
            .position(|reg| u32::from(reg.address) == reg_addr)?;
        let data = self.security.get(index)?;
        Some(reply_from(data, read_len))
    }

    fn security_cmd_data(&self, write: &[u8], read_len: usize) -> Option<Vec<u8>> {
        let addr_bytes = if self.four_byte { 4 } else { 3 };
        let address = parse_addr(write.get(1..)?, addr_bytes).ok()?;
        self.security_data_for_addr(address, read_len)
    }

    fn status_value(&mut self) -> u8 {
        let busy = self.wip_polls > 0;
        if busy {
            self.wip_polls -= 1;
            if self.wip_polls == 0 {
                self.wel = false;
            }
        }
        self.status | if busy { 0x01 } else { 0 } | if self.wel { 0x02 } else { 0 }
    }

    fn address_bytes(&self) -> usize {
        if self.four_byte { 4 } else { 3 }
    }

    fn parse_addr(&self, write: &[u8]) -> Result<(u64, usize)> {
        let n = self.address_bytes();
        let addr = parse_addr(&write[1..], n)?;
        Ok((addr, 1 + n))
    }

    fn require_wel(&self, op: &str) -> Result<()> {
        if !self.wel {
            return Err(Error::Protocol(format!("{op} without WREN")));
        }
        Ok(())
    }

    fn security_register_for_address(&self, address: u64) -> Option<(usize, usize)> {
        let profile = security_register_profile(&self.chip)?;
        for (index, reg) in profile.registers.iter().enumerate() {
            let base = u64::from(reg.address) << 8;
            if address >= base && address < base + reg.size as u64 {
                return Some((index, (address - base) as usize));
            }
        }
        None
    }

    fn transfer(&mut self, write: &[u8], read_len: usize) -> Result<Vec<u8>> {
        let cmd = *write
            .first()
            .ok_or_else(|| Error::Protocol("empty SPI transaction".into()))?;
        if let Some(profile) = security_register_profile(&self.chip) {
            if profile.opcodes.otp_mode {
                if cmd == profile.opcodes.enter_otp {
                    self.otp_mode = true;
                    return Ok(Vec::new());
                }
                if cmd == profile.opcodes.exit_otp && self.otp_mode {
                    self.otp_mode = false;
                    return Ok(Vec::new());
                }
            }
            let security_access = !profile.opcodes.otp_mode || self.otp_mode;
            if security_access
                && cmd == profile.opcodes.read
                && read_len > 0
                && let Some(data) = self.security_cmd_data(write, read_len)
            {
                return Ok(data);
            }
            if security_access && profile.opcodes.write != 0 && cmd == profile.opcodes.write {
                self.require_wel("security register program")?;
                let (address, used) = self.parse_addr(write)?;
                let data = &write[used..];
                let (index, offset) =
                    self.security_register_for_address(address).ok_or_else(|| {
                        Error::Protocol("security register write address out of range".into())
                    })?;
                let target = &mut self.security[index];
                if offset + data.len() > target.len() {
                    return Err(Error::Protocol(
                        "security register write exceeds register".into(),
                    ));
                }
                for (i, byte) in data.iter().enumerate() {
                    target[offset + i] &= *byte;
                }
                self.wip_polls = 2;
                return Ok(Vec::new());
            }
            if security_access && profile.opcodes.erase != 0 && cmd == profile.opcodes.erase {
                self.require_wel("security register erase")?;
                let (address, _) = self.parse_addr(write)?;
                if let Some((index, _)) = self.security_register_for_address(address) {
                    self.security[index].fill(0xFF);
                } else if profile.erase_all {
                    for reg in &mut self.security {
                        reg.fill(0xFF);
                    }
                } else {
                    return Err(Error::Protocol(
                        "security register erase address out of range".into(),
                    ));
                }
                self.wip_polls = 2;
                return Ok(Vec::new());
            }
        }
        match cmd {
            0x9F => {
                let id = self.chip.jedec_id.unwrap_or([0xFF, 0xFF, 0xFF]);
                Ok(reply_from(&id, read_len))
            }
            0x05 => Ok(reply_from(&[self.status_value()], read_len)),
            0x35 | 0x15 => Ok(reply_from(&[0x00], read_len)),
            0x06 => {
                self.wel = true;
                Ok(Vec::new())
            }
            0x04 => {
                self.wel = false;
                Ok(Vec::new())
            }
            0x01 => {
                self.require_wel("write status")?;
                if write.len() < 2 {
                    return Err(Error::Protocol("truncated status write".into()));
                }
                self.status = write[1];
                self.wip_polls = 1;
                Ok(Vec::new())
            }
            0x03 => {
                let (addr, _) = self.parse_addr(write)?;
                let addr = addr as usize;
                if addr >= self.memory.len() {
                    return Ok(vec![0xFF; read_len]);
                }
                let end = (addr + read_len).min(self.memory.len());
                let mut out = vec![0xFF; read_len];
                out[..end - addr].copy_from_slice(&self.memory[addr..end]);
                Ok(out)
            }
            0x02 => {
                self.require_wel("page program")?;
                let (addr, used) = self.parse_addr(write)?;
                let data = &write[used..];
                let start = addr as usize;
                if start + data.len() > self.memory.len() {
                    return Err(Error::Protocol("page program exceeds chip".into()));
                }
                for (i, byte) in data.iter().enumerate() {
                    self.memory[start + i] &= *byte;
                }
                self.wip_polls = 2;
                Ok(Vec::new())
            }
            0x20 | 0x52 | 0xD8 => {
                self.require_wel("erase")?;
                let default_size = match cmd {
                    0x20 => 4096usize,
                    0x52 => 32768,
                    _ => 65536,
                };
                let (addr, _) = self.parse_addr(write)?;
                let start = addr as usize;
                let size = match &self.chip.geometry {
                    ChipGeometry::SpiNor {
                        erase_map,
                        erase_ops,
                        ..
                    } => match erase_map.unit_at(addr) {
                        Some(unit)
                            if erase_ops
                                .iter()
                                .any(|op| op.size == unit.len && op.opcode == cmd) =>
                        {
                            unit.len as usize
                        }
                        _ => erase_ops
                            .iter()
                            .find(|op| op.opcode == cmd)
                            .map(|op| op.size as usize)
                            .unwrap_or(default_size),
                    },
                    _ => default_size,
                };
                if !start.is_multiple_of(size) || start + size > self.memory.len() {
                    return Err(Error::Protocol(format!(
                        "unaligned erase at 0x{start:x} size 0x{size:x}"
                    )));
                }
                self.memory[start..start + size].fill(0xFF);
                self.wip_polls = 2;
                Ok(Vec::new())
            }
            0xC7 | 0x60 | 0x62 => {
                self.require_wel("chip erase")?;
                if self.ignore_chip_erase {
                    return Ok(Vec::new());
                }
                self.memory.fill(0xFF);
                self.wip_polls = 2;
                Ok(Vec::new())
            }
            0xB7 => {
                self.four_byte = true;
                Ok(Vec::new())
            }
            0xE9 => {
                self.four_byte = false;
                Ok(Vec::new())
            }
            0x17 => {
                if write.len() < 2 {
                    return Err(Error::Protocol("truncated BRWR".into()));
                }
                self.four_byte = write[1] & 0x81 != 0;
                self.bank_register = write[1];
                Ok(Vec::new())
            }
            0x16 => Ok(reply_from(&[self.bank_register], read_len)),
            0xC5 => Ok(Vec::new()),
            0x5A => {
                // SFDP is always addressed with three bytes + one dummy.
                let addr = parse_addr(&write[1..], 3)? as usize;
                let read = match &self.sfdp {
                    Some(sfdp) if addr < sfdp.len() => reply_from(&sfdp[addr..], read_len),
                    _ => vec![0xFF; read_len],
                };
                Ok(read)
            }
            other => Err(Error::Protocol(format!(
                "mock SPI NOR: unsupported command 0x{other:02x}"
            ))),
        }
    }
}

pub struct I2cModel {
    pub chip: ChipSpec,
    pub memory: Vec<u8>,
    address_bytes: u8,
    page_size: u32,
    busy_probes: u32,
    last_pointer: usize,
}

impl I2cModel {
    pub fn new(chip: ChipSpec) -> Self {
        let ChipGeometry::I2cEeprom {
            address_bytes,
            page_size,
            ..
        } = chip.geometry.clone()
        else {
            unreachable!()
        };
        let size = chip.size_bytes as usize;
        Self {
            chip,
            memory: vec![0xFF; size],
            address_bytes,
            page_size,
            busy_probes: 0,
            last_pointer: 0,
        }
    }

    pub fn fill_pattern(&mut self) {
        for (i, b) in self.memory.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(17) ^ 0x3C;
        }
    }

    fn parse_word(&self, data: &[u8]) -> Result<(usize, usize)> {
        let n = self.address_bytes as usize;
        if data.len() < n {
            return Err(Error::Protocol("truncated I2C word address".into()));
        }
        let mut word = 0usize;
        for b in &data[..n] {
            word = (word << 8) | usize::from(*b);
        }
        Ok((word, n))
    }

    fn ack_address(&self, addr7: u8) -> bool {
        addr7 == 0x50
    }

    fn write(&mut self, addr7: u8, data: &[u8]) -> Result<()> {
        if !self.ack_address(addr7) || self.busy_probes > 0 {
            return Err(Error::Protocol("mock I2C NACK".into()));
        }
        if data.is_empty() {
            return Ok(());
        }
        let (word, used) = self.parse_word(data)?;
        let payload = &data[used..];
        if payload.len() > self.page_size as usize {
            return Err(Error::Protocol("mock I2C page overflow".into()));
        }
        let page_start = word / self.page_size as usize * self.page_size as usize;
        let page_end = page_start + self.page_size as usize;
        for (i, b) in payload.iter().enumerate() {
            let mut target = word + i;
            if target >= self.memory.len() {
                return Err(Error::Protocol("mock I2C write exceeds chip".into()));
            }
            // Real EEPROMs wrap within the current page if a write crosses it.
            if target >= page_end {
                target = page_start + (target - page_start) % self.page_size as usize;
            }
            self.memory[target] = *b;
        }
        self.last_pointer = word;
        self.busy_probes = 2;
        Ok(())
    }

    fn read(&mut self, addr7: u8, buf: &mut [u8]) -> Result<()> {
        if !self.ack_address(addr7) || self.busy_probes > 0 {
            return Err(Error::Protocol("mock I2C NACK".into()));
        }
        for (i, b) in buf.iter_mut().enumerate() {
            *b = self
                .memory
                .get(self.last_pointer + i)
                .copied()
                .unwrap_or(0xFF);
        }
        self.last_pointer += buf.len();
        Ok(())
    }

    fn write_read(&mut self, addr7: u8, write: &[u8], read: &mut [u8]) -> Result<()> {
        if !self.ack_address(addr7) || self.busy_probes > 0 {
            return Err(Error::Protocol("mock I2C NACK".into()));
        }
        let (word, _) = self.parse_word(write)?;
        self.last_pointer = word;
        for (i, b) in read.iter_mut().enumerate() {
            *b = self.memory.get(word + i).copied().unwrap_or(0xFF);
        }
        Ok(())
    }

    fn probe(&mut self, addr7: u8) -> bool {
        if !self.ack_address(addr7) {
            return false;
        }
        if self.busy_probes > 0 {
            self.busy_probes -= 1;
            return false;
        }
        true
    }
}

pub struct MicrowireModel {
    pub chip: ChipSpec,
    pub words: Vec<u16>,
    write_enabled: bool,
    ready_polls: u32,
    org_bits: u8,
}

impl MicrowireModel {
    pub fn new(chip: ChipSpec) -> Self {
        let ChipGeometry::Microwire { org_bits, .. } = chip.geometry.clone() else {
            unreachable!()
        };
        let count = (chip.size_bytes / u64::from(org_bits / 8)) as usize;
        Self {
            chip,
            words: vec![u16::MAX; count],
            write_enabled: false,
            ready_polls: 0,
            org_bits,
        }
    }

    pub fn fill_pattern(&mut self) {
        for (i, w) in self.words.iter_mut().enumerate() {
            *w = ((i as u16).wrapping_mul(257)) ^ 0x5AA5;
        }
    }

    fn transfer(&mut self, req: &MicrowireRequest) -> Result<Vec<u16>> {
        let total_words = self.words.len();
        let all_ones = ((1u32 << req.address_bits) - 1) as u16;
        match req.opcode & 0b11 {
            0b00 => {
                if req.address == all_ones {
                    self.write_enabled = true;
                } else if req.address == 0 {
                    self.write_enabled = false;
                }
                Ok(Vec::new())
            }
            0b10 => {
                let start = req.address as usize;
                if start + req.read_words > total_words {
                    return Err(Error::Protocol("mock Microwire read out of range".into()));
                }
                Ok(self.words[start..start + req.read_words].to_vec())
            }
            0b01 => {
                if !self.write_enabled {
                    return Err(Error::Protocol("mock Microwire write without EWEN".into()));
                }
                let start = req.address as usize;
                if start + req.write_words.len() > total_words {
                    return Err(Error::Protocol("mock Microwire write out of range".into()));
                }
                for (i, w) in req.write_words.iter().enumerate() {
                    let mask = if self.org_bits == 16 { 0xFFFF } else { 0x00FF };
                    self.words[start + i] = *w & mask;
                }
                self.ready_polls = 2;
                Ok(Vec::new())
            }
            0b11 => {
                if !self.write_enabled {
                    return Err(Error::Protocol("mock Microwire erase without EWEN".into()));
                }
                let start = req.address as usize;
                if start >= total_words {
                    return Err(Error::Protocol("mock Microwire erase out of range".into()));
                }
                self.words[start] = if self.org_bits == 16 { 0xFFFF } else { 0x00FF };
                self.ready_polls = 2;
                Ok(Vec::new())
            }
            _ => unreachable!(),
        }
    }

    fn ready(&mut self) -> bool {
        if self.ready_polls > 0 {
            self.ready_polls -= 1;
            false
        } else {
            true
        }
    }
}

pub struct SpiNandModel {
    pub chip: ChipSpec,
    pub main: Vec<u8>,
    pub spare: Vec<u8>,
    pub feature: [u8; 256],
    pub ecc_uncorrectable: HashSet<u64>,
    pub ecc_corrected: HashSet<u64>,
    wel: bool,
    busy_polls: u32,
    cache: Vec<u8>,
    load: Vec<u8>,
    active_ecc: u8,
    page_size: usize,
    oob_size: usize,
    pages_per_block: usize,
    page_count: usize,
}

impl SpiNandModel {
    pub fn new(chip: ChipSpec) -> Self {
        let geom = chip.nand_geometry().expect("valid NAND sample");
        let page_size = geom.page_size as usize;
        let oob_size = geom.oob_size as usize;
        let pages_per_block = geom.pages_per_block as usize;
        let page_count = (geom.block_count * u64::from(geom.pages_per_block)) as usize;
        Self {
            main: vec![0xFF; chip.size_bytes as usize],
            spare: vec![0xFF; page_count * oob_size],
            feature: [0u8; 256],
            ecc_uncorrectable: HashSet::new(),
            ecc_corrected: HashSet::new(),
            wel: false,
            busy_polls: 0,
            cache: vec![0xFF; page_size + oob_size],
            load: Vec::new(),
            active_ecc: 0,
            page_size,
            oob_size,
            pages_per_block,
            page_count,
            chip,
        }
    }

    pub fn fill_pattern(&mut self) {
        for (i, b) in self.main.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(29) ^ 0x96;
        }
    }

    pub fn set_bad_block(&mut self, block: u64) {
        let page = block as usize * self.pages_per_block;
        let off = page * self.oob_size;
        self.spare[off] = 0x00;
        self.spare[off + 1] = 0x00;
    }

    fn page_slice(&self, page: usize) -> Result<(usize, usize)> {
        if page >= self.page_count {
            return Err(Error::Protocol(format!(
                "mock NAND page {page} out of range"
            )));
        }
        Ok((page * self.page_size, page * self.oob_size))
    }

    fn status_value(&mut self) -> u8 {
        let busy = self.busy_polls > 0;
        if busy {
            self.busy_polls -= 1;
            if self.busy_polls == 0 {
                self.wel = false;
            }
        }
        let mut value = self.feature[0xC0];
        value = if busy { value | 0x01 } else { value & !0x01 };
        value = (value & !0x30) | (self.active_ecc << 4);
        value
    }

    fn transfer(&mut self, write: &[u8], read_len: usize) -> Result<Vec<u8>> {
        let cmd = *write
            .first()
            .ok_or_else(|| Error::Protocol("empty NAND transaction".into()))?;
        match cmd {
            0x9F => {
                let id = self.chip.jedec_id.unwrap_or([0xFF, 0xFF, 0xFF]);
                Ok(reply_from(&id, read_len))
            }
            0x06 => {
                self.wel = true;
                Ok(Vec::new())
            }
            0x04 => {
                self.wel = false;
                Ok(Vec::new())
            }
            0x0F => {
                let reg = *write
                    .get(1)
                    .ok_or_else(|| Error::Protocol("truncated GET_FEATURE".into()))?;
                let value = if reg == 0xC0 {
                    self.status_value()
                } else {
                    self.feature[reg as usize]
                };
                Ok(reply_from(&[value], read_len))
            }
            0x1F => {
                if write.len() < 3 {
                    return Err(Error::Protocol("truncated SET_FEATURE".into()));
                }
                self.feature[write[1] as usize] = write[2];
                Ok(Vec::new())
            }
            0x13 => {
                let page = parse_addr(&write[1..], 3)? as usize;
                let (main_off, spare_off) = self.page_slice(page)?;
                self.cache[..self.page_size]
                    .copy_from_slice(&self.main[main_off..main_off + self.page_size]);
                self.cache[self.page_size..]
                    .copy_from_slice(&self.spare[spare_off..spare_off + self.oob_size]);
                self.active_ecc = if self.ecc_uncorrectable.contains(&(page as u64)) {
                    2
                } else if self.ecc_corrected.contains(&(page as u64)) {
                    1
                } else {
                    0
                };
                self.busy_polls = 2;
                Ok(Vec::new())
            }
            0x03 => Ok(reply_from(&self.cache, read_len)),
            0x02 => {
                if write.len() < 4 {
                    return Err(Error::Protocol("truncated PROGRAM_LOAD".into()));
                }
                self.load = write[4..].to_vec();
                Ok(Vec::new())
            }
            0x10 => {
                if !self.wel {
                    return Err(Error::Protocol("PROGRAM_EXECUTE without WREN".into()));
                }
                let page = parse_addr(&write[1..], 3)? as usize;
                if self.load.len() != self.page_size + self.oob_size {
                    return Err(Error::Protocol(format!(
                        "PROGRAM_EXECUTE with {} loaded bytes",
                        self.load.len()
                    )));
                }
                let (main_off, spare_off) = self.page_slice(page)?;
                self.main[main_off..main_off + self.page_size]
                    .copy_from_slice(&self.load[..self.page_size]);
                self.spare[spare_off..spare_off + self.oob_size]
                    .copy_from_slice(&self.load[self.page_size..]);
                self.load.clear();
                self.busy_polls = 2;
                Ok(Vec::new())
            }
            0xD8 => {
                if !self.wel {
                    return Err(Error::Protocol("BLOCK_ERASE without WREN".into()));
                }
                let row = parse_addr(&write[1..], 3)? as usize;
                if !row.is_multiple_of(self.pages_per_block) {
                    return Err(Error::Protocol("misaligned BLOCK_ERASE".into()));
                }
                let block = row / self.pages_per_block;
                let first_page = block * self.pages_per_block;
                if first_page >= self.page_count {
                    return Err(Error::Protocol("BLOCK_ERASE out of range".into()));
                }
                let m0 = first_page * self.page_size;
                let m1 = m0 + self.pages_per_block * self.page_size;
                self.main[m0..m1].fill(0xFF);
                let s0 = first_page * self.oob_size;
                let s1 = s0 + self.pages_per_block * self.oob_size;
                self.spare[s0..s1].fill(0xFF);
                self.busy_polls = 2;
                Ok(Vec::new())
            }
            other => Err(Error::Protocol(format!(
                "mock SPI NAND: unsupported command 0x{other:02x}"
            ))),
        }
    }
}

pub enum MockDevice {
    SpiNor(SpiNorModel),
    I2c(I2cModel),
    Microwire(MicrowireModel),
    SpiNand(Box<SpiNandModel>),
}

pub struct MockProgrammer {
    info: ProgrammerInfo,
    pub device: MockDevice,
    clock: Duration,
    stats: BusStats,
}

impl MockProgrammer {
    pub fn for_chip(chip: &ChipSpec) -> Result<Self> {
        let caps = match &chip.geometry {
            ChipGeometry::SpiNor { .. } => ProgrammerCapabilities {
                spi: true,
                i2c: false,
                microwire: false,
                max_spi_hz: 1_600_000,
                i2c_ack_polling: true,
            },
            ChipGeometry::I2cEeprom { .. } => ProgrammerCapabilities {
                spi: false,
                i2c: true,
                microwire: false,
                max_spi_hz: 0,
                i2c_ack_polling: true,
            },
            ChipGeometry::Microwire { .. } => ProgrammerCapabilities {
                spi: false,
                i2c: false,
                microwire: true,
                max_spi_hz: 0,
                i2c_ack_polling: false,
            },
            ChipGeometry::SpiNand { .. } => ProgrammerCapabilities {
                spi: true,
                i2c: false,
                microwire: false,
                max_spi_hz: 1_600_000,
                i2c_ack_polling: false,
            },
            ChipGeometry::SpiEeprom25 { .. }
            | ChipGeometry::SpiEeprom95 { .. }
            | ChipGeometry::DataFlash45 { .. }
            | ChipGeometry::SwdArm { .. } => {
                return Err(Error::Unsupported(format!(
                    "Mock 暂不支持 {}",
                    chip.family.label()
                )));
            }
            ChipGeometry::Unsupported { reason } => {
                return Err(Error::Unsupported(reason.clone()));
            }
        };
        let device = match &chip.geometry {
            ChipGeometry::SpiNor { .. } => MockDevice::SpiNor(SpiNorModel::new(chip.clone())),
            ChipGeometry::I2cEeprom { .. } => MockDevice::I2c(I2cModel::new(chip.clone())),
            ChipGeometry::Microwire { .. } => {
                MockDevice::Microwire(MicrowireModel::new(chip.clone()))
            }
            ChipGeometry::SpiNand { .. } => {
                MockDevice::SpiNand(Box::new(SpiNandModel::new(chip.clone())))
            }
            _ => unreachable!(),
        };
        Ok(Self {
            info: ProgrammerInfo {
                id: "mock".into(),
                name: format!("Mock {}", chip.name),
                detail: "in-memory simulator".into(),
                capabilities: caps,
            },
            device,
            clock: Duration::ZERO,
            stats: BusStats::default(),
        })
    }

    pub fn fill_pattern(&mut self) {
        match &mut self.device {
            MockDevice::SpiNor(m) => m.fill_pattern(),
            MockDevice::I2c(m) => m.fill_pattern(),
            MockDevice::Microwire(m) => m.fill_pattern(),
            MockDevice::SpiNand(m) => m.fill_pattern(),
        }
    }

    pub fn as_spi_nor(&self) -> Option<&SpiNorModel> {
        match &self.device {
            MockDevice::SpiNor(m) => Some(m),
            _ => None,
        }
    }

    pub fn as_spi_nor_mut(&mut self) -> Option<&mut SpiNorModel> {
        match &mut self.device {
            MockDevice::SpiNor(m) => Some(m),
            _ => None,
        }
    }

    pub fn as_i2c(&self) -> Option<&I2cModel> {
        match &self.device {
            MockDevice::I2c(m) => Some(m),
            _ => None,
        }
    }

    pub fn as_i2c_mut(&mut self) -> Option<&mut I2cModel> {
        match &mut self.device {
            MockDevice::I2c(m) => Some(m),
            _ => None,
        }
    }

    pub fn as_microwire(&self) -> Option<&MicrowireModel> {
        match &self.device {
            MockDevice::Microwire(m) => Some(m),
            _ => None,
        }
    }

    pub fn as_microwire_mut(&mut self) -> Option<&mut MicrowireModel> {
        match &mut self.device {
            MockDevice::Microwire(m) => Some(m),
            _ => None,
        }
    }

    pub fn as_spi_nand(&self) -> Option<&SpiNandModel> {
        match &self.device {
            MockDevice::SpiNand(m) => Some(m.as_ref()),
            _ => None,
        }
    }

    pub fn as_spi_nand_mut(&mut self) -> Option<&mut SpiNandModel> {
        match &mut self.device {
            MockDevice::SpiNand(m) => Some(m.as_mut()),
            _ => None,
        }
    }

    fn count(&mut self, out: u64, read: u64, usb: u64) {
        self.stats.transactions += 1;
        self.stats.bytes_out += out;
        self.stats.bytes_in += read;
        if usb > self.stats.usb_transfers {
            self.stats.usb_transfers = usb;
        }
    }
}

impl Programmer for MockProgrammer {
    fn info(&self) -> &ProgrammerInfo {
        &self.info
    }

    fn spi_transfer(&mut self, write: &[u8], read_len: usize) -> Result<Vec<u8>> {
        self.count(write.len() as u64, read_len as u64, 0);
        match &mut self.device {
            MockDevice::SpiNor(m) => m.transfer(write, read_len),
            MockDevice::SpiNand(m) => m.transfer(write, read_len),
            _ => Err(Error::Unsupported("mock device has no SPI bus".into())),
        }
    }

    fn i2c_write(&mut self, addr7: u8, data: &[u8]) -> Result<()> {
        self.count(data.len() as u64, 0, 0);
        match &mut self.device {
            MockDevice::I2c(m) => m.write(addr7, data),
            _ => Err(Error::Unsupported("mock device has no I2C bus".into())),
        }
    }

    fn i2c_read(&mut self, addr7: u8, buf: &mut [u8]) -> Result<()> {
        self.count(0, buf.len() as u64, 0);
        match &mut self.device {
            MockDevice::I2c(m) => m.read(addr7, buf),
            _ => Err(Error::Unsupported("mock device has no I2C bus".into())),
        }
    }

    fn i2c_write_read(&mut self, addr7: u8, write: &[u8], read: &mut [u8]) -> Result<()> {
        self.count(write.len() as u64, read.len() as u64, 0);
        match &mut self.device {
            MockDevice::I2c(m) => m.write_read(addr7, write, read),
            _ => Err(Error::Unsupported("mock device has no I2C bus".into())),
        }
    }

    fn i2c_probe(&mut self, addr7: u8) -> Result<bool> {
        self.count(0, 0, 0);
        match &mut self.device {
            MockDevice::I2c(m) => Ok(m.probe(addr7)),
            _ => Err(Error::Unsupported("mock device has no I2C bus".into())),
        }
    }

    fn microwire_transfer(&mut self, request: &MicrowireRequest) -> Result<Vec<u16>> {
        self.count(0, 0, 0);
        match &mut self.device {
            MockDevice::Microwire(m) => m.transfer(request),
            _ => Err(Error::Unsupported(
                "mock device has no Microwire bus".into(),
            )),
        }
    }

    fn microwire_ready(&mut self) -> Result<bool> {
        match &mut self.device {
            MockDevice::Microwire(m) => Ok(m.ready()),
            _ => Err(Error::Unsupported(
                "mock device has no Microwire bus".into(),
            )),
        }
    }

    fn now(&mut self) -> Duration {
        self.clock
    }

    fn delay(&mut self, duration: Duration) {
        self.clock += duration;
        self.stats.delay_us += duration.as_micros() as u64;
    }

    fn stats(&self) -> BusStats {
        self.stats
    }

    fn reset_stats(&mut self) {
        self.stats = BusStats::default();
    }
}
