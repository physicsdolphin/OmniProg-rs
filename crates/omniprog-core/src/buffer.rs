// SPDX-License-Identifier: GPL-3.0-or-later
//! Dual read/write buffer architecture.
//!
//! `DualBuffer` keeps two independent images of the same layout:
//!
//! * [`ReadBuffer`] — the data returned by chip read operations. Its contents
//!   can only be changed by [`ProgrammerSession::read`](crate::ProgrammerSession::read)
//!   (or by syncing a successful device write), never by file-loading or
//!   editing APIs.
//! * [`WriteBuffer`] — the user-editable pending-write image. File loading,
//!   fills and direct byte edits go here.
//!
//! Keeping the read snapshot intact while the write buffer is edited enables
//! efficient differential writes: [`DualBuffer::diff`] reports exactly which
//! byte runs differ, and the operation engine only touches the affected
//! erase units/pages/words/blocks.

use crate::error::{Error, Result};
use crate::image::{FilePlacement, FillPattern, Image, ImageLayout, fill_pattern_bytes};
use crate::range::ByteRange;
use std::path::Path;

/// Read-only view of one buffer plane pair (main + optional NAND spare).
macro_rules! impl_image_views {
    ($ty:ident) => {
        impl $ty {
            pub fn layout(&self) -> ImageLayout {
                self.image.layout()
            }

            pub fn main(&self) -> &[u8] {
                self.image.main()
            }

            pub fn spare(&self) -> &[u8] {
                self.image.spare()
            }

            pub fn has_spare(&self) -> bool {
                self.image.has_spare()
            }

            pub fn segments(&self) -> &[ByteRange] {
                self.image.segments()
            }

            pub fn get(&self, offset: u64, len: usize) -> Result<&[u8]> {
                self.image.get(offset, len)
            }

            pub fn read_range(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
                self.image.read_range(offset, len)
            }

            pub fn get_spare(&self, offset: u64, len: usize) -> Result<&[u8]> {
                self.image.get_spare(offset, len)
            }

            /// CRC-32 of the entire main array.
            pub fn crc32(&self) -> u32 {
                self.image.crc32()
            }

            pub fn crc32_range(&self, range: ByteRange) -> Result<u32> {
                self.image.crc32_range(range)
            }

            /// CRC-32 of the NAND spare area (0 for non-NAND layouts).
            pub fn spare_crc32(&self) -> u32 {
                self.image.spare_crc32()
            }

            pub fn save_bin_file(&self, path: &Path, range: ByteRange) -> Result<()> {
                self.image.save_bin_file(path, range)
            }

            pub fn save_file(&self, path: &Path, range: ByteRange, hex: bool) -> Result<()> {
                self.image.save_file(path, range, hex)
            }

            pub fn save_file_padded(
                &self,
                path: &Path,
                range: ByteRange,
                hex: bool,
                fill: u8,
            ) -> Result<()> {
                self.image.save_file_padded(path, range, hex, fill)
            }

            pub fn default_save_range(&self) -> ByteRange {
                self.image.default_save_range()
            }
        }
    };
}

/// Data read back from the chip. Editing APIs are intentionally absent: only
/// the operation engine can update this buffer from device reads.
#[derive(Debug, Clone)]
pub struct ReadBuffer {
    image: Image,
}

impl_image_views!(ReadBuffer);

impl ReadBuffer {
    fn new(layout: ImageLayout) -> Result<Self> {
        Ok(Self {
            image: Image::new(layout)?,
        })
    }

    /// True when `range` is fully covered by ranges populated from the chip.
    pub fn covers(&self, range: ByteRange) -> bool {
        if range.len == 0 {
            return true;
        }
        let Some(end) = range.end() else {
            return false;
        };
        self.image.segments().iter().any(|segment| {
            segment.offset <= range.offset && segment.end().is_some_and(|e| e >= end)
        })
    }

    /// Internal: apply a successful chip read to the read buffer.
    pub(crate) fn apply_read_main(&mut self, offset: u64, data: &[u8]) -> Result<()> {
        self.image.write_range(offset, data)
    }

    /// Internal: apply NAND spare data read from the chip.
    pub(crate) fn apply_read_spare(&mut self, offset: u64, data: &[u8]) -> Result<()> {
        self.image.write_spare(offset, data)
    }
}

