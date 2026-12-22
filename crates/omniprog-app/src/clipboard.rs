// SPDX-License-Identifier: GPL-3.0-or-later
//! Small Win32 clipboard + hex text helpers for the hex editor.

use std::fmt::Write as _;
use std::ptr;
use std::slice;
use std::thread;
use std::time::Duration;
use windows_sys::Win32::Foundation::GlobalFree;
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    SetClipboardData,
};
use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};

const CF_UNICODETEXT: u32 = 13;

struct ClipboardGuard;

impl ClipboardGuard {
    fn open() -> Result<Self, String> {
        for attempt in 0..8 {
            // SAFETY: a null owner window is valid for clipboard access.
            if unsafe { OpenClipboard(ptr::null_mut()) } != 0 {
                return Ok(Self);
            }
            if attempt + 1 < 8 {
                thread::sleep(Duration::from_millis(5));
            }
        }
        Err("无法打开系统剪贴板".to_string())
    }
}

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        // SAFETY: paired with the successful OpenClipboard call.
        unsafe {
            CloseClipboard();
        }
    }
}

pub fn get_text() -> Result<String, String> {
    let _guard = ClipboardGuard::open()?;
    // SAFETY: guard guarantees the clipboard is open on this thread.
    if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) } == 0 {
        return Err("剪贴板中没有文本内容".to_string());
    }
    // SAFETY: format is available; returned handle is owned by the clipboard.
    let handle = unsafe { GetClipboardData(CF_UNICODETEXT) };
    if handle.is_null() {
        return Err("读取剪贴板文本失败".to_string());
    }
    // SAFETY: handle is a global memory handle for CF_UNICODETEXT.
    let pointer = unsafe { GlobalLock(handle) } as *const u16;
    if pointer.is_null() {
        return Err("锁定剪贴板内存失败".to_string());
    }
    let mut len = 0usize;
    // SAFETY: clipboard text is NUL-terminated UTF-16.
    while unsafe { *pointer.add(len) } != 0 {
        len += 1;
        if len > 64 * 1024 * 1024 {
            // SAFETY: release the lock before reporting malformed content.
            unsafe {
                GlobalUnlock(handle);
            }
            return Err("剪贴板文本过大".to_string());
        }
    }
    // SAFETY: validated length within locked buffer.
    let units = unsafe { slice::from_raw_parts(pointer, len) };
    let text = String::from_utf16_lossy(units);
    // SAFETY: release the lock acquired above.
    unsafe {
        GlobalUnlock(handle);
    }
    Ok(text)
}

pub fn set_text(text: &str) -> Result<(), String> {
    let _guard = ClipboardGuard::open()?;
    // SAFETY: guard guarantees the clipboard is open on this thread.
    if unsafe { EmptyClipboard() } == 0 {
        return Err("清空剪贴板失败".to_string());
    }
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let byte_len = wide.len() * std::mem::size_of::<u16>();
    // SAFETY: standard movable global allocation for clipboard data.
    let handle = unsafe { GlobalAlloc(GMEM_MOVEABLE, byte_len) };
    if handle.is_null() {
        return Err("分配剪贴板内存失败".to_string());
    }
    // SAFETY: freshly allocated block of byte_len bytes.
    let pointer = unsafe { GlobalLock(handle) } as *mut u16;
    if pointer.is_null() {
        // SAFETY: handle is still owned by us after a failed lock.
        unsafe {
            GlobalFree(handle);
        }
        return Err("锁定剪贴板内存失败".to_string());
    }
    // SAFETY: destination has capacity for wide.len() u16 values.
    unsafe {
        ptr::copy_nonoverlapping(wide.as_ptr(), pointer, wide.len());
        GlobalUnlock(handle);
    }
    // SAFETY: ON SUCCESS the clipboard takes ownership of handle.
    let result = unsafe { SetClipboardData(CF_UNICODETEXT, handle) };
    if result.is_null() {
        // SAFETY: SetClipboardData failed, so we still own the allocation.
        unsafe {
            GlobalFree(handle);
        }
        return Err("写入剪贴板失败".to_string());
    }
    Ok(())
}

pub fn format_hex_bytes(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len().saturating_mul(3));
    for (index, byte) in bytes.iter().enumerate() {
        if index > 0 {
            text.push(' ');
        }
        let _ = write!(&mut text, "{byte:02X}");
    }
    text
}

/// Parse clipboard text as hex bytes when it consists solely of hex digits
/// and common separators (`0x` prefixes allowed); otherwise use the trimmed
/// UTF-8 text bytes.
pub fn parse_clipboard_bytes(text: &str) -> Option<Vec<u8>> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let chars: Vec<char> = trimmed.chars().collect();
    let mut digits = String::with_capacity(chars.len());
    let mut hex_like = true;
    let mut index = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        if ch.is_ascii_whitespace() || matches!(ch, ',' | ';' | ':' | '-') {
            index += 1;
            continue;
        }
        if ch == '0'
            && chars
                .get(index + 1)
                .is_some_and(|next| matches!(next, 'x' | 'X'))
        {
            index += 2;
            continue;
        }
        if ch.is_ascii_hexdigit() {
            digits.push(ch);
            index += 1;
            continue;
        }
        hex_like = false;
        break;
    }
    if hex_like && !digits.is_empty() && digits.len().is_multiple_of(2) {
        let mut bytes = Vec::with_capacity(digits.len() / 2);
        let raw = digits.as_bytes();
        let (chunks, remainder) = raw.as_chunks::<2>();
        debug_assert!(remainder.is_empty());
        for chunk in chunks {
            let high = (chunk[0] as char).to_digit(16)?;
            let low = (chunk[1] as char).to_digit(16)?;
            bytes.push(((high << 4) | low) as u8);
        }
        return Some(bytes);
    }
    Some(trimmed.as_bytes().to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_roundtrip_and_text_fallback() {
        let bytes = [0x00, 0x0A, 0xFF, 0x55];
        let text = format_hex_bytes(&bytes);
        assert_eq!(text, "00 0A FF 55");
        assert_eq!(parse_clipboard_bytes(&text), Some(bytes.to_vec()));
        assert_eq!(
            parse_clipboard_bytes("0x00,0x0a,ff,55"),
            Some(bytes.to_vec())
        );
        assert_eq!(parse_clipboard_bytes("  Hello  "), Some(b"Hello".to_vec()));
        assert_eq!(parse_clipboard_bytes("   "), None);
    }
}
