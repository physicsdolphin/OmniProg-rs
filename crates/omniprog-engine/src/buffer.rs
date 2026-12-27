// SPDX-License-Identifier: GPL-3.0-or-later
//! Revisioned buffer surface.
//!
//! Edits produce [`BufferUpdate`] events carrying only the changed byte ranges
//! ([`BufferPatch`]) plus the new revision. A full [`BufferSnapshot`] is sent
//! when a buffer is (re)created, copied, or explicitly requested.
//!
//! The underlying [`omniprog_core::buffer::DualBuffer`] is still a flat
//! contiguous image; this layer provides the revision/patch contract so the UI
//! never receives a full-image clone per edit. See the crate-level "Known gaps
//! / TODO" documentation for the remaining paged-storage work.

use omniprog_core::image::{FillPattern, ImageLayout};
use omniprog_core::range::ByteRange;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BufferSide {
    Read,
    Write,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BufferPlane {
    Main,
    Spare,
}

/// A single incremental change inside one buffer plane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BufferPatch {
    /// Replace bytes with concrete data.
    Data {
        side: BufferSide,
        plane: BufferPlane,
        offset: u64,
        data: Arc<[u8]>,
    },
    /// Replace a range with a repeated byte value without materializing it.
    Fill {
        side: BufferSide,
        plane: BufferPlane,
        offset: u64,
        len: u64,
        value: u8,
    },
    /// The read-buffer coverage for `range` became stale after a chip
    /// modification. The old bytes are retained for inspection only.
    InvalidateRead { range: ByteRange },
}

impl BufferPatch {
    pub fn data(
        side: BufferSide,
        plane: BufferPlane,
        offset: u64,
        data: impl Into<Vec<u8>>,
    ) -> Self {
        Self::Data {
            side,
            plane,
            offset,
            data: Arc::from(data.into()),
        }
    }

    pub fn fill(side: BufferSide, plane: BufferPlane, offset: u64, len: u64, value: u8) -> Self {
        Self::Fill {
            side,
            plane,
            offset,
            len,
            value,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BufferLayoutInfo {
    pub main_size: u64,
    pub spare_size: u64,
    pub page_size: Option<u32>,
    pub oob_size: Option<u32>,
}

impl From<ImageLayout> for BufferLayoutInfo {
    fn from(layout: ImageLayout) -> Self {
        Self {
            main_size: layout.main_size,
            spare_size: layout.spare_size(),
            page_size: layout.page_size,
            oob_size: layout.oob_size,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ReadBufferSource {
    #[default]
    Blank,
    ChipRead {
        range: ByteRange,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum WriteBufferSource {
    #[default]
    Blank,
    File {
        name: String,
        offset: u64,
    },
    ManualEdit,
    Paste {
        insert: bool,
    },
    Fill {
        pattern: FillPattern,
    },
    CopiedFromRead,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadSideSnapshot {
    pub data: Arc<[u8]>,
    pub spare: Arc<[u8]>,
    pub segments: Vec<ByteRange>,
    pub crc32: u32,
    pub spare_crc32: u32,
    pub source: ReadBufferSource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteSideSnapshot {
    pub data: Arc<[u8]>,
    pub spare: Arc<[u8]>,
    pub segments: Vec<ByteRange>,
    pub written_ranges: Vec<ByteRange>,
    pub spare_edited: bool,
    pub crc32: u32,
    pub spare_crc32: u32,
    pub source: WriteBufferSource,
}

/// Complete buffer image. Sent on creation, whole-buffer replacement or by
/// explicit request; not on every edit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BufferSnapshot {
    pub channel: u8,
    pub revision: u64,
    pub layout: BufferLayoutInfo,
    pub read: ReadSideSnapshot,
    pub write: WriteSideSnapshot,
    pub diff_ranges: Vec<ByteRange>,
    pub diff_bytes: u64,
}

/// Incremental buffer update emitted after an edit, chip read, or read-buffer
/// invalidation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BufferUpdate {
    pub channel: u8,
    pub revision: u64,
    pub patches: Vec<BufferPatch>,
    pub layout: BufferLayoutInfo,
    pub read_segments: Vec<ByteRange>,
    pub write_segments: Vec<ByteRange>,
    pub written_ranges: Vec<ByteRange>,
    pub spare_edited: bool,
    pub read_crc32: u32,
    pub write_crc32: u32,
    pub read_spare_crc32: u32,
    pub write_spare_crc32: u32,
    pub diff_ranges: Vec<ByteRange>,
    pub diff_bytes: u64,
    pub read_source: ReadBufferSource,
    pub write_source: WriteBufferSource,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_info_matches_core_layout() {
        let flat = ImageLayout::flat(4096);
        let info = BufferLayoutInfo::from(flat);
        assert_eq!(info.main_size, 4096);
        assert_eq!(info.spare_size, 0);
        let nand = ImageLayout::with_nand(4096, 1024, 32).unwrap();
        let info = BufferLayoutInfo::from(nand);
        assert_eq!(info.main_size, 4096);
        assert_eq!(info.spare_size, 128);
        assert_eq!(info.page_size, Some(1024));
        assert_eq!(info.oob_size, Some(32));
    }

    #[test]
    fn patches_are_incremental_payloads() {
        let patch = BufferPatch::data(BufferSide::Write, BufferPlane::Main, 8, vec![1, 2, 3]);
        match patch {
            BufferPatch::Data { offset, data, .. } => {
                assert_eq!(offset, 8);
                assert_eq!(&*data, &[1, 2, 3]);
            }
            _ => panic!("expected data patch"),
        }
        let fill = BufferPatch::fill(BufferSide::Write, BufferPlane::Main, 0, 16, 0xFF);
        assert!(matches!(fill, BufferPatch::Fill { len: 16, .. }));
    }
}
