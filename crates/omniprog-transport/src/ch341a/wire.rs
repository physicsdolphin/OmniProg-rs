// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure CH341A wire encoding. No USB calls live here.

use omniprog_core::error::{Error, Result};

pub const VID_WCH: u16 = 0x1A86;
pub const PID_CH341A: u16 = 0x5512;
pub const EP_OUT: u8 = 0x02;
pub const EP_IN: u8 = 0x82;

pub const CH341_PACKET_LENGTH: usize = 0x20;
pub const CH341_PAYLOAD_PER_PACKET: usize = CH341_PACKET_LENGTH - 1;

pub const CMD_SPI_STREAM: u8 = 0xA8;
pub const CMD_I2C_STREAM: u8 = 0xAA;
pub const CMD_UIO_STREAM: u8 = 0xAB;

pub const I2C_START: u8 = 0x74;
pub const I2C_STOP: u8 = 0x75;
pub const I2C_OUT: u8 = 0x80;
pub const I2C_IN: u8 = 0xC0;
pub const I2C_SET: u8 = 0x60;
pub const I2C_END: u8 = 0x00;

pub const UIO_IN: u8 = 0x00;
pub const UIO_DIR: u8 = 0x40;
pub const UIO_OUT: u8 = 0x80;
pub const UIO_US: u8 = 0xC0;
pub const UIO_END: u8 = 0x20;

pub const SPI_SPEED_CODE: u8 = 3; // I2C stream bits: 750 kHz / SPI single width
pub const I2C_SPEED_400K: u8 = 2;

/// CH341A's stream engine shifts data LSB-first; SPI flash expects MSB-first.
pub const fn swap_bits(mut x: u8) -> u8 {
    x = ((x >> 1) & 0x55) | ((x << 1) & 0xAA);
    x = ((x >> 2) & 0x33) | ((x << 2) & 0xCC);
    x = ((x >> 4) & 0x0F) | ((x << 4) & 0xF0);
    x
}

/// A complete CH341A SPI stream for one chip-select-framed transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedSpi {
    /// Bytes to send on the bulk OUT endpoint.
    pub out: Vec<u8>,
    /// Bytes the device returns on bulk IN (one per clocked data byte, both
    /// write and read phases). They must be drained even for write-only ops.
    pub in_len: usize,
    /// Offset in the IN stream where the bytes clocked in during the read
    /// phase start.
    pub read_offset: usize,
}

/// Encode one SPI transaction.
///
/// Layout follows the proven CH341A SPI stream framing: one 32-byte leading
/// zero block, then 32-byte packets of `0xA8 + up to 31 payload bytes`. The
/// last packet is transmitted only up to its used payload length.
pub fn encode_spi_stream(write: &[u8], read_len: usize) -> EncodedSpi {
    let total = write.len() + read_len;
    if total == 0 {
        return EncodedSpi {
            out: Vec::new(),
            in_len: 0,
            read_offset: write.len(),
        };
    }
    let mut payload = Vec::with_capacity(total);
    payload.extend(write.iter().map(|b| swap_bits(*b)));
    payload.extend(std::iter::repeat_n(0xFF, read_len));

    let packets = total.div_ceil(CH341_PAYLOAD_PER_PACKET);
    let mut out = vec![0u8; CH341_PACKET_LENGTH];
    for (index, chunk) in payload.chunks(CH341_PAYLOAD_PER_PACKET).enumerate() {
        out.push(CMD_SPI_STREAM);
        out.extend_from_slice(chunk);
        if index + 1 == packets && chunk.len() < CH341_PAYLOAD_PER_PACKET {
            // Nothing after the last used payload byte.
        }
    }
    EncodedSpi {
        out,
        in_len: total,
        read_offset: write.len(),
    }
}

pub fn decode_spi_read(encoded: &EncodedSpi, response: &[u8], read_len: usize) -> Result<Vec<u8>> {
    if response.len() < encoded.read_offset + read_len {
        return Err(Error::Protocol(format!(
            "short CH341A SPI response: {} bytes, need {}",
            response.len(),
            encoded.read_offset + read_len
        )));
    }
    Ok(
        response[encoded.read_offset..encoded.read_offset + read_len]
            .iter()
            .map(|b| swap_bits(*b))
            .collect(),
    )
}

/// UIO stream that asserts chip select and enables the SPI pins, or releases
/// them (CS high) and tri-states the outputs.
pub fn encode_spi_cs(assert_cs: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(9);
    out.push(CMD_UIO_STREAM);
    for _ in 0..5 {
        out.push(UIO_OUT | 0x37);
    }
    out.push(UIO_OUT | 0x36);
    out.push(UIO_DIR | if assert_cs { 0x3F } else { 0x00 });
    out.push(UIO_END);
    out
}

pub fn encode_stream_config(speed_code: u8) -> [u8; 3] {
    [CMD_I2C_STREAM, I2C_SET | (speed_code & 0x07), I2C_END]
}

pub fn encode_uio_dir(mask: u8) -> [u8; 3] {
    [CMD_UIO_STREAM, UIO_DIR | (mask & 0x3F), UIO_END]
}

pub fn encode_uio_out(bits: u8) -> [u8; 3] {
    [CMD_UIO_STREAM, UIO_OUT | (bits & 0x3F), UIO_END]
}

