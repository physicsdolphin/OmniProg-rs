// SPDX-License-Identifier: GPL-3.0-or-later
//! Dense main-memory image with optional NAND spare area and BIN/Intel HEX/S-record I/O.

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

    /// Change the layout while preserving the leading bytes of both planes.
    /// Newly added bytes are erased (0xFF) and bytes beyond the new size are
    /// dropped; tracked segments are clipped (or removed) accordingly.
    pub fn resize_preserve_prefix(&mut self, layout: ImageLayout) -> Result<()> {
        let main_size = usize::try_from(layout.main_size)
            .map_err(|_| Error::InvalidArgument("image size does not fit usize".into()))?;
        let spare_size = usize::try_from(layout.spare_size())
            .map_err(|_| Error::InvalidArgument("image spare size does not fit usize".into()))?;
        if main_size != self.main.len() {
            let mut main = vec![0xFF; main_size];
            let keep = main_size.min(self.main.len());
            main[..keep].copy_from_slice(&self.main[..keep]);
            self.main = main;
        }
        if spare_size != self.spare.len() {
            let mut spare = vec![0xFF; spare_size];
            let keep = spare_size.min(self.spare.len());
            spare[..keep].copy_from_slice(&self.spare[..keep]);
            self.spare = spare;
        }
        let mut segments = Vec::with_capacity(self.segments.len());
        for segment in &self.segments {
            let Some(end) = segment.end() else {
                continue;
            };
            if segment.offset >= layout.main_size {
                continue;
            }
            let end = end.min(layout.main_size);
            if end > segment.offset {
                segments.push(ByteRange::new(segment.offset, end - segment.offset));
            }
        }
        self.segments = ByteRange::merge(segments);
        self.layout = layout;
        Ok(())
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
        self.fill_pattern(range, FillPattern::Byte(value), 0)?;
        Ok(())
    }

    /// Fill a main range using the vendor-compatible byte, little-endian word
    /// or random non-`0xFF` mode. Returns the exact byte range modified (word
    /// fill aligns the start down to an even address and fills `len / 2` words).
    pub fn fill_pattern(
        &mut self,
        range: ByteRange,
        pattern: FillPattern,
        seed: u64,
    ) -> Result<ByteRange> {
        let range = Self::validate(range, self.layout.main_size)?;
        let filled = fill_pattern_bytes(&mut self.main, range, pattern, seed)?;
        self.mark_segment(filled);
        Ok(filled)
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

    /// Load BIN, Intel HEX, Motorola S-record or ASUS CAP. Returns touched ranges.
    ///
    /// Format selection matches the EZP2025 vendor host where applicable:
    /// `.cap` skips its 2048-byte header, `.eep` sniffs a leading `:`
    /// (Intel HEX) or `S` (S-record) and otherwise loads raw, `.hex` is Intel
    /// HEX, S-record extensions are parsed, and everything else is raw binary.
    pub fn load_file(&mut self, path: &Path, offset: u64) -> Result<Vec<ByteRange>> {
        match read_image_file(path)? {
            ImageFile::Flat(bytes) => {
                let range = ByteRange::new(offset, bytes.len() as u64);
                self.write_range(offset, &bytes)?;
                Ok(vec![range])
            }
            ImageFile::Addressed(segments) => self.apply_segments(&segments),
        }
    }

    /// Place a BIN/HEX/S-record/CAP/EEP file at an explicit buffer offset.
    ///
    /// `overwrite` writes the file data at `offset` (keeping gaps in addressed
    /// files untouched); `insert` shifts the existing tail right by the file's
    /// occupied span, truncating whatever no longer fits at the end of the
    /// fixed-size buffer. Returns the ranges changed and truncation counts.
    pub fn load_file_at(
        &mut self,
        path: &Path,
        offset: u64,
        insert: bool,
    ) -> Result<FilePlacement> {
        let file = read_image_file(path)?;
        self.place_file(&file, offset, insert)
    }

    pub fn place_file(
        &mut self,
        file: &ImageFile,
        offset: u64,
        insert: bool,
    ) -> Result<FilePlacement> {
        let main_size = self.layout.main_size;
        if offset >= main_size {
            return Err(Error::InvalidArgument(format!(
                "offset 0x{offset:X} is outside buffer length 0x{main_size:X}"
            )));
        }
        let (span_start, span_len, data_bytes) = match file {
            ImageFile::Flat(data) => {
                if data.is_empty() {
                    return Err(Error::InvalidArgument("file contains no data".into()));
                }
                (0u64, data.len() as u64, data.len() as u64)
            }
            ImageFile::Addressed(segments) => {
                let mut min = u64::MAX;
                let mut max = 0u64;
                let mut data_bytes = 0u64;
                for segment in segments {
                    if segment.data.is_empty() {
                        continue;
                    }
                    let end = segment
                        .offset
                        .checked_add(segment.data.len() as u64)
                        .ok_or_else(|| Error::InvalidArgument("file address overflow".into()))?;
                    min = min.min(segment.offset);
                    max = max.max(end);
                    data_bytes += segment.data.len() as u64;
                }
                if min == u64::MAX {
                    return Err(Error::InvalidArgument("file contains no data".into()));
                }
                (min, max - min, data_bytes)
            }
        };
        if !insert {
            let end = offset
                .checked_add(span_len)
                .ok_or_else(|| Error::InvalidArgument("offset + file length overflow".into()))?;
            if end > main_size {
                return Err(Error::InvalidArgument(format!(
                    "file range 0x{offset:X}..0x{end:X} exceeds buffer length 0x{main_size:X}"
                )));
            }
            let ranges = match file {
                ImageFile::Flat(data) => {
                    self.write_range(offset, data)?;
                    vec![ByteRange::new(offset, span_len)]
                }
                ImageFile::Addressed(segments) => {
                    let mut ranges = Vec::new();
                    for segment in segments {
                        if segment.data.is_empty() {
                            continue;
                        }
                        let final_offset = offset + (segment.offset - span_start);
                        self.write_range(final_offset, &segment.data)?;
                        ranges.push(ByteRange::new(final_offset, segment.data.len() as u64));
                    }
                    ranges
                }
            };
            return Ok(FilePlacement {
                ranges,
                data_bytes,
                span_len,
                insert: false,
                truncated_tail_bytes: 0,
                truncated_file_bytes: 0,
            });
        }

        let available = main_size - offset;
        let insert_len = span_len.min(available);
        let block = match file {
            ImageFile::Flat(data) => data[..insert_len as usize].to_vec(),
            ImageFile::Addressed(segments) => {
                let mut block = vec![0xFF; insert_len as usize];
                for segment in segments {
                    if segment.data.is_empty() {
                        continue;
                    }
                    let relative = segment.offset - span_start;
                    if relative >= insert_len {
                        continue;
                    }
                    let room = (insert_len - relative) as usize;
                    let take = segment.data.len().min(room);
                    let start = relative as usize;
                    block[start..start + take].copy_from_slice(&segment.data[..take]);
                }
                block
            }
        };
        let start = usize::try_from(offset)
            .map_err(|_| Error::InvalidArgument("offset does not fit usize".into()))?;
        let total_len = usize::try_from(main_size)
            .map_err(|_| Error::InvalidArgument("buffer length does not fit usize".into()))?;
        let mut tail = Vec::with_capacity(total_len - start);
        tail.extend_from_slice(&block);
        tail.extend_from_slice(&self.main[start..total_len - block.len()]);
        self.write_range(offset, &tail)?;
        let truncated_tail_bytes = insert_len;
        let truncated_file_bytes = span_len - insert_len;
        Ok(FilePlacement {
            ranges: vec![ByteRange::new(offset, main_size - offset)],
            data_bytes,
            span_len,
            insert: true,
            truncated_tail_bytes,
            truncated_file_bytes,
        })
    }

    fn apply_segments(&mut self, segments: &[IhexSegment]) -> Result<Vec<ByteRange>> {
        for segment in segments {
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
            .iter()
            .map(|s| ByteRange::new(s.offset, s.data.len() as u64))
            .collect())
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

    /// Save a full-length image where only `range` keeps buffer data and every
    /// other byte is replaced with `fill` (0xFF). HEX output starts at address 0.
    pub fn save_file_padded(
        &self,
        path: &Path,
        range: ByteRange,
        hex: bool,
        fill: u8,
    ) -> Result<()> {
        let range = Self::validate(range, self.layout.main_size)?;
        let start = usize::try_from(range.offset)
            .map_err(|_| Error::InvalidArgument("offset does not fit usize".into()))?;
        let end = start + range.len as usize;
        let mut data = vec![fill; self.main.len()];
        data[start..end].copy_from_slice(&self.main[start..end]);
        if hex {
            fs::write(path, write_ihex(0, &data))?;
        } else {
            fs::write(path, data)?;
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileFormat {
    Binary,
    IntelHex,
    SRecord,
}

/// Parsed contents of a firmware/image file before placement in a buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageFile {
    /// Raw bytes with no inherent address (BIN, CAP payload, raw EEP).
    Flat(Vec<u8>),
    /// Address-carrying format (Intel HEX / S-record).
    Addressed(Vec<IhexSegment>),
}

impl ImageFile {
    pub fn is_addressed(&self) -> bool {
        matches!(self, Self::Addressed(_))
    }

    /// Total bytes actually carrying file data (excluding gaps in addressed files).
    pub fn data_bytes(&self) -> u64 {
        match self {
            Self::Flat(data) => data.len() as u64,
            Self::Addressed(segments) => segments.iter().map(|s| s.data.len() as u64).sum(),
        }
    }

    /// Length of the contiguous block occupied from the lowest to highest address.
    pub fn span_len(&self) -> u64 {
        match self {
            Self::Flat(data) => data.len() as u64,
            Self::Addressed(segments) => {
                let mut min = u64::MAX;
                let mut max = 0u64;
                for segment in segments {
                    if segment.data.is_empty() {
                        continue;
                    }
                    let Some(end) = segment.offset.checked_add(segment.data.len() as u64) else {
                        return 0;
                    };
                    min = min.min(segment.offset);
                    max = max.max(end);
                }
                if min == u64::MAX { 0 } else { max - min }
            }
        }
    }

    pub fn segment_count(&self) -> usize {
        match self {
            Self::Flat(data) => usize::from(!data.is_empty()),
            Self::Addressed(segments) => segments.iter().filter(|s| !s.data.is_empty()).count(),
        }
    }
}

/// Result of placing an image file into a buffer, including insert truncation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilePlacement {
    /// Ranges modified in the destination buffer.
    pub ranges: Vec<ByteRange>,
    /// Bytes of actual file data (excludes gaps in addressed formats).
    pub data_bytes: u64,
    /// Contiguous span inserted (for overwrite, the file's occupied span).
    pub span_len: u64,
    pub insert: bool,
    /// Existing buffer bytes shifted off the end by an insert operation.
    pub truncated_tail_bytes: u64,
    /// Inserted file bytes that did not fit in the remaining buffer space.
    pub truncated_file_bytes: u64,
}

/// Read and decode a BIN, Intel HEX, S-record, ASUS CAP or `.eep` file.
///
/// Format selection matches [`Image::load_file`]: `.cap` skips its 2048-byte
/// header, `.eep` sniffs a leading `:` (Intel HEX) or `S` (S-record) and
/// otherwise loads raw, `.hex` is Intel HEX, S-record extensions are parsed,
/// and everything else is raw binary.
pub fn read_image_file(path: &Path) -> Result<ImageFile> {
    let bytes = fs::read(path)?;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    let (format, bytes): (FileFormat, &[u8]) = match ext.as_str() {
        "cap" => {
            if bytes.len() < 2048 {
                return Err(Error::InvalidArgument(format!(
                    "CAP file is {} bytes, shorter than its 2048-byte header",
                    bytes.len()
                )));
            }
            (FileFormat::Binary, &bytes[2048..])
        }
        "eep" => match bytes.first().copied() {
            Some(b':') => (FileFormat::IntelHex, bytes.as_slice()),
            Some(b'S' | b's') => (FileFormat::SRecord, bytes.as_slice()),
            _ => (FileFormat::Binary, bytes.as_slice()),
        },
        "hex" | "ihex" => (FileFormat::IntelHex, bytes.as_slice()),
        "srec" | "s19" | "s28" | "s37" | "mot" => (FileFormat::SRecord, bytes.as_slice()),
        _ => (FileFormat::Binary, bytes.as_slice()),
    };
    match format {
        FileFormat::IntelHex => {
            let text = std::str::from_utf8(bytes)
                .map_err(|_| Error::InvalidArgument("Intel HEX is not UTF-8/ASCII".into()))?;
            Ok(ImageFile::Addressed(parse_ihex(text)?))
        }
        FileFormat::SRecord => {
            let text = std::str::from_utf8(bytes)
                .map_err(|_| Error::InvalidArgument("S-record is not UTF-8/ASCII".into()))?;
            Ok(ImageFile::Addressed(parse_srec(text)?))
        }
        FileFormat::Binary => Ok(ImageFile::Flat(bytes.to_vec())),
    }
}

/// Write-buffer fill modes aligned with the EZP2025 vendor fill dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FillPattern {
    /// Constant 8-bit value.
    Byte(u8),
    /// Constant 16-bit value written as little-endian words. The start is
    /// aligned down to an even offset and `range.len / 2` words are written,
    /// matching the vendor host's 93-series word-fill behavior.
    Word(u16),
    /// Pseudo-random bytes that are never `0xFF`.
    Random,
}

struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self {
            state: seed.wrapping_add(0x9E37_79B9_7F4A_7C15),
        }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn next_non_ff(&mut self) -> u8 {
        loop {
            let byte = self.next_u64() as u8;
            if byte != 0xFF {
                return byte;
            }
        }
    }
}