/// User-editable pending-write image.
#[derive(Debug, Clone)]
pub struct WriteBuffer {
    image: Image,
    /// Main ranges explicitly edited by the user or loaded from files.
    /// Automatic chip-read synchronization only fills outside these ranges,
    /// so reading a segment never destroys pending target data.
    written: Vec<ByteRange>,
    spare_edited: bool,
}

impl_image_views!(WriteBuffer);

impl WriteBuffer {
    fn new(layout: ImageLayout) -> Result<Self> {
        Ok(Self {
            image: Image::new(layout)?,
            written: Vec::new(),
            spare_edited: false,
        })
    }

    /// Main ranges explicitly written by the user or loaded from a file.
    pub fn written_ranges(&self) -> &[ByteRange] {
        &self.written
    }

    /// True when the NAND spare/OOB plane was explicitly edited.
    pub fn spare_edited(&self) -> bool {
        self.spare_edited
    }

    fn mark_written(&mut self, range: ByteRange) {
        if range.len == 0 {
            return;
        }
        self.written.push(range);
        self.written = ByteRange::merge(std::mem::take(&mut self.written));
    }

    fn subtract_written(&mut self, range: ByteRange) {
        let Some(range_end) = range.end() else {
            return;
        };
        if range.len == 0 {
            return;
        }
        let mut out = Vec::with_capacity(self.written.len() + 1);
        for existing in &self.written {
            let Some(existing_end) = existing.end() else {
                continue;
            };
            if existing_end <= range.offset || existing.offset >= range_end {
                out.push(*existing);
                continue;
            }
            if existing.offset < range.offset {
                out.push(ByteRange::new(
                    existing.offset,
                    range.offset - existing.offset,
                ));
            }
            if existing_end > range_end {
                out.push(ByteRange::new(range_end, existing_end - range_end));
            }
        }
        self.written = ByteRange::merge(out);
    }

    pub fn write_range(&mut self, offset: u64, data: &[u8]) -> Result<()> {
        self.image.write_range(offset, data)?;
        self.mark_written(ByteRange::new(offset, data.len() as u64));
        Ok(())
    }

    pub fn write_spare(&mut self, offset: u64, data: &[u8]) -> Result<()> {
        self.image.write_spare(offset, data)?;
        self.spare_edited = true;
        Ok(())
    }

    /// Fill a main range with a byte and mark it as edited.
    pub fn fill(&mut self, range: ByteRange, value: u8) -> Result<()> {
        self.fill_pattern(range, FillPattern::Byte(value), 0)?;
        Ok(())
    }

    /// Fill a main range using byte, little-endian word or random non-`0xFF`
    /// mode and mark the actually modified span as edited.
    pub fn fill_pattern(
        &mut self,
        range: ByteRange,
        pattern: FillPattern,
        seed: u64,
    ) -> Result<ByteRange> {
        let filled = self.image.fill_pattern(range, pattern, seed)?;
        self.mark_written(filled);
        Ok(filled)
    }

    /// Fill a spare/OOB range using the same pattern modes.
    pub fn fill_spare_pattern(
        &mut self,
        range: ByteRange,
        pattern: FillPattern,
        seed: u64,
    ) -> Result<ByteRange> {
        let filled = fill_pattern_bytes(self.image.spare_mut(), range, pattern, seed)?;
        if filled.len != 0 {
            self.spare_edited = true;
        }
        Ok(filled)
    }

    pub fn load_bin_file(&mut self, path: &Path, offset: u64) -> Result<ByteRange> {
        let range = self.image.load_bin_file(path, offset)?;
        self.mark_written(range);
        Ok(range)
    }

    /// Load BIN or Intel HEX into the write buffer. Returns touched ranges.
    pub fn load_file(&mut self, path: &Path, offset: u64) -> Result<Vec<ByteRange>> {
        let ranges = self.image.load_file(path, offset)?;
        for range in &ranges {
            self.mark_written(*range);
        }
        Ok(ranges)
    }

    /// Load a file at an explicit offset, either overwriting or inserting
    /// (shifting the remaining bytes right and truncating at the buffer end).
    pub fn load_file_at(
        &mut self,
        path: &Path,
        offset: u64,
        insert: bool,
    ) -> Result<FilePlacement> {
        let placement = self.image.load_file_at(path, offset, insert)?;
        for range in &placement.ranges {
            self.mark_written(*range);
        }
        Ok(placement)
    }

