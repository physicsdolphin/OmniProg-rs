// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared CH341A protocol engine. USB/driver specifics live in a [`Link`].

use super::wire::*;
use omniprog_core::bus::{BusStats, MicrowireRequest, Programmer, ProgrammerInfo};
use omniprog_core::error::{Error, Result};
use std::time::{Duration, Instant};

pub(super) trait Link {
    fn info(&self) -> &ProgrammerInfo;

    /// Send one raw stream packet sequence (e.g. `AB ...`, `AA ...`).
    fn write_raw(&mut self, data: &[u8], stats: &mut BusStats) -> Result<()>;

    /// Read raw bytes from the device IN endpoint.
    fn read_raw(&mut self, len: usize, stats: &mut BusStats) -> Result<Vec<u8>>;

    /// Drain IN responses for one encoded SPI stream. The input contains the
    /// 32-byte leading zero block and `A8 + payload` packets.
    fn spi_pipeline(
        &mut self,
        out_data: &[u8],
        in_len: usize,
        stats: &mut BusStats,
    ) -> Result<Vec<u8>>;
}

pub(super) struct MonoClock {
    start: Instant,
}

impl MonoClock {
    pub(super) fn new() -> Self {
        Self {
            start: Instant::now(),
        }
    }

    fn now(&self) -> Duration {
        self.start.elapsed()
    }

