// SPDX-License-Identifier: GPL-3.0-or-later
//! Dense main-memory image with optional NAND spare area and BIN/Intel HEX I/O.

use crate::error::{Error, Result};
use crate::range::ByteRange;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageLayout {
    pub main_size: u64,
    pub page_size: Option<u32>,
    pub oob_size: Option<u32>,
}

impl ImageLayout {
    pub const fn flat(main_size: u64) -> Self {
        Self {
            main_size,
            page_size: None,
            oob_size: None,
        }
    }

    pub fn with_nand(main_size: u64, page_size: u32, oob_size: u32) -> Result<Self> {
        if page_size == 0 || oob_size == 0 || !main_size.is_multiple_of(u64::from(page_size)) {
            return Err(Error::InvalidArgument(format!(
                "invalid NAND layout: size 0x{main_size:x}, page {page_size}, oob {oob_size}"
            )));
        }
        Ok(Self {
            main_size,
            page_size: Some(page_size),
            oob_size: Some(oob_size),
        })
    }

    pub const fn spare_size(self) -> u64 {
        match (self.page_size, self.oob_size) {
            (Some(page), Some(oob)) if page != 0 => (self.main_size / page as u64) * oob as u64,
            _ => 0,
        }
    }

    pub fn for_chip(chip: &crate::model::ChipSpec) -> Result<Self> {
        match &chip.geometry {
            crate::model::ChipGeometry::SpiNand {
                page_size,
                oob_size,
                ..
            } => Self::with_nand(chip.size_bytes, *page_size, *oob_size),
            _ => Ok(Self::flat(chip.size_bytes)),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Image {
    layout: ImageLayout,
    main: Vec<u8>,
    spare: Vec<u8>,
    /// Ranges loaded from a file or filled by a device read. Kept merged.
    segments: Vec<ByteRange>,
}

impl Image {
    pub fn new(layout: ImageLayout) -> Result<Self> {
        let main_size = usize::try_from(layout.main_size)
            .map_err(|_| Error::InvalidArgument("image size does not fit usize".into()))?;
        let spare_size = usize::try_from(layout.spare_size())
            .map_err(|_| Error::InvalidArgument("spare size does not fit usize".into()))?;
        Ok(Self {
            layout,
            main: vec![0xFF; main_size],
            spare: vec![0xFF; spare_size],
            segments: Vec::new(),
        })
    }

    pub fn layout(&self) -> ImageLayout {
        self.layout
    }

    pub fn main(&self) -> &[u8] {
        &self.main
    }

    pub fn main_mut(&mut self) -> &mut [u8] {
        &mut self.main
    }

    pub fn spare(&self) -> &[u8] {
        &self.spare
    }

    pub fn spare_mut(&mut self) -> &mut [u8] {
        &mut self.spare
    }

    pub fn has_spare(&self) -> bool {
        !self.spare.is_empty()
    }

    pub fn segments(&self) -> &[ByteRange] {
        &self.segments
    }

    pub fn clear_segments(&mut self) {
        self.segments.clear();
    }

    pub fn mark_segment(&mut self, range: ByteRange) {
        if range.len == 0 {
            return;
        }
        self.segments.push(range);
        self.segments = ByteRange::merge(std::mem::take(&mut self.segments));
    }

    /// Remove `range` from the tracked segments, splitting segments that only
    /// partially overlap it. Used to invalidate a read-buffer baseline after
    /// the chip content has been modified.
    pub(crate) fn invalidate_segments(&mut self, range: ByteRange) {
        let Some(range_end) = range.end() else {
            return;
        };
        let mut out = Vec::with_capacity(self.segments.len() + 1);
        for segment in &self.segments {
            let Some(seg_end) = segment.end() else {
                continue;
            };
            if seg_end <= range.offset || segment.offset >= range_end {
                out.push(*segment);
                continue;
            }
            if segment.offset < range.offset {
                out.push(ByteRange::new(
                    segment.offset,
                    range.offset - segment.offset,
                ));
            }
            if seg_end > range_end {
                out.push(ByteRange::new(range_end, seg_end - range_end));
            }
        }
        self.segments = ByteRange::merge(out);
    }

    pub(crate) fn copy_contents_from(&mut self, other: &Image) {
        self.main.copy_from_slice(&other.main);
        self.spare.copy_from_slice(&other.spare);
        self.segments = other.segments.clone();
    }

    pub(crate) fn copy_spare_from(&mut self, other: &Image) {
        self.spare.copy_from_slice(&other.spare);
    }

    fn validate(range: ByteRange, limit: u64) -> Result<ByteRange> {
        range.validate(limit, "image")
    }

    pub fn get(&self, offset: u64, len: usize) -> Result<&[u8]> {
        let range = Self::validate(ByteRange::new(offset, len as u64), self.layout.main_size)?;
        let start = usize::try_from(range.offset)
            .map_err(|_| Error::InvalidArgument("image offset does not fit usize".into()))?;
        Ok(&self.main[start..start + len])
    }

    pub fn read_range(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        Ok(self.get(offset, len)?.to_vec())
    }

    /// CRC-32 of the entire main array.
    pub fn crc32(&self) -> u32 {
        crate::crc32::crc32(&self.main)
    }

    /// CRC-32 of a validated main-memory range.
    pub fn crc32_range(&self, range: ByteRange) -> Result<u32> {
        let len = usize::try_from(range.len)
            .map_err(|_| Error::InvalidArgument("image range does not fit usize".into()))?;
        Ok(crate::crc32::crc32(self.get(range.offset, len)?))
    }

    /// CRC-32 of the NAND spare area (0 for non-NAND layouts).
    pub fn spare_crc32(&self) -> u32 {
        crate::crc32::crc32(&self.spare)
    }

    pub fn write_range(&mut self, offset: u64, data: &[u8]) -> Result<()> {
        let range = Self::validate(
            ByteRange::new(offset, data.len() as u64),
            self.layout.main_size,
        )?;
        let start = usize::try_from(range.offset)
            .map_err(|_| Error::InvalidArgument("image offset does not fit usize".into()))?;
        self.main[start..start + data.len()].copy_from_slice(data);
        self.mark_segment(range);
        Ok(())
    }

    pub fn get_spare(&self, offset: u64, len: usize) -> Result<&[u8]> {
        let range = Self::validate(ByteRange::new(offset, len as u64), self.spare.len() as u64)?;
        let start = usize::try_from(range.offset)
            .map_err(|_| Error::InvalidArgument("spare offset does not fit usize".into()))?;
        Ok(&self.spare[start..start + len])
    }

    pub fn write_spare(&mut self, offset: u64, data: &[u8]) -> Result<()> {
        let range = Self::validate(
            ByteRange::new(offset, data.len() as u64),
            self.spare.len() as u64,
        )?;
        let start = usize::try_from(range.offset)
            .map_err(|_| Error::InvalidArgument("spare offset does not fit usize".into()))?;
        self.spare[start..start + data.len()].copy_from_slice(data);
        Ok(())
    }

    /// Fill a main range with a byte and mark it dirty.
    pub fn fill(&mut self, range: ByteRange, value: u8) -> Result<()> {
        let range = Self::validate(range, self.layout.main_size)?;
        let start = usize::try_from(range.offset)
            .map_err(|_| Error::InvalidArgument("image offset does not fit usize".into()))?;
        let end = start + range.len as usize;
        self.main[start..end].fill(value);
        self.mark_segment(range);
        Ok(())
    }

    pub fn load_bin_file(&mut self, path: &Path, offset: u64) -> Result<ByteRange> {
        let bytes = fs::read(path)?;
        self.write_range(offset, &bytes)?;
        Ok(ByteRange::new(offset, bytes.len() as u64))
    }

    pub fn save_bin_file(&self, path: &Path, range: ByteRange) -> Result<()> {
        let range = Self::validate(range, self.layout.main_size)?;
        let start = usize::try_from(range.offset)
            .map_err(|_| Error::InvalidArgument("image offset does not fit usize".into()))?;
        fs::write(path, &self.main[start..start + range.len as usize])?;
        Ok(())
    }

    /// Load BIN or Intel HEX. Returns the byte ranges touched.
    pub fn load_file(&mut self, path: &Path, offset: u64) -> Result<Vec<ByteRange>> {
        let bytes = fs::read(path)?;
        let is_hex = bytes
            .iter()
            .find(|b| !b.is_ascii_whitespace())
            .is_some_and(|b| *b == b':');
        if is_hex {
            let text = std::str::from_utf8(&bytes)
                .map_err(|_| Error::InvalidArgument("Intel HEX is not UTF-8/ASCII".into()))?;
            let segments = parse_ihex(text)?;
            for segment in &segments {
                let start = usize::try_from(segment.offset)
                    .map_err(|_| Error::InvalidArgument("HEX offset does not fit usize".into()))?;
                let end = start + segment.data.len();
                if end as u64 > self.layout.main_size {
                    return Err(Error::InvalidArgument(format!(
                        "HEX data at 0x{:x} exceeds image size 0x{:x}",
                        segment.offset, self.layout.main_size
                    )));
                }
                self.main[start..end].copy_from_slice(&segment.data);
                self.mark_segment(ByteRange::new(segment.offset, segment.data.len() as u64));
            }
            Ok(segments
                .into_iter()
                .map(|s| ByteRange::new(s.offset, s.data.len() as u64))
                .collect())
        } else {
            let range = ByteRange::new(offset, bytes.len() as u64);
            self.write_range(offset, &bytes)?;
            Ok(vec![range])
        }
    }

    pub fn save_file(&self, path: &Path, range: ByteRange, hex: bool) -> Result<()> {
        let range = Self::validate(range, self.layout.main_size)?;
        if hex {
            let start = usize::try_from(range.offset)
                .map_err(|_| Error::InvalidArgument("offset does not fit usize".into()))?;
            let data = &self.main[start..start + range.len as usize];
            let text = write_ihex(range.offset, data);
            fs::write(path, text)?;
        } else {
            self.save_bin_file(path, range)?;
        }
        Ok(())
    }

    /// Ranges to save by default: loaded segments if any, otherwise whole image.
    pub fn default_save_range(&self) -> ByteRange {
        match self.segments.first() {
            Some(first) if self.segments.len() == 1 => *first,
            _ => ByteRange::new(0, self.layout.main_size),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IhexSegment {
    pub offset: u64,
    pub data: Vec<u8>,
}

fn parse_hex_byte(s: &str) -> Option<u8> {
    u8::from_str_radix(s, 16).ok()
}

/// Parse Intel HEX (I8HEX/I16HEX/I32HEX). Types 03/05 are ignored; 02/04 set
/// the address base. Contiguous data records are merged.
pub fn parse_ihex(text: &str) -> Result<Vec<IhexSegment>> {
    let mut segments: Vec<IhexSegment> = Vec::new();
    let mut upper: u64 = 0;
    let mut saw_eof = false;
    for (line_no, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let line_no = line_no + 1;
        if !line.starts_with(':') {
            return Err(Error::InvalidArgument(format!(
                "Intel HEX line {line_no}: missing ':'"
            )));
        }
        let body = &line[1..];
        if body.len() < 10 || body.len() % 2 != 0 {
            return Err(Error::InvalidArgument(format!(
                "Intel HEX line {line_no}: invalid record length"
            )));
        }
        let mut bytes = Vec::with_capacity(body.len() / 2);
        for chunk in body.as_bytes().chunks(2) {
            let s = std::str::from_utf8(chunk)
                .map_err(|_| Error::InvalidArgument(format!("HEX line {line_no}: not ASCII")))?;
            bytes.push(parse_hex_byte(s).ok_or_else(|| {
                Error::InvalidArgument(format!("HEX line {line_no}: invalid hex digit"))
            })?);
        }
        let count = bytes[0] as usize;
        if bytes.len() != count + 5 {
            return Err(Error::InvalidArgument(format!(
                "Intel HEX line {line_no}: byte count mismatch"
            )));
        }
        let sum: u8 = bytes.iter().fold(0u8, |acc, b| acc.wrapping_add(*b));
        if sum != 0 {
            return Err(Error::InvalidArgument(format!(
                "Intel HEX line {line_no}: checksum mismatch"
            )));
        }
        let address = u16::from_be_bytes([bytes[1], bytes[2]]);
        let record_type = bytes[3];
        let data = &bytes[4..4 + count];
        match record_type {
            0x00 => {
                let offset = upper + u64::from(address);
                if let Some(last) = segments.last_mut()
                    && last.offset + last.data.len() as u64 == offset
                {
                    last.data.extend_from_slice(data);
                    continue;
                }
                segments.push(IhexSegment {
                    offset,
                    data: data.to_vec(),
                });
            }
            0x01 => {
                saw_eof = true;
                break;
            }
            0x02 => {
                if count != 2 {
                    return Err(Error::InvalidArgument(format!(
                        "Intel HEX line {line_no}: bad type 02 record"
                    )));
                }
                upper = u64::from(u16::from_be_bytes([data[0], data[1]])) << 4;
            }
            0x04 => {
                if count != 2 {
                    return Err(Error::InvalidArgument(format!(
                        "Intel HEX line {line_no}: bad type 04 record"
                    )));
                }
                upper = u64::from(u16::from_be_bytes([data[0], data[1]])) << 16;
            }
            0x03 | 0x05 => {}
            other => {
                return Err(Error::InvalidArgument(format!(
                    "Intel HEX line {line_no}: unsupported record type 0x{other:02x}"
                )));
            }
        }
    }
    if !saw_eof {
        return Err(Error::InvalidArgument(
            "Intel HEX is missing EOF record".into(),
        ));
    }
    Ok(segments)
}

fn ihex_record(address: u16, record_type: u8, data: &[u8]) -> String {
    let mut bytes = Vec::with_capacity(data.len() + 5);
    bytes.push(data.len() as u8);
    bytes.extend_from_slice(&address.to_be_bytes());
    bytes.push(record_type);
    bytes.extend_from_slice(data);
    let sum = bytes.iter().fold(0u8, |acc, b| acc.wrapping_add(*b));
    bytes.push(sum.wrapping_neg());
    let mut out = String::with_capacity(1 + bytes.len() * 2 + 1);
    out.push(':');
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02X}");
    }
    out.push('\n');
    out
}

/// Encode a contiguous region as Intel HEX. Addresses above 64 KiB use type 04.
pub fn write_ihex(base: u64, data: &[u8]) -> String {
    let mut out = String::new();
    let mut upper: Option<u16> = None;
    let mut offset = 0usize;
    while offset < data.len() {
        let address = base + offset as u64;
        let high = (address >> 16) as u16;
        if upper != Some(high) || upper.is_none() {
            if high != 0 || upper.is_some() {
                out.push_str(&ihex_record(0, 0x04, &high.to_be_bytes()));
            }
            upper = Some(high);
        }
        // Do not cross a 64 KiB boundary in a single record.
        let low = (address & 0xFFFF) as usize;
        let max_in_line = 16.min(0x10000 - low).min(data.len() - offset);
        out.push_str(&ihex_record(
            low as u16,
            0x00,
            &data[offset..offset + max_in_line],
        ));
        offset += max_in_line;
    }
    out.push_str(":00000001FF\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ihex_roundtrip_crossing_64k() {
        let base = 0x1_FF00u64;
        let data: Vec<u8> = (0..300).map(|i| (i * 7) as u8).collect();
        let text = write_ihex(base, &data);
        let parsed = parse_ihex(&text).unwrap();
        let total: Vec<u8> = parsed.iter().flat_map(|s| s.data.clone()).collect();
        assert_eq!(total, data);
        assert_eq!(parsed[0].offset, base);
    }

    #[test]
    fn ihex_checksum_rejected() {
        // Byte sum is 0x01, so the correct checksum is 0xFF; 0xFE is invalid.
        let err = parse_ihex(":0100000000FE\n:00000001FF\n");
        assert!(err.is_err());
        // Valid record, but the mandatory EOF record is missing.
        let err = parse_ihex(":0100000001FE\n");
        assert!(err.is_err());
    }

    #[test]
    fn nand_spare_layout() {
        let layout = ImageLayout::with_nand(4096 * 4, 4096, 128).unwrap();
        let img = Image::new(layout).unwrap();
        assert_eq!(img.spare().len(), 4 * 128);
    }

    #[test]
    fn image_and_range_crc32() {
        let mut img = Image::new(ImageLayout::flat(16)).unwrap();
        assert_eq!(img.crc32(), crate::crc32::crc32(&[0xFF; 16]));
        img.write_range(4, b"123456789").unwrap();
        assert_eq!(img.crc32_range(ByteRange::new(4, 9)).unwrap(), 0xCBF4_3926);
        assert_eq!(
            img.crc32_range(ByteRange::new(0, 4)).unwrap(),
            crate::crc32::crc32(&[0xFF; 4])
        );
        assert_eq!(img.spare_crc32(), 0);
        assert!(
            img.crc32_range(ByteRange::new(12, 8)).is_err(),
            "out-of-bounds range must be rejected"
        );
    }
}