    /// Reset the write buffer to the erased state (all 0xFF) and drop its
    /// tracked edit segments.
    pub fn reset(&mut self) -> Result<()> {
        self.image = Image::new(self.image.layout())?;
        self.written.clear();
        self.spare_edited = false;
        Ok(())
    }
}

/// Exact byte-level difference between the read and write buffers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BufferDiff {
    pub range: ByteRange,
    /// Maximal contiguous runs of bytes whose values differ.
    pub changed: Vec<ByteRange>,
    pub changed_bytes: u64,
}

impl BufferDiff {
    pub fn is_empty(&self) -> bool {
        self.changed.is_empty()
    }

    pub fn range_count(&self) -> usize {
        self.changed.len()
    }
}

/// Pair of read and write buffers sharing one layout.
#[derive(Debug, Clone)]
pub struct DualBuffer {
    layout: ImageLayout,
    read: ReadBuffer,
    write: WriteBuffer,
}

impl DualBuffer {
    pub fn new(layout: ImageLayout) -> Result<Self> {
        Ok(Self {
            layout,
            read: ReadBuffer::new(layout)?,
            write: WriteBuffer::new(layout)?,
        })
    }

    pub fn layout(&self) -> ImageLayout {
        self.layout
    }

    /// True when neither plane contains recorded reads, file loads or edits,
    /// so changing the layout cannot lose user-visible data.
    pub fn is_pristine(&self) -> bool {
        self.read.segments().is_empty() && self.write.written.is_empty() && !self.write.spare_edited
    }

    /// Change the shared layout while preserving the leading bytes of both
    /// buffers. Grown regions are filled with 0xFF; truncated parts and their
    /// tracked read/edit ranges are dropped.
    pub fn resize_preserve_prefix(&mut self, layout: ImageLayout) -> Result<()> {
        self.read.image.resize_preserve_prefix(layout)?;
        self.write.image.resize_preserve_prefix(layout)?;
        let mut written = Vec::with_capacity(self.write.written.len());
        for range in &self.write.written {
            let Some(end) = range.end() else {
                continue;
            };
            if range.offset >= layout.main_size {
                continue;
            }
            let end = end.min(layout.main_size);
            if end > range.offset {
                written.push(ByteRange::new(range.offset, end - range.offset));
            }
        }
        self.write.written = ByteRange::merge(written);
        if layout.spare_size() == 0 {
            self.write.spare_edited = false;
        }
        self.layout = layout;
        Ok(())
    }

    /// Immutable access to the chip-read buffer.
    pub fn read_buffer(&self) -> &ReadBuffer {
        &self.read
    }

    /// Immutable access to the pending-write buffer.
    pub fn write_buffer(&self) -> &WriteBuffer {
        &self.write
    }

    /// Mutable access to the pending-write buffer. There is deliberately no
    /// mutable accessor for the read buffer.
    pub fn write_buffer_mut(&mut self) -> &mut WriteBuffer {
        &mut self.write
    }

    /// Copy the entire read buffer (main, spare and tracked segments) into
    /// the write buffer, typically to start an edit session from chip data.
    pub fn copy_read_to_write(&mut self) {
        self.write.image.copy_contents_from(&self.read.image);
        self.write.written.clear();
        self.write.spare_edited = false;
    }

    /// Exchange the read and write buffers. The former read image becomes the
    /// editable write buffer and the former write image becomes the read buffer;
    /// coverage/edit ranges are swapped with the images.
    pub fn swap_read_write(&mut self) {
        let old_write_written = std::mem::take(&mut self.write.written);
        std::mem::swap(&mut self.read.image, &mut self.write.image);
        self.read.image.clear_segments();
        for range in old_write_written {
            self.read.image.mark_segment(range);
        }
        self.write.written = self.write.image.segments().to_vec();
        self.write.spare_edited = false;
    }

    /// Copy the read buffer's main range and spare area into the write buffer.
    /// Used after a successful chip read so the editable buffer stays usable
    /// while the read snapshot remains untouched. This overwrites any explicit
    /// edits inside `range` and clears their write protection.
    pub fn sync_read_to_write_range(&mut self, range: ByteRange) -> Result<()> {
        range.validate(self.layout.main_size, "sync read buffer")?;
        let data = self.read.image.get(range.offset, range.len as usize)?;
        self.write.image.write_range(range.offset, data)?;
        self.write.subtract_written(range);
        if self.layout.spare_size() != 0 {
            self.write.image.copy_spare_from(&self.read.image);
            self.write.spare_edited = false;
        }
        Ok(())
    }