    fn delay(&self, duration: Duration) {
        if duration.is_zero() {
            return;
        }
        let target = Instant::now() + duration;
        if duration >= Duration::from_millis(2) {
            let coarse = duration.saturating_sub(Duration::from_micros(500));
            std::thread::sleep(coarse);
        }
        while Instant::now() < target {
            std::hint::spin_loop();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BusMode {
    None,
    Spi,
    I2c,
    Microwire,
}

/// Transaction-level CH341A implementation shared by all USB driver backends.
pub(super) struct ProtocolCore<L: Link> {
    link: L,
    clock: MonoClock,
    stats: BusStats,
    mode: BusMode,
    uio_state: u8,
}

impl<L: Link> ProtocolCore<L> {
    pub(super) fn new(link: L) -> Self {
        Self {
            link,
            clock: MonoClock::new(),
            stats: BusStats::default(),
            mode: BusMode::None,
            uio_state: 0,
        }
    }

    fn write_raw(&mut self, data: &[u8]) -> Result<()> {
        self.link.write_raw(data, &mut self.stats)
    }

    fn read_raw(&mut self, len: usize) -> Result<Vec<u8>> {
        self.link.read_raw(len, &mut self.stats)
    }

    fn spi_pipeline(&mut self, out_data: &[u8], in_len: usize) -> Result<Vec<u8>> {
        self.link.spi_pipeline(out_data, in_len, &mut self.stats)
    }

    fn ensure_mode(&mut self, mode: BusMode) -> Result<()> {
        if self.mode == mode {
            return Ok(());
        }
        if self.mode == BusMode::Spi {
            self.write_raw(&encode_spi_cs(false))?;
        }
        match mode {
            BusMode::Spi => {
                let cfg = encode_stream_config(SPI_SPEED_CODE);
                self.write_raw(&cfg)?;
                self.write_raw(&encode_spi_cs(false))?;
            }
            BusMode::I2c => {
                let cfg = encode_stream_config(I2C_SPEED_400K);
                self.write_raw(&cfg)?;
            }
            BusMode::Microwire => {
                self.write_raw(&encode_uio_dir(0x3F))?;
                self.uio_state = 0x01; // CS high, clock low
                self.write_raw(&encode_uio_out(self.uio_state))?;
            }
            BusMode::None => {}
        }
        self.mode = mode;
        Ok(())
    }

    fn set_uio(&mut self, bits: u8) -> Result<()> {
        self.uio_state = bits & 0x3F;
        let packet = encode_uio_out(self.uio_state);
        self.write_raw(&packet)
    }

    fn read_uio(&mut self) -> Result<u8> {
        let query = encode_uio_in();
        self.write_raw(&query)?;
        let response = self.read_raw(1)?;
        response
            .first()
            .copied()
            .ok_or_else(|| Error::Protocol("empty UIO input response".into()))
    }

    fn mw_shift_out(&mut self, value: u32, bits: u8) -> Result<()> {
        const CLK: u8 = 0x08;
        const DI: u8 = 0x20;
        for index in (0..bits).rev() {
            let mut state = self.uio_state & !CLK;
            state &= !DI;
            if (value >> index) & 1 != 0 {
                state |= DI;
            }
            self.set_uio(state)?;
            self.clock.delay(Duration::from_micros(1));
            self.stats.delay_us += 1;
            self.set_uio(state | CLK)?;
            self.clock.delay(Duration::from_micros(1));
            self.stats.delay_us += 1;
        }
        let state = self.uio_state & !CLK;
        self.set_uio(state)
    }

    fn mw_shift_in(&mut self, bits: u8) -> Result<u16> {
        const CLK: u8 = 0x08;
        const DO: u8 = 0x80;
        let mut value = 0u16;
        for _ in 0..bits {
            let state = self.uio_state & !CLK;
            self.set_uio(state)?;
            self.clock.delay(Duration::from_micros(1));
            let inputs = self.read_uio()?;
            value = (value << 1) | u16::from(inputs & DO != 0);
            self.set_uio(state | CLK)?;
            self.clock.delay(Duration::from_micros(1));
            self.stats.delay_us += 2;
        }
        let state = self.uio_state & !CLK;
        self.set_uio(state)?;
        Ok(value)
    }

    fn microwire_ready_inner(&mut self) -> Result<bool> {
        // CS high, DI high, clock low; DO goes high when the write cycle ends.
        self.set_uio(0x21)?;
        let inputs = self.read_uio()?;
        Ok(inputs & 0x80 != 0)
    }
}

impl<L: Link> Programmer for ProtocolCore<L> {
    fn info(&self) -> &ProgrammerInfo {
        self.link.info()
    }

    fn spi_transfer(&mut self, write: &[u8], read_len: usize) -> Result<Vec<u8>> {
        self.ensure_mode(BusMode::Spi)?;
        let encoded = encode_spi_stream(write, read_len);
        if encoded.in_len == 0 {
            return Ok(Vec::new());
        }
        self.write_raw(&encode_spi_cs(true))?;
        let result = self.spi_pipeline(&encoded.out, encoded.in_len);
        // Always release CS / tri-state the pins, even if the transaction failed.
        let release = self.write_raw(&encode_spi_cs(false));
        let response = match (result, release) {
            (Err(e), _) => return Err(e),
            (Ok(_), Err(e)) => return Err(e),
            (Ok(r), Ok(())) => r,
        };
        self.stats.transactions += 1;
        self.stats.bytes_out += write.len() as u64;
        self.stats.bytes_in += read_len as u64;
        decode_spi_read(&encoded, &response, read_len)
    }

    fn i2c_write(&mut self, addr7: u8, data: &[u8]) -> Result<()> {
        self.ensure_mode(BusMode::I2c)?;
        let packet = encode_i2c_write(addr7, data)?;
        self.write_raw(&packet)?;
        self.stats.transactions += 1;
        Ok(())
    }

    fn i2c_write_read(&mut self, addr7: u8, write: &[u8], read: &mut [u8]) -> Result<()> {
        self.ensure_mode(BusMode::I2c)?;
        let encoded = encode_i2c_write_read(addr7, write, read.len())?;
        self.write_raw(&encoded.out)?;
        // IMSProg requests size + 4 bytes from the CH341A and uses the first
        // `size` bytes; extra bytes are stream/ACK bookkeeping.
        let response = self.read_raw(encoded.in_len + 4)?;
        if response.len() < encoded.in_len {
            return Err(Error::Protocol(format!(
                "I2C read returned {} bytes, expected {}",
                response.len(),
                encoded.in_len
            )));
        }
        read.copy_from_slice(&response[..encoded.in_len]);
        self.stats.transactions += 1;
        Ok(())
    }

    fn microwire_transfer(&mut self, request: &MicrowireRequest) -> Result<Vec<u16>> {
        self.ensure_mode(BusMode::Microwire)?;
        if request.org_bits != 8 && request.org_bits != 16 {
            return Err(Error::InvalidArgument(format!(
                "unsupported Microwire organization {}",
                request.org_bits
            )));
        }
        if request.address_bits > 16 {
            return Err(Error::InvalidArgument(
                "Microwire address width is too large".into(),
            ));
        }
        let result = (|| -> Result<Vec<u16>> {
            // CS low, clock low.
            self.set_uio(0x00)?;
            self.mw_shift_out(1, 1)?; // start bit
            self.mw_shift_out(u32::from(request.opcode & 0b11), 2)?;
            if request.address_bits > 0 {
                self.mw_shift_out(u32::from(request.address), request.address_bits)?;
            }
            let mut words = Vec::new();
            match request.opcode & 0b11 {
                0b10 => {
                    // Read: one dummy bit, then data words MSB-first.
                    self.mw_shift_out(0, 1)?;
                    for _ in 0..request.read_words {
                        words.push(self.mw_shift_in(request.org_bits)?);
                    }
                }
                0b01 => {
                    for word in &request.write_words {
                        self.mw_shift_out(u32::from(*word), request.org_bits)?;
                    }
                }
                0b11 | 0b00 => {}
                _ => unreachable!(),
            }
            Ok(words)
        })();
        // Leave CS high after every request. For write polling this is the
        // state in which DO reports ready.
        let release = self.set_uio(0x21);
        let words = match (result, release) {
            (Err(e), _) => return Err(e),
            (Ok(_), Err(e)) => return Err(e),
            (Ok(w), Ok(())) => w,
        };
        self.stats.transactions += 1;
        Ok(words)
    }

    fn microwire_ready(&mut self) -> Result<bool> {
        self.ensure_mode(BusMode::Microwire)?;
        self.microwire_ready_inner()
    }

    fn now(&mut self) -> Duration {
        self.clock.now()
    }

    fn delay(&mut self, duration: Duration) {
        self.clock.delay(duration);
        self.stats.delay_us += duration.as_micros() as u64;
    }

    fn stats(&self) -> BusStats {
        self.stats
    }

    fn reset_stats(&mut self) {
        self.stats = BusStats::default();
    }

    fn close(&mut self) -> Result<()> {
        match self.mode {
            BusMode::Spi => {
                self.write_raw(&encode_spi_cs(false))?;
                self.mode = BusMode::None;
                Ok(())
            }
            BusMode::Microwire => {
                self.set_uio(0x01)?;
                self.mode = BusMode::None;
                Ok(())
            }
            _ => Ok(()),
        }
    }
}
