// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared `.iap` firmware package validation/extraction for XTW-5 and XTW-3.
//!
//! Both vendor updaters use the same container layout:
//! - bytes 0..1: signature `0x03 0x69`
//! - byte 6: directory entry count
//! - byte 7: reserved header size in 2 KiB units
//! - entries at 0x80, 32 bytes each: 16-byte NUL-terminated name,
//!   big-endian 24-bit payload offset at +26 and length at +29
//!
//! Only the `iap.bin` payload is uploaded; it is padded with 0xFF to
//! 1024-byte blocks. Malformed containers are rejected before any device I/O.

use omniprog_core::error::{Error, Result};
use std::path::Path;

pub(crate) const IAP_BLOCK_SIZE: usize = 1024;

/// Require the selected firmware update file to use the `.iap` extension
/// (case-insensitive).
pub(crate) fn ensure_iap_extension(path: &Path) -> Result<()> {
    let valid = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("iap"));
    if valid {
        Ok(())
    } else {
        Err(Error::InvalidArgument(format!(
            "固件更新文件必须使用 .iap 扩展名: {}",
            path.display()
        )))
    }
}

/// Validate an `.iap` container and return its `iap.bin` payload padded with
/// 0xFF to 1024-byte blocks.
pub(crate) fn extract_iap_payload(container: &[u8]) -> Result<Vec<u8>> {
    if container.len() < 0x80 || container[0] != 0x03 || container[1] != 0x69 {
        return Err(Error::InvalidArgument(
            "不是有效的 .iap 固件包（文件头无效）".into(),
        ));
    }
    let entries = usize::from(container[6]);
    let max_header = usize::from(container[7]) << 11;
    if max_header < 0x80 || max_header > container.len() {
        return Err(Error::InvalidArgument(
            "不是有效的 .iap 固件包（头部长度无效）".into(),
        ));
    }
    for i in 0..entries {
        let entry = 0x80 + i * 32;
        if entry + 32 > container.len() || entry >= max_header {
            break;
        }
        let name = &container[entry..entry + 16];
        let name_len = name.iter().position(|&b| b == 0).unwrap_or(name.len());
        if &name[..name_len] != b"iap.bin" {
            continue;
        }
        let offset = (usize::from(container[entry + 26]) << 16)
            | (usize::from(container[entry + 27]) << 8)
            | usize::from(container[entry + 28]);
        let len = (usize::from(container[entry + 29]) << 16)
            | (usize::from(container[entry + 30]) << 8)
            | usize::from(container[entry + 31]);
        let Some(end) = offset.checked_add(len) else {
            return Err(Error::InvalidArgument(
                ".iap 包中的 iap.bin 范围溢出".into(),
            ));
        };
        if len == 0 || offset < max_header || end > container.len() {
            return Err(Error::InvalidArgument(format!(
                ".iap 包中的 iap.bin 范围越界（偏移 0x{offset:X}，长度 0x{len:X}）"
            )));
        }
        let mut data = container[offset..end].to_vec();
        while !data.len().is_multiple_of(IAP_BLOCK_SIZE) {
            data.push(0xFF);
        }
        return Ok(data);
    }
    Err(Error::InvalidArgument(
        ".iap 固件包中未找到 iap.bin 条目".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_container(data_offset: usize, data_len: usize) -> Vec<u8> {
        let mut container = vec![0u8; data_offset + data_len];
        container[0] = 0x03;
        container[1] = 0x69;
        container[6] = 2;
        container[7] = 1;
        container[0x80..0x87].copy_from_slice(b"iap.bin");
        container[0x80 + 26..0x80 + 29].copy_from_slice(&[
            ((data_offset >> 16) & 0xff) as u8,
            ((data_offset >> 8) & 0xff) as u8,
            (data_offset & 0xff) as u8,
        ]);
        container[0x80 + 29..0x80 + 32].copy_from_slice(&[
            ((data_len >> 16) & 0xff) as u8,
            ((data_len >> 8) & 0xff) as u8,
            (data_len & 0xff) as u8,
        ]);
        container[0xa0..0xa7].copy_from_slice(b"ver.bin");
        for (i, byte) in container[data_offset..].iter_mut().enumerate() {
            *byte = (i & 0xff) as u8;
        }
        container
    }

    #[test]
    fn extracts_payload_padded_to_1024() {
        let data_offset = 0x800usize;
        let data_len = 0x401usize;
        let container = valid_container(data_offset, data_len);
        let payload = extract_iap_payload(&container).unwrap();
        assert_eq!(payload.len(), 0x800);
        assert_eq!(&payload[..data_len], &container[data_offset..]);
        assert!(payload[data_len..].iter().all(|&b| b == 0xFF));
    }

    #[test]
    fn rejects_malformed_containers() {
        let valid = valid_container(0x800, 0x401);

        let mut bad_magic = valid.clone();
        bad_magic[0] = 0;
        assert!(extract_iap_payload(&bad_magic).is_err());

        let mut bad_sig = valid.clone();
        bad_sig[1] = 0;
        assert!(extract_iap_payload(&bad_sig).is_err());

        let mut too_short = valid.clone();
        too_short.truncate(0x7f);
        assert!(extract_iap_payload(&too_short).is_err());

        let mut bad_header_size = valid.clone();
        bad_header_size[7] = 0;
        assert!(extract_iap_payload(&bad_header_size).is_err());

        let mut header_too_large = valid.clone();
        header_too_large[7] = 0xff;
        assert!(extract_iap_payload(&header_too_large).is_err());

        let mut missing = valid.clone();
        missing[0x80..0x87].copy_from_slice(b"ver.bin");
        assert!(extract_iap_payload(&missing).is_err());

        let mut zero_len = valid.clone();
        zero_len[0x80 + 29..0x80 + 32].fill(0);
        assert!(extract_iap_payload(&zero_len).is_err());

        let mut overlaps_header = valid.clone();
        overlaps_header[0x80 + 26..0x80 + 29].copy_from_slice(&[0x00, 0x04, 0x00]);
        assert!(extract_iap_payload(&overlaps_header).is_err());

        let mut out_of_bounds = valid;
        out_of_bounds[0x80 + 29..0x80 + 32].copy_from_slice(&[0xFF, 0xFF, 0xFF]);
        assert!(extract_iap_payload(&out_of_bounds).is_err());
    }

    #[test]
    fn requires_iap_extension() {
        assert!(ensure_iap_extension(Path::new("firmware.iap")).is_ok());
        assert!(ensure_iap_extension(Path::new("FIRMWARE.IAP")).is_ok());
        assert!(ensure_iap_extension(Path::new("iap.bin")).is_err());
        assert!(ensure_iap_extension(Path::new("firmware.iap.bin")).is_err());
        assert!(ensure_iap_extension(Path::new("firmware")).is_err());
    }
}