    /// Copy the read buffer's main range into the write buffer, skipping bytes
    /// that were explicitly loaded/edited in the write buffer. Returns the
    /// byte runs that were actually copied. This is used internally by
    /// real-time differential writes (per-segment read): untouched bytes get
    /// the chip baseline while pending target data survives. A standalone
    /// manual "Read" does not call this; it only updates the read buffer.
    pub fn sync_read_to_write_unedited_range(
        &mut self,
        range: ByteRange,
    ) -> Result<Vec<ByteRange>> {
        range.validate(self.layout.main_size, "sync read buffer")?;
        if range.len == 0 {
            return Ok(Vec::new());
        }
        let Some(range_end) = range.end() else {
            return Err(Error::InvalidArgument(
                "sync read buffer: range offset + length overflows u64".into(),
            ));
        };
        let mut gaps = Vec::new();
        let mut cursor = range.offset;
        for written in &self.write.written {
            let Some(written_end) = written.end() else {
                continue;
            };
            if written_end <= cursor {
                continue;
            }
            if written.offset >= range_end {
                break;
            }
            if written.offset > cursor {
                let gap_end = written.offset.min(range_end);
                gaps.push(ByteRange::new(cursor, gap_end - cursor));
            }
            cursor = cursor.max(written_end);
            if cursor >= range_end {
                break;
            }
        }
        if cursor < range_end {
            gaps.push(ByteRange::new(cursor, range_end - cursor));
        }
        for gap in &gaps {
            let data = self.read.image.get(gap.offset, gap.len as usize)?;
            self.write.image.write_range(gap.offset, data)?;
        }
        if self.layout.spare_size() != 0 && !self.write.spare_edited {
            self.write.image.copy_spare_from(&self.read.image);
        }
        Ok(gaps)
    }

    /// Mark a range of the read buffer as stale after a device write/erase.
    /// The bytes are kept for inspection, but differential writes will refuse
    /// to use that range as a baseline until it is read again.
    pub fn invalidate_read(&mut self, range: ByteRange) {
        self.read.image.invalidate_segments(range);
    }

    /// Require that the read buffer covers `range` before using it as a
    /// differential-write baseline.
    pub fn require_read_coverage(&self, range: ByteRange) -> Result<()> {
        range.validate(self.layout.main_size, "differential write")?;
        if !self.read.covers(range) {
            return Err(Error::InvalidArgument(format!(
                "differential write requires the read buffer to cover 0x{:x}..0x{:x}; read the chip range first",
                range.offset,
                range.end().unwrap_or(range.offset)
            )));
        }
        Ok(())
    }

    /// Compute the byte-level difference between the read and write buffers
    /// over `range`.
    pub fn diff(&self, range: ByteRange) -> Result<BufferDiff> {
        range.validate(self.layout.main_size, "buffer diff")?;
        if range.len == 0 {
            return Ok(BufferDiff {
                range,
                changed: Vec::new(),
                changed_bytes: 0,
            });
        }
        let read = self.read.image.get(range.offset, range.len as usize)?;
        let write = self.write.image.get(range.offset, range.len as usize)?;
        let mut changed = Vec::new();
        collect_changed_runs(&mut changed, range.offset, read, write);
        Ok(BufferDiff {
            range,
            changed_bytes: changed.iter().map(|r| r.len).sum(),
            changed,
        })
    }

    /// Compute the difference an automatic differential write will apply over
    /// `range`. Bytes never explicitly loaded or edited in the write buffer are
    /// filled from the chip-read baseline during execution, so they cannot
    /// differ; only `WriteBuffer::written_ranges()` contribute differences.
    /// Requires the read buffer to cover `range`.
    pub fn diff_pending(&self, range: ByteRange) -> Result<BufferDiff> {
        range.validate(self.layout.main_size, "buffer diff")?;
        if range.len == 0 {
            return Ok(BufferDiff {
                range,
                changed: Vec::new(),
                changed_bytes: 0,
            });
        }
        self.require_read_coverage(range)?;
        let mut changed = Vec::new();
        for written in &self.write.written {
            let Some(part) = written.intersection(range) else {
                continue;
            };
            let read = self.read.image.get(part.offset, part.len as usize)?;
            let write = self.write.image.get(part.offset, part.len as usize)?;
            collect_changed_runs(&mut changed, part.offset, read, write);
        }
        let changed = ByteRange::merge(changed);
        let changed_bytes = changed.iter().map(|r| r.len).sum();
        Ok(BufferDiff {
            range,
            changed,
            changed_bytes,
        })
    }