pub fn encode_uio_in() -> [u8; 3] {
    [CMD_UIO_STREAM, UIO_IN, UIO_END]
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedI2c {
    pub out: Vec<u8>,
    pub in_len: usize,
}

/// Write an I2C packet: START, device+W, payload, STOP.
/// `data` already contains the EEPROM word address and data bytes.
pub fn encode_i2c_write(addr7: u8, data: &[u8]) -> Result<Vec<u8>> {
    if data.len() > 24 {
        return Err(Error::InvalidArgument(
            "CH341A I2C stream packet is too long".into(),
        ));
    }
    let total_out = 1 + data.len();
    let mut out = Vec::with_capacity(data.len() + 7);
    out.push(CMD_I2C_STREAM);
    out.push(I2C_START);
    out.push(I2C_OUT | total_out as u8);
    out.push((addr7 << 1) & 0xFE);
    out.extend_from_slice(data);
    out.push(I2C_STOP);
    out.push(I2C_END);
    if out.len() > CH341_PACKET_LENGTH {
        return Err(Error::InvalidArgument(format!(
            "CH341A I2C write packet is {} bytes (max {CH341_PACKET_LENGTH})",
            out.len()
        )));
    }
    Ok(out)
}

/// Read from the current EEPROM word address: START, device+W, word address,
/// repeated START, device+R, read bytes, STOP.
pub fn encode_i2c_write_read(addr7: u8, write: &[u8], read_len: usize) -> Result<EncodedI2c> {
    if read_len == 0 {
        return Ok(EncodedI2c {
            out: encode_i2c_write(addr7, write)?,
            in_len: 0,
        });
    }
    if read_len > 16 {
        return Err(Error::InvalidArgument(
            "CH341A I2C reads are limited to 16 bytes per transaction".into(),
        ));
    }
    let total_out = 1 + write.len();
    let mut out = Vec::with_capacity(20);
    out.push(CMD_I2C_STREAM);
    out.push(I2C_START);
    out.push(I2C_OUT | total_out as u8);
    out.push((addr7 << 1) & 0xFE);
    out.extend_from_slice(write);
    out.push(I2C_START);
    out.push(I2C_OUT | 1);
    out.push((addr7 << 1) | 1);
    if read_len > 1 {
        out.push(I2C_IN | (read_len as u8 - 1));
    }
    out.push(I2C_IN);
    out.push(I2C_STOP);
    out.push(I2C_END);
    if out.len() > CH341_PACKET_LENGTH {
        return Err(Error::InvalidArgument(format!(
            "CH341A I2C read packet is {} bytes (max {CH341_PACKET_LENGTH})",
            out.len()
        )));
    }
    Ok(EncodedI2c {
        out,
        in_len: read_len,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bit_swap_roundtrip() {
        for b in 0u8..=255 {
            assert_eq!(swap_bits(swap_bits(b)), b);
        }
        assert_eq!(swap_bits(0x80), 0x01);
    }

    #[test]
    fn spi_stream_single_packet() {
        let write = [0x9F, 0x00, 0x00];
        let enc = encode_spi_stream(&write, 3);
        assert_eq!(enc.in_len, 6);
        assert_eq!(enc.read_offset, 3);
        assert_eq!(enc.out.len(), 32 + 1 + 6);
        assert!(enc.out[..32].iter().all(|b| *b == 0));
        assert_eq!(enc.out[32], CMD_SPI_STREAM);
        assert_eq!(enc.out[33], swap_bits(0x9F));
        // The remaining read clocks are 0xFF.
        assert!(enc.out[36..].iter().all(|b| *b == 0xFF));
    }

    #[test]
    fn spi_stream_multiple_packets() {
        // 31 bytes payload per packet: 5 + 60 = 65 -> 3 packets (31 + 31 + 3).
        let write = [0x03, 0, 0, 0];
        let enc = encode_spi_stream(&write, 60);
        assert_eq!(enc.out.len(), 32 + 3 + 64);
        assert_eq!(enc.out[32], CMD_SPI_STREAM);
        assert_eq!(enc.out[32 + 32], CMD_SPI_STREAM);
        assert_eq!(enc.out[32 + 64], CMD_SPI_STREAM);
        assert_eq!(enc.out.len(), 32 + 64 + 3);
    }

    #[test]
    fn spi_decode_reads_tail_with_bit_swap() {
        let enc = encode_spi_stream(&[0x03, 0x00, 0x00, 0x00], 2);
        let mut response = vec![0u8; enc.in_len];
        response[4] = swap_bits(0xA5);
        response[5] = swap_bits(0x5A);
        assert_eq!(
            decode_spi_read(&enc, &response, 2).unwrap(),
            vec![0xA5, 0x5A]
        );
    }

    #[test]
    fn i2c_packets_fit_ch341a_limit() {
        let write = encode_i2c_write(0x50, &[0x12, 0x34, 0xAA, 0xBB]).unwrap();
        assert_eq!(write[0..3], [CMD_I2C_STREAM, I2C_START, I2C_OUT | 5]);
        assert_eq!(write[3], 0xA0);
        assert_eq!(*write.last().unwrap(), I2C_END);
        assert!(write.len() <= CH341_PACKET_LENGTH);

        let read = encode_i2c_write_read(0x50, &[0x12, 0x34], 16).unwrap();
        assert_eq!(read.in_len, 16);
        assert!(read.out.len() <= CH341_PACKET_LENGTH);
        assert_eq!(&read.out[read.out.len() - 2..], &[I2C_STOP, I2C_END]);
        assert!(read.out.contains(&(I2C_IN | 15)));
    }

    #[test]
    fn spi_cs_stream_matches_reference_shape() {
        assert_eq!(encode_spi_cs(true)[0], CMD_UIO_STREAM);
        assert_eq!(*encode_spi_cs(true).last().unwrap(), UIO_END);
        assert_eq!(encode_spi_cs(true).len(), 9);
        assert_eq!(encode_spi_cs(false)[7], UIO_DIR);
    }
}
