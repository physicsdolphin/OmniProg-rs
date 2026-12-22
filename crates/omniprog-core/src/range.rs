// SPDX-License-Identifier: GPL-3.0-or-later
use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};

/// A byte range in the chip/image address space. `len == 0` is legal and empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ByteRange {
    pub offset: u64,
    pub len: u64,
}

impl ByteRange {
    pub const fn new(offset: u64, len: u64) -> Self {
        Self { offset, len }
    }

    pub const fn full(size: u64) -> Self {
        Self {
            offset: 0,
            len: size,
        }
    }

    pub const fn is_empty(self) -> bool {
        self.len == 0
    }

    pub fn end(self) -> Option<u64> {
        self.offset.checked_add(self.len)
    }

    pub fn validate(self, limit: u64, what: &str) -> Result<Self> {
        let end = self.end().ok_or_else(|| {
            Error::InvalidArgument(format!("{what}: range offset + length overflows u64"))
        })?;
        if end > limit {
            return Err(Error::InvalidArgument(format!(
                "{what}: range 0x{:x}..0x{end:x} exceeds size 0x{limit:x}",
                self.offset
            )));
        }
        Ok(self)
    }

    pub const fn contains(self, offset: u64) -> bool {
        offset >= self.offset && offset - self.offset < self.len
    }

    pub fn intersects(self, other: Self) -> bool {
        if self.len == 0 || other.len == 0 {
            return false;
        }
        match (self.end(), other.end()) {
            (Some(a), Some(b)) => self.offset < b && other.offset < a,
            _ => true,
        }
    }

    pub fn intersection(self, other: Self) -> Option<Self> {
        if !self.intersects(other) {
            return None;
        }
        let start = self.offset.max(other.offset);
        let end = self.end()?.min(other.end()?);
        Some(Self::new(start, end - start))
    }

    /// Merge adjacent/overlapping ranges into a sorted, non-overlapping list.
    pub fn merge(mut ranges: Vec<Self>) -> Vec<Self> {
        ranges.retain(|r| r.len != 0);
        ranges.sort_by_key(|r| r.offset);
        let mut out: Vec<Self> = Vec::with_capacity(ranges.len());
        for r in ranges {
            if let Some(last) = out.last_mut() {
                let last_end = last.offset.saturating_add(last.len);
                if r.offset <= last_end {
                    let new_end = last_end.max(r.offset.saturating_add(r.len));
                    last.len = new_end - last.offset;
                    continue;
                }
            }
            out.push(r);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_adjacent_and_overlapping() {
        let merged = ByteRange::merge(vec![
            ByteRange::new(10, 5),
            ByteRange::new(0, 4),
            ByteRange::new(4, 6),
            ByteRange::new(20, 2),
        ]);
        assert_eq!(merged, vec![ByteRange::new(0, 15), ByteRange::new(20, 2)]);
    }

    #[test]
    fn intersection() {
        let a = ByteRange::new(10, 10);
        let b = ByteRange::new(15, 10);
        assert_eq!(a.intersection(b), Some(ByteRange::new(15, 5)));
        assert_eq!(a.intersection(ByteRange::new(20, 1)), None);
    }
}