    /// Apply a successful chip read to the read buffer only.
    pub(crate) fn apply_read(
        &mut self,
        range: ByteRange,
        main: &[u8],
        spare: Option<(u64, &[u8])>,
    ) -> Result<()> {
        if main.len() as u64 != range.len {
            return Err(Error::Internal(format!(
                "read data length {} does not match range length {}",
                main.len(),
                range.len
            )));
        }
        self.read.apply_read_main(range.offset, main)?;
        if let Some((offset, data)) = spare
            && !data.is_empty()
        {
            self.read.apply_read_spare(offset, data)?;
        }
        Ok(())
    }
}

fn collect_changed_runs(changed: &mut Vec<ByteRange>, offset: u64, expected: &[u8], actual: &[u8]) {
    debug_assert_eq!(expected.len(), actual.len());
    let mut run_start: Option<usize> = None;
    for (index, (a, b)) in expected.iter().zip(actual.iter()).enumerate() {
        if a != b {
            if run_start.is_none() {
                run_start = Some(index);
            }
        } else if let Some(start) = run_start.take() {
            changed.push(ByteRange::new(
                offset + start as u64,
                (index - start) as u64,
            ));
        }
    }
    if let Some(start) = run_start {
        changed.push(ByteRange::new(
            offset + start as u64,
            (expected.len() - start) as u64,
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_only_affects_write_buffer_and_diff_reports_runs() {
        let layout = ImageLayout::flat(64);
        let mut buffers = DualBuffer::new(layout).unwrap();
        buffers
            .apply_read(ByteRange::new(0, 64), &[0xAA; 64], None)
            .unwrap();
        buffers.copy_read_to_write();
        assert!(buffers.diff(ByteRange::new(0, 64)).unwrap().is_empty());

        buffers
            .write_buffer_mut()
            .write_range(4, &[0xAA, 0xBB, 0xCC])
            .unwrap();
        buffers.write_buffer_mut().write_range(10, &[0x11]).unwrap();
        assert!(buffers.read_buffer().main().iter().all(|b| *b == 0xAA));
        let diff = buffers.diff(ByteRange::new(0, 64)).unwrap();
        assert_eq!(diff.changed_bytes, 3);
        assert_eq!(
            diff.changed,
            vec![ByteRange::new(5, 2), ByteRange::new(10, 1)]
        );
    }

    #[test]
    fn read_coverage_and_invalidation() {
        let layout = ImageLayout::flat(64);
        let mut buffers = DualBuffer::new(layout).unwrap();
        let range = ByteRange::new(8, 16);
        assert!(buffers.require_read_coverage(range).is_err());
        buffers
            .apply_read(ByteRange::new(0, 64), &[0x55; 64], None)
            .unwrap();
        assert!(buffers.require_read_coverage(range).is_ok());
        buffers.invalidate_read(ByteRange::new(12, 4));
        assert!(!buffers.read_buffer().covers(range));
        assert!(buffers.read_buffer().covers(ByteRange::new(0, 12)));
        assert!(buffers.read_buffer().covers(ByteRange::new(16, 48)));
        buffers
            .sync_read_to_write_range(ByteRange::new(0, 64))
            .unwrap();
        assert!(buffers.write_buffer().main().iter().all(|b| *b == 0x55));
    }

    #[test]
    fn selective_sync_preserves_explicit_write_edits() {
        let layout = ImageLayout::flat(64);
        let mut buffers = DualBuffer::new(layout).unwrap();
        buffers
            .apply_read(ByteRange::new(0, 64), &[0xAA; 64], None)
            .unwrap();
        let edit = ByteRange::new(8, 4);
        buffers
            .write_buffer_mut()
            .write_range(edit.offset, &[0x00, 0x11, 0x22, 0x33])
            .unwrap();
        assert_eq!(buffers.write_buffer().written_ranges(), &[edit]);

        let synced = buffers
            .sync_read_to_write_unedited_range(ByteRange::new(0, 64))
            .unwrap();
        assert_eq!(synced, vec![ByteRange::new(0, 8), ByteRange::new(12, 52)]);
        let write = buffers.write_buffer();
        assert_eq!(write.get(0, 8).unwrap(), &[0xAA; 8]);
        assert_eq!(write.get(8, 4).unwrap(), &[0x00, 0x11, 0x22, 0x33]);
        assert_eq!(write.get(12, 52).unwrap(), &[0xAA; 52]);
        assert_eq!(
            buffers.diff(ByteRange::new(0, 64)).unwrap().changed,
            vec![edit]
        );

        // A later chip read refreshes untouched bytes but still preserves target edits.
        buffers
            .apply_read(ByteRange::new(0, 64), &[0x55; 64], None)
            .unwrap();
        let synced = buffers
            .sync_read_to_write_unedited_range(ByteRange::new(0, 64))
            .unwrap();
        assert_eq!(synced, vec![ByteRange::new(0, 8), ByteRange::new(12, 52)]);
        assert_eq!(buffers.write_buffer().get(0, 8).unwrap(), &[0x55; 8]);
        assert_eq!(
            buffers.write_buffer().get(8, 4).unwrap(),
            &[0x00, 0x11, 0x22, 0x33]
        );

        // Unconditional sync overwrites edits and drops their protection marker.
        buffers.sync_read_to_write_range(edit).unwrap();
        assert_eq!(buffers.write_buffer().get(8, 4).unwrap(), &[0x55; 4]);
        assert!(buffers.write_buffer().written_ranges().is_empty());
        assert_eq!(
            buffers.sync_read_to_write_unedited_range(edit).unwrap(),
            vec![edit]
        );

        // Full read-to-write copy also clears explicit edit tracking.
        buffers.write_buffer_mut().write_range(0, &[1]).unwrap();
        buffers.copy_read_to_write();
        assert!(buffers.write_buffer().written_ranges().is_empty());
        assert!(buffers.write_buffer().main().iter().all(|b| *b == 0x55));
    }

    #[test]
    fn resize_preserve_prefix_keeps_prefix_pads_tail_and_clips_ranges() {
        let small = ImageLayout::with_nand(64, 16, 4).unwrap();
        let mut buffers = DualBuffer::new(small).unwrap();
        buffers
            .apply_read(ByteRange::new(0, 64), &[0xAB; 64], Some((0, &[0xCD; 16])))
            .unwrap();
        buffers
            .write_buffer_mut()
            .write_range(40, &[1, 2, 3, 4])
            .unwrap();
        buffers.write_buffer_mut().write_spare(4, &[9, 9]).unwrap();
        assert!(!buffers.is_pristine());

        let big = ImageLayout::with_nand(128, 16, 8).unwrap();
        buffers.resize_preserve_prefix(big).unwrap();
        assert_eq!(buffers.layout(), big);
        assert_eq!(buffers.read_buffer().main().len(), 128);
        assert_eq!(&buffers.read_buffer().main()[..64], &[0xAB; 64]);
        assert!(
            buffers.read_buffer().main()[64..]
                .iter()
                .all(|b| *b == 0xFF)
        );
        assert_eq!(&buffers.read_buffer().spare()[..16], &[0xCD; 16]);
        assert!(
            buffers.read_buffer().spare()[16..]
                .iter()
                .all(|b| *b == 0xFF)
        );
        assert_eq!(
            buffers.read_buffer().segments(),
            &[ByteRange::new(0, 64)],
            "read segments stay within the preserved prefix"
        );
        assert_eq!(buffers.write_buffer().get(40, 4).unwrap(), &[1, 2, 3, 4]);
        assert_eq!(buffers.write_buffer().get_spare(4, 2).unwrap(), &[9, 9]);
        assert_eq!(
            buffers.write_buffer().written_ranges(),
            &[ByteRange::new(40, 4)]
        );

        // Shrinking drops the tail, clips tracked ranges and removes the spare plane.
        let shrunk = ImageLayout::flat(32);
        buffers.resize_preserve_prefix(shrunk).unwrap();
        assert_eq!(buffers.layout(), shrunk);
        assert_eq!(buffers.read_buffer().main(), &[0xAB; 32]);
        assert!(buffers.read_buffer().spare().is_empty());
        assert_eq!(buffers.read_buffer().segments(), &[ByteRange::new(0, 32)]);
        assert!(buffers.write_buffer().written_ranges().is_empty());
        assert!(!buffers.write_buffer().spare_edited());
        assert!(buffers.write_buffer().main().iter().all(|b| *b == 0xFF));
    }
}