/// Apply a [`FillPattern`] to `data` for `range` and return the exact range
/// modified. Used for both main-memory and spare-plane writes.
pub fn fill_pattern_bytes(
    data: &mut [u8],
    range: ByteRange,
    pattern: FillPattern,
    seed: u64,
) -> Result<ByteRange> {
    let range = range.validate(data.len() as u64, "fill")?;
    if range.len == 0 {
        return Ok(range);
    }
    match pattern {
        FillPattern::Byte(value) => {
            let start = range.offset as usize;
            let end = start + range.len as usize;
            data[start..end].fill(value);
            Ok(range)
        }
        FillPattern::Word(value) => {
            let start_aligned = range.offset & !1;
            let words = range.len / 2;
            if words == 0 {
                return Err(Error::InvalidArgument(
                    "word fill requires at least 2 bytes in the range".into(),
                ));
            }
            let filled_len = words * 2;
            let end = start_aligned + filled_len;
            if end > data.len() as u64 {
                return Err(Error::InvalidArgument(format!(
                    "word fill 0x{start_aligned:X}..0x{end:X} exceeds buffer size 0x{:X}",
                    data.len()
                )));
            }
            let start = start_aligned as usize;
            let bytes = value.to_le_bytes();
            for index in 0..words as usize {
                let offset = start + index * 2;
                data[offset..offset + 2].copy_from_slice(&bytes);
            }
            Ok(ByteRange::new(start_aligned, filled_len))
        }
        FillPattern::Random => {
            let start = range.offset as usize;
            let end = start + range.len as usize;
            let mut rng = SplitMix64::new(seed);
            for byte in &mut data[start..end] {
                *byte = rng.next_non_ff();
            }
            Ok(range)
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

/// Parse Motorola S-record (S1/S2/S3 data records, S7/S8/S9 termination,
/// optional S0 header and S5/S6 count records). Contiguous data is merged.
pub fn parse_srec(text: &str) -> Result<Vec<IhexSegment>> {
    let mut segments: Vec<IhexSegment> = Vec::new();
    let mut saw_terminator = false;
    for (line_no, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let line_no = line_no + 1;
        if line.len() < 4 || !line.starts_with('S') && !line.starts_with('s') {
            return Err(Error::InvalidArgument(format!(
                "S-record line {line_no}: invalid record prefix"
            )));
        }
        let kind = line.as_bytes()[1];
        let body = &line[2..];
        if body.len() % 2 != 0 {
            return Err(Error::InvalidArgument(format!(
                "S-record line {line_no}: odd hex digit count"
            )));
        }
        let mut bytes = Vec::with_capacity(body.len() / 2);
        for chunk in body.as_bytes().chunks(2) {
            let s = std::str::from_utf8(chunk).map_err(|_| {
                Error::InvalidArgument(format!("S-record line {line_no}: not ASCII"))
            })?;
            bytes.push(parse_hex_byte(s).ok_or_else(|| {
                Error::InvalidArgument(format!("S-record line {line_no}: invalid hex digit"))
            })?);
        }
        if bytes.is_empty() {
            return Err(Error::InvalidArgument(format!(
                "S-record line {line_no}: missing byte count"
            )));
        }
        let count = bytes[0] as usize;
        if bytes.len() != count + 1 {
            return Err(Error::InvalidArgument(format!(
                "S-record line {line_no}: byte count mismatch"
            )));
        }
        let sum: u8 = bytes.iter().fold(0u8, |acc, b| acc.wrapping_add(*b));
        if sum != 0xFF {
            return Err(Error::InvalidArgument(format!(
                "S-record line {line_no}: checksum mismatch"
            )));
        }
        let address_len = match kind {
            b'0' | b'1' | b'5' | b'9' => 2usize,
            b'2' | b'6' | b'8' => 3,
            b'3' | b'7' => 4,
            _ => {
                return Err(Error::InvalidArgument(format!(
                    "S-record line {line_no}: unsupported record type S{}",
                    kind as char
                )));
            }
        };
        if count < address_len + 1 {
            return Err(Error::InvalidArgument(format!(
                "S-record line {line_no}: record too short"
            )));
        }
        if kind == b'0' || kind == b'5' || kind == b'6' {
            continue;
        }
        if matches!(kind, b'7' | b'8' | b'9') {
            saw_terminator = true;
            break;
        }
        let address_bytes = &bytes[1..1 + address_len];
        let mut address = 0u64;
        for &b in address_bytes {
            address = (address << 8) | u64::from(b);
        }
        let data_end = 1 + address_len + (count - address_len - 1);
        let data = &bytes[1 + address_len..data_end];
        if let Some(last) = segments.last_mut()
            && last.offset + last.data.len() as u64 == address
        {
            last.data.extend_from_slice(data);
            continue;
        }
        segments.push(IhexSegment {
            offset: address,
            data: data.to_vec(),
        });
    }
    if !saw_terminator {
        return Err(Error::InvalidArgument(
            "S-record is missing a termination record (S7/S8/S9)".into(),
        ));
    }
    Ok(segments)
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
    fn srec_parses_s1_s2_s3_and_rejects_bad_checksum() {
        // S1 data at 0x1000: 01 02 03 04
        let parsed = parse_srec("S107100001020304DE\nS9030000FC\n").unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].offset, 0x1000);
        assert_eq!(parsed[0].data, vec![1, 2, 3, 4]);
        // S2 24-bit address
        let parsed = parse_srec("S206123456AABBF8\nS804000000FB\n").unwrap();
        assert_eq!(parsed[0].offset, 0x12_3456);
        assert_eq!(parsed[0].data, vec![0xAA, 0xBB]);
        // S3 32-bit address
        let parsed = parse_srec("S30700123456CCDDB3\nS70500000000FA\n").unwrap();
        assert_eq!(parsed[0].offset, 0x0012_3456);
        assert_eq!(parsed[0].data, vec![0xCC, 0xDD]);
        assert!(parse_srec("S107100001020304DD\nS9030000FC\n").is_err());
        assert!(parse_srec("S107100001020304DE\n").is_err());
    }

    #[test]
    fn fill_patterns_byte_word_and_random() {
        let mut data = vec![0u8; 16];
        let filled =
            fill_pattern_bytes(&mut data, ByteRange::new(1, 3), FillPattern::Byte(0xAA), 0)
                .unwrap();
        assert_eq!(filled, ByteRange::new(1, 3));
        assert_eq!(&data[..5], &[0, 0xAA, 0xAA, 0xAA, 0]);

        let mut data = vec![0u8; 16];
        // Odd start aligns down to 2; 3 bytes -> one little-endian word.
        let filled = fill_pattern_bytes(
            &mut data,
            ByteRange::new(3, 3),
            FillPattern::Word(0x1234),
            0,
        )
        .unwrap();
        assert_eq!(filled, ByteRange::new(2, 2));
        assert_eq!(&data[2..4], &[0x34, 0x12]);
        assert!(
            fill_pattern_bytes(&mut data, ByteRange::new(3, 1), FillPattern::Word(0), 0).is_err()
        );

        let mut data = vec![0u8; 256];
        let filled = fill_pattern_bytes(
            &mut data,
            ByteRange::new(0, 256),
            FillPattern::Random,
            0x1234_5678,
        )
        .unwrap();
        assert_eq!(filled, ByteRange::new(0, 256));
        assert!(data.iter().all(|&b| b != 0xFF));
        assert!(data.windows(2).any(|w| w[0] != w[1]));
    }

    #[test]
    fn load_file_formats_cap_eep_srec_and_hex() {
        let dir = std::env::temp_dir().join(format!("omniprog-image-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let cap_path = dir.join("bios.cap");
        let mut cap = vec![0x55u8; 2048];
        cap.extend_from_slice(b"ABCD");
        fs::write(&cap_path, &cap).unwrap();
        let mut img = Image::new(ImageLayout::flat(16)).unwrap();
        img.load_file(&cap_path, 0).unwrap();
        assert_eq!(&img.main()[..4], b"ABCD");

        let eep_path = dir.join("dump.eep");
        fs::write(&eep_path, b"S1070000DEADBEEFC0\nS9030000FC\n").unwrap();
        let mut img = Image::new(ImageLayout::flat(16)).unwrap();
        img.load_file(&eep_path, 0).unwrap();
        assert_eq!(&img.main()[..4], &[0xDE, 0xAD, 0xBE, 0xEF]);

        let srec_path = dir.join("dump.srec");
        fs::write(&srec_path, b"S1070000DEADBEEFC0\nS9030000FC\n").unwrap();
        let mut img = Image::new(ImageLayout::flat(16)).unwrap();
        img.load_file(&srec_path, 0).unwrap();
        assert_eq!(&img.main()[..4], &[0xDE, 0xAD, 0xBE, 0xEF]);

        let hex_path = dir.join("dump.hex");
        fs::write(&hex_path, b":04000000CAFEBABEBC\n:00000001FF\n").unwrap();
        let mut img = Image::new(ImageLayout::flat(16)).unwrap();
        img.load_file(&hex_path, 0).unwrap();
        assert_eq!(&img.main()[..4], &[0xCA, 0xFE, 0xBA, 0xBE]);

        // Unknown extension is raw binary (vendor behavior), even if it starts with ':'.
        let raw_path = dir.join("dump.dat");
        fs::write(&raw_path, b":04000000CAFEBABEBC\n").unwrap();
        let mut img = Image::new(ImageLayout::flat(64)).unwrap();
        img.load_file(&raw_path, 0).unwrap();
        assert_eq!(img.main()[0], b':');

        let missing_dir = dir.join("nope.cap");
        fs::write(&missing_dir, b"short").unwrap();
        assert!(img.load_file(&missing_dir, 0).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_file_at_overwrites_or_inserts_at_requested_offset() {
        let dir =
            std::env::temp_dir().join(format!("omniprog-image-at-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let bin_path = dir.join("patch.bin");
        fs::write(&bin_path, [0xAA, 0xBB, 0xCC, 0xDD]).unwrap();

        // Overwrite leaves untouched bytes intact.
        let mut img = Image::new(ImageLayout::flat(16)).unwrap();
        img.main_mut().fill(0x55);
        let placed = img.load_file_at(&bin_path, 4, false).unwrap();
        assert!(!placed.insert);
        assert_eq!(placed.data_bytes, 4);
        assert_eq!(placed.span_len, 4);
        assert_eq!(placed.ranges, vec![ByteRange::new(4, 4)]);
        assert_eq!(placed.truncated_tail_bytes, 0);
        assert_eq!(&img.main()[4..8], &[0xAA, 0xBB, 0xCC, 0xDD]);
        assert_eq!(img.main()[3], 0x55);
        assert_eq!(img.main()[8], 0x55);
        assert!(img.load_file_at(&bin_path, 13, false).is_err());

        // Insert shifts the tail right and truncates what no longer fits.
        let mut img = Image::new(ImageLayout::flat(8)).unwrap();
        for (index, byte) in img.main_mut().iter_mut().enumerate() {
            *byte = 0x10 + index as u8;
        }
        let placed = img.load_file_at(&bin_path, 2, true).unwrap();
        assert!(placed.insert);
        assert_eq!(placed.span_len, 4);
        assert_eq!(placed.truncated_tail_bytes, 4);
        assert_eq!(placed.truncated_file_bytes, 0);
        assert_eq!(
            img.main(),
            &[0x10, 0x11, 0xAA, 0xBB, 0xCC, 0xDD, 0x12, 0x13]
        );

        // Inserting near the end clips the file data and drops the old tail.
        let long_path = dir.join("long.bin");
        fs::write(&long_path, [1u8, 2, 3, 4, 5, 6, 7, 8]).unwrap();
        let mut img = Image::new(ImageLayout::flat(6)).unwrap();
        img.main_mut().fill(0x44);
        let placed = img.load_file_at(&long_path, 4, true).unwrap();
        assert_eq!(placed.truncated_tail_bytes, 2);
        assert_eq!(placed.truncated_file_bytes, 6);
        assert_eq!(img.main(), &[0x44, 0x44, 0x44, 0x44, 1, 2]);

        // Address-carrying files are normalized to the requested offset.
        let hex_path = dir.join("segment.hex");
        fs::write(&hex_path, b":02100000AABB89\n:00000001FF\n").unwrap();
        let file = read_image_file(&hex_path).unwrap();
        assert!(file.is_addressed());
        assert_eq!(file.data_bytes(), 2);
        assert_eq!(file.span_len(), 2);
        let mut img = Image::new(ImageLayout::flat(8)).unwrap();
        img.main_mut().fill(0x77);
        let placed = img.load_file_at(&hex_path, 2, false).unwrap();
        assert_eq!(placed.ranges, vec![ByteRange::new(2, 2)]);
        assert_eq!(&img.main()[2..4], &[0xAA, 0xBB]);
        assert_eq!(img.main()[0], 0x77);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_file_padded_fills_outside_range_with_ff() {
        let dir =
            std::env::temp_dir().join(format!("omniprog-image-pad-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut img = Image::new(ImageLayout::flat(8)).unwrap();
        img.write_range(0, &[0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88])
            .unwrap();
        let path = dir.join("padded.bin");
        img.save_file_padded(&path, ByteRange::new(2, 2), false, 0xFF)
            .unwrap();
        assert_eq!(
            fs::read(&path).unwrap(),
            vec![0xFF, 0xFF, 0x33, 0x44, 0xFF, 0xFF, 0xFF, 0xFF]
        );
        let _ = fs::remove_dir_all(&dir);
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
