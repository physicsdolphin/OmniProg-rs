// SPDX-License-Identifier: GPL-3.0-or-later
//! Localization of stable engine message IDs and platform diagnostics.
//!
//! The engine and platform crates never produce prose: they emit stable
//! [`MessageId`]/[`DiagnosticId`] values plus structured parameters. This
//! module owns the Chinese/English rendering so existing log lines and result
//! entries can be re-rendered when the language changes.

use omniprog_core::error::ErrorCode;
use omniprog_engine::{EngineError, MessageId, ParamValue, Params};
use omniprog_platform::DiagnosticId;

use omniprog_platform::{Diagnostic, DiagnosticParamKey};

use crate::i18n::Lang;

#[path = "legacy_phrases.rs"]
mod legacy_phrases;

// ---------------------------------------------------------------------------
// Structured parameter helpers
// ---------------------------------------------------------------------------

fn text<'a>(params: &'a Params, key: &str) -> Option<&'a str> {
    params.get(key).and_then(ParamValue::as_text)
}

fn uint(params: &Params, key: &str) -> Option<u64> {
    params.get(key).and_then(ParamValue::as_u64)
}

fn flag(params: &Params, key: &str) -> Option<bool> {
    params.get(key).and_then(ParamValue::as_bool)
}

fn range_text(params: &Params, key: &str) -> Option<String> {
    params
        .get(key)
        .and_then(ParamValue::as_range)
        .map(|r| format!("0x{:08X} + 0x{:X}", r.offset, r.len))
}

fn bytes_text(params: &Params, key: &str) -> Option<String> {
    match params.get(key)? {
        ParamValue::Bytes(bytes) => Some(
            bytes
                .iter()
                .map(|b| format!("{b:02X}"))
                .collect::<Vec<_>>()
                .join(" "),
        ),
        ParamValue::Text(text) => Some(text.clone()),
        _ => None,
    }
}

fn list_text(params: &Params, key: &str) -> Option<String> {
    match params.get(key)? {
        ParamValue::TextList(items) => Some(items.join(", ")),
        ParamValue::UintList(items) => Some(
            items
                .iter()
                .map(|v| format!("0x{v:02X}"))
                .collect::<Vec<_>>()
                .join(", "),
        ),
        _ => None,
    }
}

fn fmt_size_core(bytes: u64) -> String {
    const GIB: u64 = 1024 * 1024 * 1024;
    const MIB: u64 = 1024 * 1024;
    const KIB: u64 = 1024;
    if bytes >= GIB {
        format!("{:.2} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.2} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} B")
    }
}

fn range_bounds(params: &Params, key: &str) -> Option<(u64, u64, u64)> {
    let range = params.get(key).and_then(ParamValue::as_range)?;
    Some((range.offset, range.end().unwrap_or(range.offset), range.len))
}

fn completion_log_text(lang: Lang, title: &str, action: &str, params: &Params) -> String {
    let (offset, end, len) = range_bounds(params, "range").unwrap_or((0, 0, 0));
    let ms = uint(params, "elapsed_ms").unwrap_or(0);
    let read = uint(params, "bytes_read").unwrap_or(0);
    let written = uint(params, "bytes_written").unwrap_or(0);
    let erased = uint(params, "bytes_erased").unwrap_or(0);
    match lang {
        Lang::Zh => format!(
            "{title}: {action}范围 0x{offset:X} - 0x{end:X}, {action}长度 0x{len:X}, {ms} ms, 读 {} / 写 {} / 擦 {}",
            fmt_size_core(read),
            fmt_size_core(written),
            fmt_size_core(erased)
        ),
        Lang::En => format!(
            "{title}: {action} range 0x{offset:X} - 0x{end:X}, {action} length 0x{len:X}, {ms} ms, read {} / write {} / erase {}",
            fmt_size_core(read),
            fmt_size_core(written),
            fmt_size_core(erased)
        ),
    }
}

fn parse_u64_after(text: &str, marker: &str) -> Option<u64> {
    let rest = text.split_once(marker)?.1;
    let digits: String = rest
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

fn channel_label_text(lang: Lang, label: &str) -> String {
    match (lang, label.trim()) {
        (Lang::En, "通道 0 (SPI1)") => "Ch 0 (SPI1)".into(),
        (Lang::En, "通道 1 (SPI2)") => "Ch 1 (SPI2)".into(),
        (Lang::Zh, "Ch 0 (SPI1)") | (Lang::Zh, "Channel 0 (SPI1)") => "通道 0 (SPI1)".into(),
        (Lang::Zh, "Ch 1 (SPI2)") | (Lang::Zh, "Channel 1 (SPI2)") => "通道 1 (SPI2)".into(),
        _ => label.to_string(),
    }
}

fn translate_mass_copy_note(rest: &str) -> Option<String> {
    let (left, tail) = rest.split_once("]，整片 0x0 - 0x")?;
    let (src, dst) = left.split_once(" → ")?;
    let (src_label, src_name) = src.split_once(" [")?;
    let (dst_label, dst_name) = dst.split_once(" [")?;
    let (end, tail) = tail.split_once("（")?;
    let (size, verify) = tail.split_once(" 字节），目标采用基线差分 RMW")?;
    let verify = if verify == "并校验" {
        " and verify"
    } else {
        ""
    };
    Some(format!(
        "Production copy: {} [{src_name}] → {} [{dst_name}], whole chip 0x0 - 0x{end} ({size} bytes), destination uses baseline differential RMW{verify}",
        channel_label_text(Lang::En, src_label),
        channel_label_text(Lang::En, dst_label)
    ))
}

/// Localize a core operation-report note. Unknown notes are passed through
/// unchanged so no factual detail is dropped.
pub fn core_note_text(lang: Lang, note: &str) -> String {
    if lang == Lang::Zh {
        return note.to_string();
    }
    if let Some(rest) = note.strip_prefix("实时差分：按擦除单元分为 ") {
        let total = rest
            .split_whitespace()
            .next()
            .and_then(|v| v.parse::<u64>().ok());
        let changed = parse_u64_after(rest, "段，");
        let diff_bytes = parse_u64_after(rest, "有差异（");
        let diff_runs = parse_u64_after(rest, "字节/");
        let unchanged = parse_u64_after(rest, "），");
        if let (Some(total), Some(changed), Some(diff_bytes), Some(diff_runs), Some(unchanged)) =
            (total, changed, diff_bytes, diff_runs, unchanged)
        {
            return format!(
                "Realtime differential: {total} erase-unit segments, {changed} differ ({diff_bytes} bytes/{diff_runs} runs), {unchanged} unchanged skipped"
            );
        }
    }
    if let Some(rest) = note.strip_prefix("量产（片内复制）: ")
        && let Some(translated) = translate_mass_copy_note(rest)
    {
        return translated;
    }
    if note == "量产复制: 目标芯片与源芯片内容完全一致，未执行擦除或编程"
    {
        return "Mass copy: destination already matches source; no erase or program performed"
            .into();
    }
    if let Some(rest) = note.strip_prefix("快速校验通过：MCU 内部读取并计算 CRC32=")
        && let Some(crc) = rest.strip_suffix("（无 USB 数据回传）")
    {
        return format!(
            "Fast verify passed: MCU computed CRC32={crc} internally (no USB data transfer)"
        );
    }
    if note.starts_with("快速校验 CRC32 不一致") {
        let expected = note
            .split_once("写入缓冲 ")
            .and_then(|(_, r)| r.split_once('，'))
            .map(|(v, _)| v)
            .unwrap_or("?");
        let actual = note
            .split_once("芯片 ")
            .and_then(|(_, r)| r.split('）').next())
            .unwrap_or("?");
        return format!(
            "Fast verify CRC32 mismatch (write buffer {expected}, chip {actual}); verify failed, no slow USB fallback. Check connection/contact and reflash, or use Read for a manual slow verify"
        );
    }
    if note.starts_with("快速查空通过") {
        return "Fast blank check passed: MCU checked all-0xFF internally (no USB data transfer)"
            .into();
    }
    if let Some(rest) = note.strip_prefix("快速查空失败：") {
        let address = rest
            .split_once("0x")
            .map(|(_, r)| format!("0x{}", r.split('）').next().unwrap_or("")))
            .unwrap_or_else(|| "?".into());
        return format!(
            "Fast blank check failed: MCU found non-0xFF data (first non-blank address {address}); no slow USB readback was performed, use Read to inspect the exact bytes"
        );
    }
    if let Some(rest) = note.strip_prefix("快速图案检查通过：MCU 内部检测全为 ") {
        let pattern = rest.strip_suffix("（无 USB 数据回传）").unwrap_or(rest);
        return format!(
            "Fast pattern check passed: MCU checked all bytes equal {pattern} internally (no USB data transfer)"
        );
    }
    if let Some(rest) = note.strip_prefix("快速图案检查失败：") {
        let address = rest
            .split_once("0x")
            .map(|(_, r)| format!("0x{}", r.split('（').next().unwrap_or("")))
            .unwrap_or_else(|| "?".into());
        let expected = rest
            .split_once("期望 ")
            .and_then(|(_, r)| r.split('）').next())
            .unwrap_or("?");
        return format!(
            "Fast pattern check failed: MCU found the first mismatch at {address} (expected {expected}); no slow USB readback was performed, use Read to inspect the exact bytes"
        );
    }
    if note.starts_with("跳空+差分") {
        return "Skip-blank + differential: blank check is not performed automatically; skip-blank writes directly from the write buffer. Confirm the chip is blank first (check/erase), or disable skip-blank to use differential RMW".into();
    }
    if let Some(rest) = note.strip_prefix("全量差分：读出缓冲与写入缓冲在 ")
        && let Some((range, _)) = rest.split_once(" 内一致")
    {
        return format!(
            "Full-range differential: read and write buffers match in {range}; no differences to write"
        );
    }
    if let Some(rest) = note.strip_prefix("全量差分：主存储区在 ")
        && let Some((range, _)) = rest.split_once(" 内一致")
    {
        return format!(
            "Full-range differential: main area matches in {range}; only NAND spare edits are processed"
        );
    }
    if let Some(rest) = note.strip_prefix("全量差分：") {
        let bytes = rest.split_whitespace().next().unwrap_or("?");
        let segments = parse_u64_after(rest, "（").unwrap_or(0);
        return format!(
            "Full-range differential: {bytes} bytes differ ({segments} runs); only the smallest affected units are processed"
        );
    }
    if let Some(rest) = note.strip_prefix("跳空写入：目标范围内容全为 0xFF，跳过 ")
        && let Some((pages, tail)) = rest.split_once(" 个空白页（")
        && let Some((size, _)) = tail.split_once("），未编程")
    {
        return format!(
            "Skip-blank write: target range is all 0xFF; skipped {pages} blank page(s) ({size}), nothing programmed"
        );
    }
    if let Some(rest) = note.strip_prefix("跳空写入：跳过 ")
        && let Some((pages, tail)) = rest.split_once(" 个全 FF 页（")
        && let Some((size, tail)) = tail.split_once("），直接编程 ")
        && let Some((programmed, tail)) = tail.split_once(" 页（")
        && let Some((programmed_size, _)) = tail.split_once("）")
    {
        return format!(
            "Skip-blank write: skipped {pages} all-FF page(s) ({size}), programmed {programmed} page(s) directly ({programmed_size})"
        );
    }
    if let Some(rest) = note.strip_prefix("已跳过坏块中的 ")
        && let Some((skipped, _)) = rest.split_once(" 字节（读为 0xFF）")
    {
        return format!("Skipped {skipped} bytes in bad blocks (read as 0xFF)");
    }
    match note {
        "目标字已经一致，没有执行写入" => {
            return "Destination word already matches; no write performed".into();
        }
        "目标块内容已经一致，没有擦除或编程" => {
            return "Destination block already matches; no erase or program needed".into();
        }
        "范围未对齐到擦除单元：同一擦除单元内、范围外的数据也会被擦除。" =>
        {
            return "Range is not aligned to an erase unit: data within the same erase unit but outside the range will also be erased.".into();
        }
        "写操作未对齐到擦除单元：如果出现 0→1 位变化，需要擦除并回写整个受影响单元，范围外数据会自动保留。" =>
        {
            return "Write is not aligned to an erase unit: any 0→1 bit change requires erasing and rewriting the whole affected unit; data outside the range is preserved.".into();
        }
        "范围按 Microwire 字宽扩展；同一字内的其他字节会保留。" => {
            return "Range is widened to Microwire word width; other bytes in the same word are preserved.".into();
        }
        "SPI NAND 以块为擦除单位；局部写入需要读改写整块，并保持 spare/ECC。" =>
        {
            return "SPI NAND erases in blocks; partial writes require read-modify-write of whole blocks while preserving spare/ECC.".into();
        }
        _ => {}
    }
    note.to_string()
}

fn message_text(params: &Params, key: &str) -> Option<&'static str> {
    match params.get(key)? {
        ParamValue::MessageId(id) => Some(id.as_str()),
        _ => None,
    }
}

fn failure_reason_text(lang: Lang, params: &Params) -> Option<String> {
    let zh = lang == Lang::Zh;
    if text(params, "failure_reason") == Some("zero_capacity") {
        return Some(match lang {
            Lang::Zh => "芯片容量为 0，无法测速".into(),
            Lang::En => "Chip capacity is 0; cannot benchmark".into(),
        });
    }
    let reason = message_text(params, "reason")?;
    let text = match (reason, zh) {
        ("NotConnected", true) => "尚未连接编程器",
        ("NotConnected", false) => "Not connected to programmer",
        ("MutationBlockedNoChip", true) => "尚未选择芯片",
        ("MutationBlockedNoChip", false) => "No chip selected",
        ("BufferUnavailable", true) => "缓冲区不可用",
        ("BufferUnavailable", false) => "Buffer unavailable",
        ("NotFound", true) => "未找到请求的对象",
        ("NotFound", false) => "Requested object not found",
        _ => return None,
    };
    Some(text.to_string())
}

fn with_failure_reason(lang: Lang, params: &Params, base: String) -> String {
    match failure_reason_text(lang, params) {
        Some(reason) => format!("{base}: {reason}"),
        None => base,
    }
}

fn legacy_phrase_en(detail: &str) -> Option<String> {
    let translated = legacy_phrases::translated_block_in(legacy_phrases::Language::En, detail);
    (translated != detail).then_some(translated)
}

/// Translate known Chinese core/transport/worker error payloads to English.
fn localize_phrase_en(detail: &str) -> Option<String> {
    if let Some(translated) = legacy_phrase_en(detail) {
        return Some(translated);
    }
    // Unwrap the English Error Display prefixes emitted by `Error::to_string`.
    for prefix in [
        "unsupported: ",
        "invalid argument: ",
        "protocol error: ",
        "database error: ",
        "internal error: ",
        "chip mismatch: ",
        "not found: ",
        "USB error: ",
        "programmer not found: ",
        "chip may be partially modified: ",
    ] {
        if let Some(inner) = detail.strip_prefix(prefix)
            && let Some(translated) = localize_phrase_en(inner)
        {
            return Some(format!("{prefix}{translated}"));
        }
    }
    if let Some(translated) = localize_training_error_en(detail) {
        return Some(translated);
    }
    if let Some(translated) = localize_chip_prefixed_phrase_en(detail) {
        return Some(translated);
    }
    let mapped = match detail {
        "XTW-5 当前处于 BOOT 固件升级模式（指示灯熄灭）。请重新上电/拔插 USB，或刷回官方 IAP 固件后再连接。" => {
            "XTW-5 is in BOOT firmware update mode (LED off). Power-cycle/replug USB, or flash the official IAP firmware and reconnect."
        }
        "XTW-5 固件拒绝了原始 SPI 请求（通道或长度无效）" => {
            "XTW-5 firmware rejected the raw SPI request (invalid channel or length)"
        }
        "当前编程器/固件不支持固件内快速校验（需要 XTW-5 .8C/.8K/.8P 固件与 SPI NOR 芯片）" => {
            "Current programmer/firmware does not support on-chip fast verify (requires XTW-5 .8C/.8K/.8P firmware and a SPI NOR chip)"
        }
        "当前 XTW-5 固件不支持写入翻倍（需要带 .8B/.8S/.8R/.8C/.8K/.8P 标记的 v14+ 固件）" => {
            "Current XTW-5 firmware does not support write boost (requires v14+ firmware with .8B/.8S/.8R/.8C/.8K/.8P)"
        }
        "当前 XTW-5 固件不支持读取翻倍（需要带 .8R/.8C/.8K/.8P 标记的 v16+ 固件）" => {
            "Current XTW-5 firmware does not support read boost (requires v16+ firmware with .8R/.8C/.8K/.8P)"
        }
        "当前 XTW-5 固件不支持固件内快速校验（需要带 .8C/.8K/.8P 标记的 v17+ 固件）" => {
            "Current XTW-5 firmware does not support on-chip fast verify (requires v17+ firmware with .8C/.8K/.8P)"
        }
        "当前 XTW-5 固件不支持固件内查空（需要带 .8K/.8P 标记的 v18+ 固件）" => {
            "Current XTW-5 firmware does not support on-chip blank check (requires v18+ firmware with .8K/.8P)"
        }
        "当前 XTW-5 固件不支持固件内图案检查（需要带 .8P 标记的 v19+ 固件）" => {
            "Current XTW-5 firmware does not support on-chip pattern check (requires v19+ firmware with .8P)"
        }
        "当前 XTW-5 固件不支持原始 SPI 操作（读取/写入安全寄存器需要带 .8X/.8N 标记的 v20+ 固件，SPI NAND 需要 .8N 固件）" => {
            "Current XTW-5 firmware does not support raw SPI operations (security-register read/write requires v20+ firmware with .8X/.8N; SPI NAND requires .8N)"
        }
        "当前 XTW-5 固件不支持按扇区/块擦除（需要带 .8S/.8R/.8C/.8K/.8P 标记的 v15+ 固件）" => {
            "Current XTW-5 firmware does not support sector/block erase (requires v15+ firmware with .8S/.8R/.8C/.8K/.8P)"
        }
        "XTW-5 旧固件只对通道 0（SPI1）支持固件内快速校验；通道 1（SPI2）需要带 .8P 标记的 v19+ 固件" => {
            "Older XTW-5 firmware supports on-chip fast verify on channel 0 (SPI1) only; channel 1 (SPI2) requires v19+ firmware with .8P"
        }
        "XTW-5 旧固件只对通道 0（SPI1）支持固件内查空；通道 1（SPI2）需要带 .8P 标记的 v19+ 固件" => {
            "Older XTW-5 firmware supports on-chip blank check on channel 0 (SPI1) only; channel 1 (SPI2) requires v19+ firmware with .8P"
        }
        "XTW-5 旧固件只对通道 0（SPI1）支持扇区/块擦除；通道 1（SPI2）需要带 .8P 标记的 v19+ 固件" => {
            "Older XTW-5 firmware supports sector/block erase on channel 0 (SPI1) only; channel 1 (SPI2) requires v19+ firmware with .8P"
        }
        "XTW-5 DWORD 图案检查范围长度必须是 4 的倍数" => {
            "XTW-5 DWORD pattern check range length must be a multiple of 4"
        }
        "量产复制源通道与目标通道不能相同" => {
            "Production copy source and destination channels must differ"
        }
        "量产复制仅支持带显式 SPI 通道选择的 XTW-5 后端（SPI1/SPI2）" => {
            "Production copy requires an XTW-5 backend with explicit SPI channel selection (SPI1/SPI2)"
        }
        "无法获取 XTW-5 SPI 通道状态" => "Cannot get XTW-5 SPI channel state",
        "无法获取 XTW-5 SPI 通道检测状态" => {
            "Cannot get XTW-5 SPI channel detection state"
        }
        "当前连接的编程器不是支持 SPI 自动训练的 XTW-5" => {
            "Connected programmer is not an XTW-5 with SPI Auto Train"
        }
        "SPI 自动训练失败：1.125 MHz 基准重复读取不一致" => {
            "SPI Auto Train failed: 1.125 MHz baseline repeated reads are inconsistent"
        }
        "该芯片类型不提供标准 ID" => "This chip family has no standard ID",
        "该芯片不提供标准 ID" => "This chip has no standard ID",
        "芯片数据库缺少期望 ID" => "Chip database is missing the expected ID",
        "没有检测到 SPI 芯片（JEDEC ID 全 0 或全 FF）" => {
            "No SPI chip detected (JEDEC ID all 0 or all FF)"
        }
        "没有检测到 SPI 芯片" => "No SPI chip detected",
        "JEDEC ID 不在数据库中，请手动选择或更新数据库" => {
            "JEDEC ID is not in the database; select manually or update the database"
        }
        "SPI NOR ID 不在数据库中，请手动选择或更新数据库" => {
            "SPI NOR ID is not in the database; select manually or update the database"
        }
        "SPI NAND ID 不在数据库中；NAND 还需要明确的几何参数，不能自动写入" => {
            "SPI NAND ID is not in the database; NAND also requires explicit geometry and cannot be written automatically"
        }
        "NAND ID 不在数据库中；NAND 还需要明确的几何参数，不能自动写入" => {
            "NAND ID is not in the database; NAND also requires explicit geometry and cannot be written automatically"
        }
        "未检测到 SPI NOR 或 SPI NAND 芯片（0x9F 返回全 0 或全 FF）" => {
            "No SPI NOR or SPI NAND chip detected (0x9F returned all 0 or all FF)"
        }
        "未检测到 SPI NOR 芯片" => "No SPI NOR chip detected",
        "已尝试 SPI NAND，无匹配" => "SPI NAND tried; no match",
        "SPI NOR 无响应" => "SPI NOR is not responding",
        "SPI NOR 与 SPI NAND 均未匹配到数据库芯片" => {
            "Neither SPI NOR nor SPI NAND matched a database chip"
        }
        "SPI 自动训练失败：" => "SPI Auto Train failed: ",
        "programmer does not support SPI speed training" => {
            "programmer does not support SPI speed training"
        }
        _ => {
            if let Some(rest) = detail.strip_prefix("SPI 自动训练失败：芯片前 0x")
                && let Some(scanned) = rest.strip_suffix(" 字节未找到非 FF 的 4 KiB 段")
            {
                return Some(format!(
                    "SPI Auto Train failed: no non-FF 4 KiB range found in the first 0x{scanned} bytes"
                ));
            }
            if let Some(rest) = detail.strip_prefix("SPI 自动训练完成: 最高稳定速率 ")
                && let Some(speed) = rest.strip_suffix("，已自动选择")
            {
                return Some(format!(
                    "SPI Auto Train complete: highest stable speed {speed}, selected automatically"
                ));
            }
            if let Some(rest) = detail.strip_prefix("量产复制通道无效: 源 ") {
                let mut parts = rest.splitn(2, "，目标 ");
                if let (Some(src), Some(tail)) = (parts.next(), parts.next())
                    && let Some((dst, _)) = tail.split_once("（仅支持 0/1）")
                {
                    return Some(format!(
                        "Invalid production copy channels: source {src}, destination {dst} (0/1 only)"
                    ));
                }
            }
            if let Some(rest) = detail.strip_prefix("量产复制要求源芯片与目标芯片容量一致：源 ")
                && let Some((src_name, src_tail)) = rest.split_once('（')
                && let Some((src_size, tail)) = src_tail.split_once("），目标 ")
                && let Some((dst_name, dst_tail)) = tail.split_once('（')
                && let Some((dst_size, _)) = dst_tail.split_once('）')
            {
                return Some(format!(
                    "Production copy requires matching capacities: source {src_name} ({src_size}), destination {dst_name} ({dst_size})"
                ));
            }
            if let Some(rest) = detail
                .strip_prefix("量产复制要求 XTW-5 两个通道均检测到芯片（当前 0x31 标志: 通道0=")
                && let Some((ch0, tail)) = rest.split_once("，通道1=")
                && let Some(ch1) = tail.strip_suffix("）")
            {
                let status = |s: &str| if s == "有芯片" { "chip" } else { "none" };
                return Some(format!(
                    "Production copy requires chips on both XTW-5 channels (0x31 flags: ch0={}, ch1={})",
                    status(ch0),
                    status(ch1)
                ));
            }
            if let Some(rest) = detail.strip_prefix("量产复制读取源芯片返回 ")
                && let Some((got, expected)) = rest.split_once(" 字节，期望 ")
                && let Some(expected) = expected.strip_suffix(" 字节")
            {
                return Some(format!(
                    "Production copy read {got} bytes from source, expected {expected} bytes"
                ));
            }
            if let Some(rest) = detail.strip_prefix("量产复制读取目标芯片返回 ")
                && let Some((got, expected)) = rest.split_once(" 字节，期望 ")
                && let Some(expected) = expected.strip_suffix(" 字节")
            {
                return Some(format!(
                    "Production copy read {got} bytes from destination, expected {expected} bytes"
                ));
            }
            if let Some(rest) = detail.strip_prefix("量产复制完成但恢复原 SPI 通道选择失败: ")
            {
                return Some(format!(
                    "Production copy completed, but restoring the previous SPI channel failed: {}",
                    localize_error_detail(Lang::En, rest)
                ));
            }
            if let Some(rest) = detail.strip_prefix("当前为 XTW-5 ")
                && let Some(label) = rest.strip_prefix(
                    "通道 0 (SPI1)，SPI2 最高固定 18 MHz，不支持读取翻倍（仅通道 0/SPI1 支持）",
                )
            {
                let _ = label;
                return Some("Current XTW-5 channel 0 (SPI1); SPI2 is fixed at 18 MHz and read boost only applies to channel 0 (SPI1)".into());
            }
            if detail.starts_with("当前为 XTW-5 ") && detail.contains("不支持读取翻倍") {
                return Some(
                    "Current XTW-5 channel is not channel 0 (SPI1); SPI2 is fixed at 18 MHz and read boost only applies to channel 0 (SPI1)".into(),
                );
            }
            if detail.starts_with("当前为 XTW-5 ") && detail.contains("不支持写入翻倍") {
                return Some(
                    "Current XTW-5 channel is not channel 0 (SPI1); SPI2 is fixed at 18 MHz and write boost only applies to channel 0 (SPI1)".into(),
                );
            }
            if let Some(rest) = detail.strip_prefix("XTW-5 擦除不支持 ")
                && let Some(unit) = rest.strip_suffix(" 字节擦除单元")
            {
                return Some(format!(
                    "XTW-5 erase does not support {unit}-byte erase units"
                ));
            }
            if let Some(rest) = detail.strip_prefix("XTW-5 不支持擦除 ")
                && let Some(unit) = rest.strip_suffix(" 字节的擦除单元")
            {
                return Some(format!(
                    "XTW-5 does not support erasing {unit}-byte erase units"
                ));
            }
            return None;
        }
    };
    Some(mapped.to_string())
}

fn localize_chip_prefixed_phrase_en(detail: &str) -> Option<String> {
    let (chip, rest) = detail.split_once(": ")?;
    let translated = match rest {
        "XTW-5 兼容层暂不支持 Microwire 93 系列" => {
            "XTW-5 compatibility layer does not support Microwire 93 series yet".to_string()
        }
        "XTW-5 兼容层暂不支持 SPI NAND" => {
            "XTW-5 compatibility layer does not support SPI NAND yet".to_string()
        }
        "XTW-5 无法确定 PageSize" => "XTW-5 cannot determine PageSize".to_string(),
        "不是 SPI NOR 芯片" => "not a SPI NOR chip".to_string(),
        "固件内快速校验仅支持 SPI NOR 芯片" => {
            "on-chip fast verify supports SPI NOR chips only".to_string()
        }
        "固件内图案检查仅支持 SPI NOR 芯片" => {
            "on-chip pattern check supports SPI NOR chips only".to_string()
        }
        "固件内查空仅支持 SPI NOR 芯片" => {
            "on-chip blank check supports SPI NOR chips only".to_string()
        }
        "跳空写入目前仅支持 SPI NOR 芯片" => {
            "Skip Blank currently supports SPI NOR chips only".to_string()
        }
        "量产复制源芯片目前仅支持 SPI NOR 芯片" => {
            "Production copy source currently supports SPI NOR chips only".to_string()
        }
        "量产复制目标芯片目前仅支持 SPI NOR 芯片（目标采用 RMW 差分擦写）" => {
            "Production copy destination currently supports SPI NOR chips only (destination uses differential RMW)".to_string()
        }
        "量产复制目标芯片不可写" => "Production copy destination is not writable".to_string(),
        "SPI 自动训练仅支持 SPI NOR 芯片" => {
            "SPI Auto Train supports SPI NOR chips only".to_string()
        }
        "芯片容量小于 4 KiB，无法建立训练参考段" => {
            "chip capacity is under 4 KiB; cannot build a training reference range".to_string()
        }
        _ => {
            if let Some(voltage) = rest.strip_prefix("XTW-5 不支持电压 ") {
                format!("XTW-5 does not support voltage {voltage}")
            } else {
                let family = rest.strip_prefix("XTW-5 擦除暂不支持该芯片家族 ")?;
                format!("XTW-5 erase does not support chip family {family} yet")
            }
        }
    };
    Some(format!("{chip}: {translated}"))
}

fn localize_training_error_en(detail: &str) -> Option<String> {
    if let Some(rest) = detail.strip_prefix("切换速率失败: ") {
        return Some(format!(
            "Failed to change speed: {}",
            localize_error_detail(Lang::En, rest)
        ));
    }
    if let Some(rest) = detail.strip_prefix("开启读取翻倍失败: ") {
        return Some(format!(
            "Failed to enable read boost: {}",
            localize_error_detail(Lang::En, rest)
        ));
    }
    if let Some(rest) = detail.strip_prefix("开启写入翻倍失败: ") {
        return Some(format!(
            "Failed to enable write boost: {}",
            localize_error_detail(Lang::En, rest)
        ));
    }
    if let Some(rest) = detail.strip_prefix("第 ")
        && let Some((n, tail)) = rest.split_once(" 次")
    {
        if tail == "读回与 1.125 MHz 基准不一致" {
            return Some(format!("Read {n} does not match the 1.125 MHz reference"));
        }
        if let Some(inner) = tail.strip_prefix("读取失败: ") {
            return Some(format!(
                "Read {n} failed: {}",
                localize_error_detail(Lang::En, inner)
            ));
        }
        if let Some(tail) = tail.strip_prefix(" 36 MHz ") {
            if tail == "读回与 1.125 MHz 基准不一致" {
                return Some(format!(
                    "36 MHz read {n} does not match the 1.125 MHz reference"
                ));
            }
            if let Some(inner) = tail.strip_prefix("读回长度 ")
                && let Some((len, need)) = inner.split_once(" 不足 ")
            {
                return Some(format!(
                    "36 MHz read {n} returned {len} bytes, expected at least {need}"
                ));
            }
            if let Some(inner) = tail.strip_prefix("读取失败: ") {
                return Some(format!(
                    "36 MHz read {n} failed: {}",
                    localize_error_detail(Lang::En, inner)
                ));
            }
        }
    }
    if let Some(rest) = detail.strip_prefix("SPI 自动训练失败: ")
        && let Some((err, tail)) = rest.split_once("；恢复原 SPI 速率 ")
        && let Some((speed, restore)) = tail.split_once(" 也失败: ")
    {
        return Some(format!(
            "SPI Auto Train failed: {}; restoring previous SPI speed {speed} also failed: {}",
            localize_error_detail(Lang::En, err),
            localize_error_detail(Lang::En, restore)
        ));
    }
    None
}

fn localize_phrase_zh(detail: &str) -> Option<String> {
    if let Some(rest) = detail.strip_prefix("切换速率失败: ") {
        return Some(format!(
            "切换速率失败: {}",
            localize_error_detail(Lang::Zh, rest)
        ));
    }
    if let Some(rest) = detail.strip_prefix("开启读取翻倍失败: ") {
        return Some(format!(
            "开启读取翻倍失败: {}",
            localize_error_detail(Lang::Zh, rest)
        ));
    }
    if let Some(rest) = detail.strip_prefix("开启写入翻倍失败: ") {
        return Some(format!(
            "开启写入翻倍失败: {}",
            localize_error_detail(Lang::Zh, rest)
        ));
    }
    if let Some(rest) = detail.strip_prefix("第 ")
        && let Some((n, tail)) = rest.split_once(" 次")
    {
        for marker in ["读取失败: ", " 36 MHz 读取失败: "] {
            if let Some(inner) = tail.strip_prefix(marker) {
                let inner = localize_error_detail(Lang::Zh, inner);
                return Some(format!("第 {n} 次{marker}{inner}"));
            }
        }
    }
    for (prefix, zh) in [
        ("unsupported: ", "不支持: "),
        ("invalid argument: ", "参数无效: "),
        ("protocol error: ", "协议错误: "),
        ("database error: ", "数据库错误: "),
        ("internal error: ", "内部错误: "),
        ("chip mismatch: ", "芯片不匹配: "),
        ("not found: ", "未找到: "),
        ("USB error: ", "USB 错误: "),
        ("I/O error: ", "I/O 错误: "),
        ("programmer not found: ", "未找到编程器: "),
        ("chip may be partially modified: ", "芯片可能已被部分修改: "),
    ] {
        if let Some(inner) = detail.strip_prefix(prefix) {
            let inner = localize_error_detail(Lang::Zh, inner);
            return Some(format!("{zh}{inner}"));
        }
    }
    if detail == "operation cancelled" {
        return Some("操作已取消".into());
    }
    let mapped = match detail {
        "no programmer session is open" => "尚未连接编程器",
        "no chip model is selected" => "尚未选择芯片",
        "no chip buffer is available" | "no chip buffer is available for the write" => {
            "缓冲区不可用"
        }
        "no captured backup is available" => "还没有可保存的备份",
        "fill length must be non-zero" => "填充长度不能为 0",
        "edit offset is outside the buffer"
        | "paste offset is outside the buffer"
        | "fill offset is outside the buffer" => "偏移超出缓冲区范围",
        "chip database is not loaded" => "芯片数据库未加载",
        "chip database is not loaded; cannot re-detect the chip" => {
            "芯片数据库未加载，无法重新检测芯片"
        }
        "chip size is 0" => "芯片容量为 0",
        "chip database has no supported chip to simulate" => "数据库中没有可模拟的 SPI NOR 芯片",
        "chip id is not present in the loaded database" => "已加载的芯片数据库中没有该芯片 ID",
        "plan preview is only available for write and erase" => "计划预览仅支持写入和擦除",
        "selected chip is not writable or its geometry is unsupported" => {
            "所选芯片不可写或几何不受支持"
        }
        "programmer does not support SPI speed control" => "当前编程器不支持 SPI 速率控制",
        "programmer does not support SPI channel selection"
        | "programmer does not support explicit SPI channel selection" => {
            "当前编程器不支持 SPI 通道选择"
        }
        "programmer does not support SPI VCC override" => "当前编程器不支持 SPI VCC 覆盖",
        "programmer does not support write boost" => "当前编程器不支持写入翻倍",
        "write boost is only available on channel 0 (SPI1)" => "写入翻倍仅支持通道 0 (SPI1)",
        "programmer does not support read boost" => "当前编程器不支持读取翻倍",
        "read boost is only available on channel 0 (SPI1)" => "读取翻倍仅支持通道 0 (SPI1)",
        "programmer does not support SPI speed training" => "当前编程器不支持 SPI 速率训练",
        "firmware update requires the XTW-5 interface" => "固件更新需要 XTW-5 接口",
        "firmware update requires a real XTW-5 session" => "固件更新需要真实的 XTW-5 会话",
        "copy-to-second-chip request details are prepared by the copy path" => {
            "片内复制请求详情由复制流程准备"
        }
        "channel index must be 0 or 1" => "通道编号必须为 0 或 1",
        "copy source and destination channels must differ" => "复制源通道与目标通道不能相同",
        "no chip is selected on the source channel" => "源通道尚未选择芯片",
        "no chip is selected on the destination channel" => "目标通道尚未选择芯片",
        "copy destination chip is not writable or its geometry is unsupported" => {
            "复制目标芯片不可写或几何不受支持"
        }
        "copy requires source and destination chips to have the same capacity" => {
            "复制要求源芯片与目标芯片容量一致"
        }
        "selected chip has no expected JEDEC ID to verify against" => {
            "所选芯片没有可用于校验的期望 JEDEC ID"
        }
        "copy requires SPI NOR chips whose identity can be re-detected" => {
            "复制要求使用可重新检测身份的 SPI NOR 芯片"
        }
        "failed to restore the SPI channel selection after re-detection" => {
            "重新检测后恢复 SPI 通道选择失败"
        }
        "re-detected chip ID does not match the manually selected chip model"
        | "re-detected chip ID does not match the selected chip model" => {
            "重新检测到的芯片 ID 与所选芯片型号不匹配"
        }
        "copy binding requires a copy-to-second-chip request" => "复制令牌需要片内复制请求",
        "operation token is unknown, expired or already consumed" => "操作令牌未知、已过期或已使用",
        "the programmer session that issued the token is no longer open" => {
            "签发该令牌的编程器会话已关闭"
        }
        "chip state is indeterminate; re-detect the chip before executing" => {
            "芯片状态不确定；执行前请重新检测芯片"
        }
        "the selected chip disappeared after the token was issued" => "签发令牌后所选芯片已不存在",
        "the source-channel chip disappeared after the token was issued" => {
            "签发令牌后源通道芯片已不存在"
        }
        "the destination-channel chip disappeared after the token was issued" => {
            "签发令牌后目标通道芯片已不存在"
        }
        "the session no longer supports explicit SPI channel selection" => {
            "当前会话不再支持显式 SPI 通道选择"
        }
        "the prepared operation token no longer matches current state" => {
            "准备的操作令牌与当前状态不再匹配"
        }
        "this mutation was not implemented" => "该修改操作尚未实现",
        "auto channel resolved outside the supported channel range" => {
            "自动通道解析结果超出支持的通道范围"
        }
        "requested channel is not the resolved active channel" => "请求的通道不是已解析的活动通道",
        "chip has no supported security-register profile" => "芯片没有受支持的安全寄存器配置",
        "security register index is out of range" => "安全寄存器编号超出范围",
        "security-register profile has no program command" => "安全寄存器配置不支持编程命令",
        "security register data length does not match the register size" => {
            "安全寄存器数据长度与寄存器大小不匹配"
        }
        "security-register profile has no erase command" => "安全寄存器配置不支持擦除命令",
        "chip module does not support this operation" => "芯片型号不支持此操作",
        _ => {
            if let Some(rest) = detail.strip_prefix("第 ")
                && let Some((n, tail)) = rest.split_once(" 次")
            {
                if tail == "读回与 1.125 MHz 基准不一致" {
                    return Some(format!("第 {n} 次读回与 1.125 MHz 基准不一致"));
                }
                if let Some(inner) = tail.strip_prefix("读取失败: ") {
                    return Some(format!(
                        "第 {n} 次读取失败: {}",
                        localize_error_detail(Lang::Zh, inner)
                    ));
                }
                if let Some(tail) = tail.strip_prefix(" 36 MHz ") {
                    if tail == "读回与 1.125 MHz 基准不一致" {
                        return Some(format!("第 {n} 次 36 MHz 读回与 1.125 MHz 基准不一致"));
                    }
                    if let Some(inner) = tail.strip_prefix("读回长度 ")
                        && let Some((len, need)) = inner.split_once(" 不足 ")
                    {
                        return Some(format!("第 {n} 次 36 MHz 读回长度 {len} 不足 {need}"));
                    }
                    if let Some(inner) = tail.strip_prefix("读取失败: ") {
                        return Some(format!(
                            "第 {n} 次 36 MHz 读取失败: {}",
                            localize_error_detail(Lang::Zh, inner)
                        ));
                    }
                }
            }
            return None;
        }
    };
    Some(mapped.to_string())
}

/// Translate generated engine technical-detail strings into the UI language.
pub fn localize_error_detail(lang: Lang, detail: &str) -> String {
    let zh = lang == Lang::Zh;
    let mapped = match detail {
        "no programmer session is open" => Some(if zh {
            "尚未连接编程器"
        } else {
            "Not connected to programmer"
        }),
        "no chip model is selected" => Some(if zh {
            "尚未选择芯片"
        } else {
            "No chip selected"
        }),
        "no chip buffer is available" | "no chip buffer is available for the write" => {
            Some(if zh {
                "缓冲区不可用"
            } else {
                "Buffer unavailable"
            })
        }
        "no captured backup is available" => Some(if zh {
            "还没有可保存的备份"
        } else {
            "No backup available to save yet"
        }),
        "fill length must be non-zero" => Some(if zh {
            "填充长度不能为 0"
        } else {
            "Fill length cannot be 0"
        }),
        "edit offset is outside the buffer"
        | "paste offset is outside the buffer"
        | "fill offset is outside the buffer" => Some(if zh {
            "偏移超出缓冲区范围"
        } else {
            "Offset out of buffer range"
        }),
        "chip database is not loaded" => Some(if zh {
            "芯片数据库未加载"
        } else {
            "Chip database is not loaded"
        }),
        "chip size is 0" => Some(if zh {
            "芯片容量为 0，无法测速"
        } else {
            "Chip capacity is 0; cannot benchmark"
        }),
        "chip database has no supported chip to simulate" => Some(if zh {
            "数据库中没有可模拟的 SPI NOR 芯片"
        } else {
            "No supported SPI NOR chip in the database to simulate"
        }),
        _ => None,
    };
    if let Some(text) = mapped {
        return text.to_string();
    }
    let phrase = match lang {
        Lang::Zh => localize_phrase_zh(detail),
        Lang::En => localize_phrase_en(detail),
    };
    phrase.unwrap_or_else(|| detail.to_string())
}

/// Render an engine error (stable message plus optional raw technical detail)
/// in the requested language. Stored errors stay structured so switching the
/// UI language re-localizes existing results.
pub fn engine_error_detail_text(lang: Lang, error: &EngineError) -> String {
    error
        .detail
        .as_deref()
        .filter(|detail| !detail.is_empty())
        .map(|detail| localize_error_detail(lang, detail))
        .unwrap_or_else(|| engine_message_text(lang, error.message_id, &error.params))
}

/// Localize the factual chip-ID check note emitted by the core.
pub fn chip_id_note_text(lang: Lang, note: &str) -> String {
    match (lang, note) {
        (Lang::Zh, "This chip has no standard ID") => "该芯片不提供标准 ID".into(),
        (Lang::Zh, "This chip family has no standard ID") => "该芯片类型不提供标准 ID".into(),
        (Lang::Zh, "Chip database is missing the expected ID") => "芯片数据库缺少期望 ID".into(),
        (Lang::Zh, "ID check failed") => "ID 校验失败".into(),
        (Lang::En, "该芯片不提供标准 ID") => "This chip has no standard ID".into(),
        (Lang::En, "该芯片类型不提供标准 ID") => {
            "This chip family has no standard ID".into()
        }
        (Lang::En, "芯片数据库缺少期望 ID") => {
            "Chip database is missing the expected ID".into()
        }
        _ => localize_error_detail(lang, note),
    }
}

pub fn localized_error_detail(
    lang: Lang,
    _id: MessageId,
    params: &Params,
    detail: Option<&str>,
) -> Option<String> {
    let raw = detail.filter(|d| !d.is_empty())?;
    let localized = localize_error_detail(lang, raw);
    if failure_reason_text(lang, params).as_deref() == Some(localized.as_str()) {
        return None;
    }
    Some(localized)
}

/// Localize a factual chip source label such as `IMSProg.Dat` or the public
/// chip data overlay label.
pub fn source_label_text(lang: Lang, label: &str) -> String {
    match (lang, label) {
        (Lang::En, "公开芯片资料") => "public chip data".into(),
        (Lang::Zh, "public chip data") => "公开芯片资料".into(),
        _ => label.to_string(),
    }
}

/// Localize the programmer identity detail string shown in the footer and
/// device-details result. The transport stores factual fields separated by
/// ` · `; translate the field names for the active UI language.
pub fn connection_detail_text(lang: Lang, detail: &str) -> String {
    if detail.is_empty() {
        return String::new();
    }
    let parts: Vec<String> = detail
        .split(" · ")
        .map(|segment| {
            if lang == Lang::En {
                if let Some(value) = segment.strip_prefix("固件 ") {
                    format!("firmware {value}")
                } else if let Some(value) = segment.strip_prefix("型号 ") {
                    format!("model {value}")
                } else if let Some(value) = segment.strip_prefix("序列号 ") {
                    format!("serial {value}")
                } else if segment == "WCH 驱动" {
                    "WCH driver".into()
                } else {
                    segment.to_string()
                }
            } else if let Some(value) = segment.strip_prefix("firmware ") {
                format!("固件 {value}")
            } else if let Some(value) = segment.strip_prefix("model ") {
                format!("型号 {value}")
            } else if let Some(value) = segment.strip_prefix("serial ") {
                format!("序列号 {value}")
            } else if segment == "WCH driver" {
                "WCH 驱动".into()
            } else {
                segment.to_string()
            }
        })
        .collect();
    parts.join(if lang == Lang::Zh { "，" } else { ", " })
}

/// Human-readable model/firmware suffix used in read-only explanations.
pub fn firmware_pair(model: Option<&str>, firmware: Option<&str>) -> String {
    match (model, firmware) {
        (Some(model), Some(firmware)) => format!("{model} / {firmware}"),
        (Some(model), None) => model.to_string(),
        (None, Some(firmware)) => firmware.to_string(),
        (None, None) => "XTW-5F".to_string(),
    }
}

/// Localized explanation for the engine's read-only policy reason.
/// Unknown message IDs fall back to the generic read-only wording.
pub fn read_only_reason_text(
    lang: Lang,
    id: MessageId,
    model: Option<&str>,
    firmware: Option<&str>,
) -> String {
    let pair = firmware_pair(model, firmware);
    match (lang, id) {
        (Lang::Zh, MessageId::ReadOnlyUnvalidatedFirmware) => {
            format!("当前仅支持只读：{pair} 尚未通过读写硬件验证；编程、擦除和自动烧录已禁用")
        }
        (Lang::En, MessageId::ReadOnlyUnvalidatedFirmware) => format!(
            "Read-only for now: {pair} has not passed the read/write hardware validation gate; Program, Erase and Auto Program are disabled"
        ),
        (Lang::Zh, _) => format!("当前仅支持只读：{pair}"),
        (Lang::En, _) => format!("Read-only: {pair}"),
    }
}

fn detection_chip_summary(lang: Lang, params: &Params) -> String {
    let zh = lang == Lang::Zh;
    let name = text(params, "chip").unwrap_or("?");
    let family = text(params, "chip_family").unwrap_or("");
    let size = uint(params, "chip_size_bytes")
        .map(crate::i18n::fmt_bytes)
        .unwrap_or_default();
    let voltage = text(params, "chip_voltage").unwrap_or("");
    let aliases = uint(params, "chip_aliases").unwrap_or(0);
    let head = if aliases == 0 {
        name.to_string()
    } else if aliases == 1 {
        format!("{name} / {}", text(params, "chip_alias").unwrap_or(""))
    } else if zh {
        format!("{name} 等{}款", aliases + 1)
    } else {
        format!("{name} +{} model(s)", aliases)
    };
    format!("{head}, {family}, {size}, {voltage}")
}

/// Title used by legacy plan preview/confirmation failures.
pub fn plan_failure_title(lang: Lang, build: bool) -> String {
    match (lang, build) {
        (Lang::Zh, true) => "生成操作计划失败".into(),
        (Lang::En, true) => "Failed to build operation plan".into(),
        (Lang::Zh, false) => "计划预览失败".into(),
        (Lang::En, false) => "Plan preview failed".into(),
    }
}

/// Error message shown for plan preview/confirmation failures, matching the
/// legacy `Error::to_string()` output and its known Chinese phrases.
pub fn plan_failure_message(
    lang: Lang,
    id: MessageId,
    params: &Params,
    detail: Option<&str>,
) -> String {
    let zh = lang == Lang::Zh;
    match id {
        MessageId::MutationBlockedNoChip => {
            return if zh {
                "尚未选择芯片"
            } else {
                "No chip selected"
            }
            .into();
        }
        MessageId::MutationBlockedBufferChanged
            if failure_reason_text(lang, params).as_deref()
                == Some(if zh {
                    "缓冲区不可用"
                } else {
                    "Buffer unavailable"
                }) =>
        {
            return if zh {
                "invalid argument: 缓冲区不可用".into()
            } else {
                "invalid argument: Buffer unavailable".into()
            };
        }
        _ => {}
    }
    detail
        .filter(|d| !d.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| engine_message_text(lang, id, params))
}

/// Render one engine log/error message in the requested language.
pub fn engine_message_text(lang: Lang, id: MessageId, params: &Params) -> String {
    use MessageId::*;
    let zh = lang == Lang::Zh;
    let chip = text(params, "chip").unwrap_or("?");
    let range = range_text(params, "range").unwrap_or_default();
    match id {
        // ---- session / enumeration -------------------------------------
        DatabaseLoaded => {
            let count = uint(params, "chip_count").unwrap_or(0);
            let bundled = flag(params, "bundled").unwrap_or(true);
            if zh {
                if bundled {
                    format!("已加载内置芯片数据库：{count} 条记录")
                } else {
                    format!("已从文件加载芯片数据库：{count} 条记录")
                }
            } else if bundled {
                format!("Loaded bundled chip database: {count} entries")
            } else {
                format!("Loaded chip database file: {count} entries")
            }
        }
        DatabaseLoadFailed => {
            if zh {
                "芯片数据库加载失败".into()
            } else {
                "Failed to load chip database".into()
            }
        }
        DevicesListed => {
            let count = uint(params, "count").unwrap_or(0);
            if count == 0 {
                if zh {
                    "未发现设备（请确认驱动已绑定且与所选接口/驱动匹配）".into()
                } else {
                    "No device found (check that the driver is bound and matches the selected interface/driver)".into()
                }
            } else if zh {
                format!("发现 {count} 台设备")
            } else {
                format!("Found {count} device(s)")
            }
        }
        DeviceListFailed => {
            if zh {
                "枚举设备失败".into()
            } else {
                "Device enumeration failed".into()
            }
        }
        MockConnected => {
            let chip = text(params, "chip").unwrap_or("");
            let seeded = flag(params, "seed_pattern").unwrap_or(false);
            let profile = text(params, "profile").unwrap_or("");
            if !profile.is_empty() {
                if zh {
                    format!("Mock 模拟器已连接，板型 {profile}")
                } else {
                    format!("Mock simulator connected, profile {profile}")
                }
            } else if zh {
                if chip.is_empty() {
                    "已连接模拟器（不会访问真实硬件）".into()
                } else {
                    format!(
                        "已连接模拟器：{chip}（不会访问真实硬件{}）",
                        if seeded {
                            "，已填充测试图案"
                        } else {
                            ""
                        }
                    )
                }
            } else if chip.is_empty() {
                "Connected simulator (no real hardware is accessed)".into()
            } else {
                format!(
                    "Connected simulator: {chip} (no real hardware is accessed{})",
                    if seeded { ", test pattern seeded" } else { "" }
                )
            }
        }
        MockChipReady => {
            if zh {
                format!("模拟芯片 {chip} 已就绪")
            } else {
                format!("Simulated chip {chip} is ready")
            }
        }
        MockChipNotCreated => {
            if zh {
                format!("{chip} 为只读/未实现协议，模拟器不创建会话")
            } else {
                format!(
                    "{chip} is read-only or uses an unimplemented protocol; simulator session not created"
                )
            }
        }
        MockNoChip => {
            if zh {
                "数据库中没有可模拟的 SPI NOR 芯片".into()
            } else {
                "No supported SPI NOR chip in the database to simulate".into()
            }
        }
        MockSessionFailed => {
            if zh {
                "模拟器不支持该芯片".into()
            } else {
                "Simulator does not support this chip".into()
            }
        }
        HardwareConnected => {
            let name = text(params, "name").unwrap_or("programmer");
            let model = text(params, "model");
            let firmware = text(params, "firmware");
            let serial = text(params, "serial");
            let backend = text(params, "backend").unwrap_or("");
            let detail = text(params, "detail").unwrap_or("");
            if !detail.is_empty() {
                let detail = connection_detail_text(lang, detail);
                if zh {
                    format!("已连接 {name}，{detail}")
                } else {
                    format!("Connected: {name}, {detail}")
                }
            } else {
                let label = match (model, firmware) {
                    (Some(m), Some(f)) => format!("{m}, FW {f}"),
                    (Some(m), None) => m.to_string(),
                    _ => name.to_string(),
                };
                let serial_suffix = serial
                    .filter(|s| !s.is_empty())
                    .map(|s| {
                        if zh {
                            format!("，序列号 {s}")
                        } else {
                            format!(", serial {s}")
                        }
                    })
                    .unwrap_or_default();
                if zh {
                    if backend.is_empty() {
                        format!("已连接 {label}{serial_suffix}")
                    } else {
                        format!("已连接 {label}{serial_suffix}（{backend}）")
                    }
                } else if backend.is_empty() {
                    format!("Connected {label}{serial_suffix}")
                } else {
                    format!("Connected {label}{serial_suffix} ({backend})")
                }
            }
        }
        ConnectionFailed => {
            let backend = text(params, "backend").unwrap_or("");
            let profile = text(params, "profile").unwrap_or("");
            if backend.is_empty() {
                if zh {
                    "连接编程器失败".into()
                } else {
                    "Failed to connect programmer".into()
                }
            } else if profile.is_empty() {
                if zh {
                    format!("连接编程器失败（{backend}）")
                } else {
                    format!("Failed to connect programmer ({backend})")
                }
            } else if zh {
                format!("连接编程器失败（{backend}，配置 {profile}）")
            } else {
                format!("Failed to connect programmer ({backend}, profile {profile})")
            }
        }
        DeviceDisconnected => {
            if zh {
                "已断开设备".into()
            } else {
                "Device disconnected".into()
            }
        }
        DeviceUnplugged => {
            if zh {
                "检测到编程器已拔出，已断开连接".into()
            } else {
                "Programmer unplugged; disconnected".into()
            }
        }
        ProgrammerOffline => {
            if zh {
                "当前连接的编程器已不在线，已断开连接".into()
            } else {
                "Programmer is no longer online; disconnected".into()
            }
        }
        DeviceSessionInvalidated => {
            if zh {
                "设备会话已失效".into()
            } else {
                "Device session invalidated".into()
            }
        }

        // ---- device configuration --------------------------------------
        SpiSpeedChanged => {
            let speed = text(params, "speed").unwrap_or("?");
            if zh {
                format!("XTW-5 SPI 速率已设置为 {speed}: 成功")
            } else {
                format!("XTW-5 SPI speed set to {speed}: ok")
            }
        }
        SpiSpeedChangeFailed => {
            if zh {
                "修改SPI速率失败".into()
            } else {
                "Failed to change SPI speed".into()
            }
        }
        SpiChannelChanged => {
            let ch = uint(params, "active_channel").unwrap_or(0);
            let ch_label = if zh {
                if ch == 0 {
                    "通道 0 (SPI1)"
                } else {
                    "通道 1 (SPI2)"
                }
            } else if ch == 0 {
                "channel 0 (SPI1)"
            } else {
                "channel 1 (SPI2)"
            };
            let setting = match params.get("setting") {
                Some(ParamValue::Channel(s)) if zh => match s {
                    omniprog_core::bus::SpiChannelSetting::Auto => "自动选择",
                    omniprog_core::bus::SpiChannelSetting::Fixed(0) => "通道 0 (SPI1)",
                    omniprog_core::bus::SpiChannelSetting::Fixed(_) => "通道 1 (SPI2)",
                },
                Some(ParamValue::Channel(s)) => match s {
                    omniprog_core::bus::SpiChannelSetting::Auto => "auto",
                    omniprog_core::bus::SpiChannelSetting::Fixed(0) => "channel 0 (SPI1)",
                    omniprog_core::bus::SpiChannelSetting::Fixed(_) => "channel 1 (SPI2)",
                },
                _ => "?",
            };
            let p0 = flag(params, "channel0_present").unwrap_or(false);
            let p1 = flag(params, "channel1_present").unwrap_or(false);
            if zh {
                format!(
                    "XTW-5 SPI 通道已切换为 {setting}（当前活动：{ch_label}，检测标志：通道0={}，通道1={}）",
                    if p0 { "有芯片" } else { "无" },
                    if p1 { "有芯片" } else { "无" }
                )
            } else {
                format!(
                    "XTW-5 SPI channel switched to {setting} (active: {ch_label}, presence: channel 0={}, channel 1={})",
                    if p0 { "chip present" } else { "none" },
                    if p1 { "chip present" } else { "none" }
                )
            }
        }
        SpiChannelChipLoaded => {
            let ch = uint(params, "channel").unwrap_or(0);
            let chip = text(params, "chip").unwrap_or("?");
            if zh {
                format!(
                    "{} 已加载芯片配置: {chip}（独立芯片型号与读写缓冲区）",
                    if ch == 0 {
                        "通道 0 (SPI1)"
                    } else {
                        "通道 1 (SPI2)"
                    }
                )
            } else {
                format!(
                    "{} loaded chip configuration: {chip} (independent chip model and read/write buffers)",
                    if ch == 0 {
                        "Channel 0 (SPI1)"
                    } else {
                        "Channel 1 (SPI2)"
                    }
                )
            }
        }
        SpiChannelNoChip => {
            let ch = uint(params, "channel").unwrap_or(0);
            if zh {
                format!(
                    "{} 当前尚未选择芯片（可独立检测或手动选择型号）",
                    if ch == 0 {
                        "通道 0 (SPI1)"
                    } else {
                        "通道 1 (SPI2)"
                    }
                )
            } else {
                format!(
                    "{} has no chip selected (detect or choose a model independently)",
                    if ch == 0 {
                        "Channel 0 (SPI1)"
                    } else {
                        "Channel 1 (SPI2)"
                    }
                )
            }
        }
        SpiChannelPresenceHint => {
            let ch = uint(params, "channel").unwrap_or(0);
            if zh {
                format!(
                    "提示: 0x31 检测标志显示 {} 当前未检测到芯片；仍按显式选择继续",
                    if ch == 0 {
                        "通道 0 (SPI1)"
                    } else {
                        "通道 1 (SPI2)"
                    }
                )
            } else {
                format!(
                    "Note: 0x31 presence flags show no chip on {}; continuing with the explicit selection",
                    if ch == 0 {
                        "Channel 0 (SPI1)"
                    } else {
                        "Channel 1 (SPI2)"
                    }
                )
            }
        }
        SpiChannelBoostDisabled => {
            if zh {
                "提示: 通道 1（SPI2）固定最高 18 MHz，读取翻倍/写入翻倍仅对通道 0（SPI1）有效，已关闭并禁用翻倍选项".into()
            } else {
                "Note: Channel 1 (SPI2) is capped at 18 MHz; read ×2/write ×2 apply only to Channel 0 (SPI1) and have been disabled".into()
            }
        }
        SpiChannelChangeFailed => {
            if zh {
                "切换XTW-5 SPI通道失败".into()
            } else {
                "Failed to switch XTW-5 SPI channel".into()
            }
        }
        SpiVccChanged => {
            let automatic = flag(params, "automatic").unwrap_or(false);
            let vcc = if automatic {
                if zh {
                    "自动（跟随芯片）"
                } else {
                    "auto (follow chip)"
                }
            } else {
                text(params, "vcc").unwrap_or("auto")
            };
            let chip_selected = flag(params, "chip_selected").unwrap_or(false);
            let suffix = match (zh, chip_selected) {
                (true, true) => "（已通过 0x39 下发）",
                (true, false) => "（选择芯片后首次配置时生效）",
                (false, true) => " (applied via 0x39)",
                (false, false) => " (applies on first configuration after chip selection)",
            };
            if zh {
                format!("XTW-5 SPI VCC 覆盖: {vcc}{suffix}")
            } else {
                format!("XTW-5 SPI VCC override: {vcc}{suffix}")
            }
        }
        SpiVccChangeFailed => {
            if zh {
                "设置 SPI VCC 失败".into()
            } else {
                "Failed to set SPI VCC".into()
            }
        }
        SpiWriteBoostChanged => {
            let on = flag(params, "enabled").unwrap_or(false);
            match (zh, on) {
                (true, true) => "XTW-5 写入 SPI 翻倍: 开启".into(),
                (true, false) => "XTW-5 写入 SPI 翻倍: 关闭".into(),
                (false, true) => "XTW-5 write SPI boost: on".into(),
                (false, false) => "XTW-5 write SPI boost: off".into(),
            }
        }
        SpiWriteBoostChangeFailed => {
            if zh {
                "设置写入翻倍失败".into()
            } else {
                "Failed to set write boost".into()
            }
        }
        SpiReadBoostChanged => {
            let on = flag(params, "enabled").unwrap_or(false);
            match (zh, on) {
                (true, true) => "XTW-5 读取 SPI 翻倍: 开启".into(),
                (true, false) => "XTW-5 读取 SPI 翻倍: 关闭".into(),
                (false, true) => "XTW-5 read SPI boost: on".into(),
                (false, false) => "XTW-5 read SPI boost: off".into(),
            }
        }
        SpiReadBoostChangeFailed => {
            if zh {
                "设置读取翻倍失败".into()
            } else {
                "Failed to set read boost".into()
            }
        }
        SpiTrainingFinished => {
            let speed = text(params, "speed").unwrap_or("?");
            let boost = flag(params, "read_boost").unwrap_or(false);
            let suggestion = if boost {
                if zh {
                    format!("{speed} + 读取翻倍（36 MHz）")
                } else {
                    format!("{speed} + read ×2 (36 MHz)")
                }
            } else {
                speed.to_string()
            };
            if zh {
                format!("SPI 训练结果建议: 使用 {suggestion}（已自动选择）")
            } else {
                format!("SPI training suggestion: use {suggestion} (auto-selected)")
            }
        }
        SpiTrainingFailed => with_failure_reason(
            lang,
            params,
            if zh {
                "SPI 训练失败"
            } else {
                "SPI training failed"
            }
            .into(),
        ),
        SpiTrainingLog => {
            let line = text(params, "line").unwrap_or("");
            if line.is_empty() {
                if zh {
                    "SPI 自动训练".into()
                } else {
                    "SPI auto training".into()
                }
            } else if zh {
                line.to_string()
            } else {
                translate_training_log(line)
            }
        }

        // ---- chip search / selection / detection -----------------------
        ChipsFound => {
            let query = text(params, "query").unwrap_or("");
            let total = uint(params, "total").unwrap_or(0);
            if zh {
                if query.is_empty() {
                    format!("芯片库已就绪：共 {total} 条")
                } else {
                    format!("找到 {total} 个匹配芯片（检索：{query}）")
                }
            } else if query.is_empty() {
                format!("Chip database ready: {total} entries")
            } else {
                format!("Found {total} matching chips (query: {query})")
            }
        }
        ChipSelected => {
            let size = uint(params, "size_bytes");
            let buffer_size = uint(params, "buffer_bytes");
            if zh {
                match (size, buffer_size) {
                    (Some(size), Some(buffer_size)) => format!(
                        "已选择 {chip}，容量 {}，双缓冲区 {}",
                        crate::i18n::fmt_bytes(size),
                        crate::i18n::fmt_bytes(buffer_size)
                    ),
                    (Some(size), None) => {
                        format!("已选择 {chip}，容量 {}", crate::i18n::fmt_bytes(size))
                    }
                    _ => format!("已选择 {chip}"),
                }
            } else {
                match (size, buffer_size) {
                    (Some(size), Some(buffer_size)) => format!(
                        "Selected {chip}, capacity {}, dual buffers {}",
                        crate::i18n::fmt_bytes(size),
                        crate::i18n::fmt_bytes(buffer_size)
                    ),
                    (Some(size), None) => {
                        format!("Selected {chip}, capacity {}", crate::i18n::fmt_bytes(size))
                    }
                    _ => format!("Selected {chip}"),
                }
            }
        }
        ChipSelectionCleared => {
            if zh {
                "已清除芯片选择".into()
            } else {
                "Chip selection cleared".into()
            }
        }
        ChipSelectionFailed => {
            let id = uint(params, "chip_id");
            if zh {
                match id {
                    Some(id) => format!("无法选择芯片（数据库 ID {id}）"),
                    None => "无法选择芯片".into(),
                }
            } else {
                match id {
                    Some(id) => format!("Failed to select chip (database id {id})"),
                    None => "Failed to select chip".into(),
                }
            }
        }
        ChipDetected => {
            let mode = text(params, "mode").unwrap_or("");
            let family = text(params, "family").unwrap_or("");
            let id = bytes_text(params, "id").unwrap_or_else(|| "-".into());
            let count = uint(params, "candidate_count").unwrap_or(0);
            if zh {
                match mode {
                    "detect_family" => format!("检测 {family}: ID {id}，候选 {count} 个"),
                    "detect_chip" => format!("芯片检测 {family}: ID {id}，候选 {count} 个"),
                    _ => format!("自动探测 {family}: ID {id}，候选 {count} 个"),
                }
            } else {
                let prefix = match mode {
                    "detect_family" => "Detection",
                    "detect_chip" => "Chip detection",
                    _ => "Auto probe",
                };
                format!("{prefix} {family}: ID {id}, {count} candidate(s)")
            }
        }
        ChipDetectionStarted => {
            let mode = text(params, "mode").unwrap_or("");
            let memory_ops = flag(params, "memory_ops").unwrap_or(false);
            let database_loaded = flag(params, "database_loaded").unwrap_or(true);
            if zh {
                match mode {
                    "detect_chip" => {
                        if memory_ops {
                            "芯片检测: 使用设备内置芯片检测并判断型号".into()
                        } else {
                            "芯片检测: 读取 JEDEC ID（0x9F）并判断型号".into()
                        }
                    }
                    "auto_probe" if !database_loaded => {
                        "连接后自动探测: 芯片数据库未加载，保持未选择".into()
                    }
                    "auto_probe" if memory_ops => "连接后自动探测: 使用设备内置芯片检测".into(),
                    _ => "连接后自动探测: 读取 0x9F（SPI NOR/NAND）".into(),
                }
            } else {
                match mode {
                    "detect_chip" if memory_ops => {
                        "Chip detection: using the programmer's built-in detection to identify the model"
                            .into()
                    }
                    "detect_chip" => {
                        "Chip detection: reading JEDEC ID (0x9F) and identifying the model".into()
                    }
                    "auto_probe" if !database_loaded => {
                        "Auto probe after connect: chip database not loaded; selection unchanged"
                            .into()
                    }
                    "auto_probe" if memory_ops => {
                        "Auto probe after connect: using the programmer's built-in detection".into()
                    }
                    _ => "Auto probe after connect: reading 0x9F (SPI NOR/NAND)".into(),
                }
            }
        }
        ChipDetectionNote => {
            let mode = text(params, "mode").unwrap_or("");
            let note = text(params, "note").unwrap_or("");
            let localized = crate::i18n::detection_note_code_text(lang, note);
            let prefix = if zh {
                match mode {
                    "detect_family" => "检测提示",
                    "detect_chip" => "芯片检测提示",
                    _ => "自动探测提示",
                }
            } else {
                match mode {
                    "detect_family" => "Detection note",
                    "detect_chip" => "Chip detection note",
                    _ => "Auto probe note",
                }
            };
            format!("{prefix}: {localized}")
        }
        ChipDetectionUniqueMatch => {
            let mode = text(params, "mode").unwrap_or("");
            let chip = detection_chip_summary(lang, params);
            if zh {
                let prefix = match mode {
                    "detect_family" => "检测",
                    "detect_chip" => "芯片检测",
                    _ => "自动探测",
                };
                format!("{prefix}: 唯一匹配，自动选择 {chip}")
            } else {
                let prefix = match mode {
                    "detect_family" => "Detection",
                    "detect_chip" => "Chip detection",
                    _ => "Auto probe",
                };
                format!("{prefix}: unique match, auto-selected {chip}")
            }
        }
        ChipDetectionMultipleCandidates => {
            let mode = text(params, "mode").unwrap_or("");
            let count = uint(params, "candidate_count").unwrap_or(0);
            if zh {
                let prefix = match mode {
                    "detect_family" => "检测",
                    "detect_chip" => "芯片检测",
                    _ => "自动探测",
                };
                format!("{prefix}: {count} 个候选，保持未选择，请手动确认")
            } else {
                let prefix = match mode {
                    "detect_family" => "Detection",
                    "detect_chip" => "Chip detection",
                    _ => "Auto probe",
                };
                format!("{prefix}: {count} candidate(s); selection unchanged, confirm manually")
            }
        }
        ChipDetectionNoMatch => {
            let mode = text(params, "mode").unwrap_or("");
            if zh {
                let prefix = match mode {
                    "detect_family" => "检测",
                    "detect_chip" => "芯片检测",
                    _ => "自动探测",
                };
                format!("{prefix}: 无匹配，保持未选择")
            } else {
                let prefix = match mode {
                    "detect_family" => "Detection",
                    "detect_chip" => "Chip detection",
                    _ => "Auto probe",
                };
                format!("{prefix}: no match; selection unchanged")
            }
        }
        ChipDetectionFailed => {
            let mode = text(params, "mode").unwrap_or("");
            let base = if zh {
                match mode {
                    "detect_family" => "检测失败",
                    "auto_probe" => "连接后自动探测失败（设备保持连接）",
                    _ => "芯片检测失败",
                }
            } else {
                match mode {
                    "detect_family" => "Detection failed",
                    "auto_probe" => "Automatic probe after connect failed (device stays connected)",
                    _ => "Chip detection failed",
                }
            };
            with_failure_reason(lang, params, base.into())
        }
        I2cDevicesFound => {
            let addrs = list_text(params, "addresses").unwrap_or_default();
            if zh {
                format!("发现 I2C 地址: {addrs}")
            } else {
                format!("Found I2C addresses: {addrs}")
            }
        }
        I2cNoDevicesFound => {
            if zh {
                "未发现 0x50..0x57 范围内的 I2C 器件".into()
            } else {
                "No I2C devices found in range 0x50..0x57".into()
            }
        }
        I2cProbeFailed => with_failure_reason(
            lang,
            params,
            if zh {
                "I2C 探测失败"
            } else {
                "I2C probe failed"
            }
            .into(),
        ),

        // ---- buffers / files -------------------------------------------
        BufferCreated => {
            let size = uint(params, "size_bytes").map(crate::i18n::fmt_bytes);
            if zh {
                match size {
                    Some(size) => format!("已为 {chip} 创建缓冲区（{size}）"),
                    None => format!("已为 {chip} 创建缓冲区"),
                }
            } else {
                match size {
                    Some(size) => format!("Buffer created for {chip} ({size})"),
                    None => format!("Buffer created for {chip}"),
                }
            }
        }
        BufferCleared => {
            let side = text(params, "side").unwrap_or("all");
            let label_zh = match side {
                "read" => "芯片读出",
                "write" => "写入缓冲",
                _ => "全部缓冲",
            };
            let label_en = match side {
                "read" => "chip readout",
                "write" => "write buffer",
                _ => "all buffers",
            };
            if zh {
                format!("已清空{label_zh}（芯片内容未改动）")
            } else {
                format!("Cleared {label_en} (chip contents unchanged)")
            }
        }
        BufferEdited => {
            let offset = uint(params, "offset").unwrap_or(0);
            if zh {
                format!("写入缓冲已在 0x{offset:08X} 修改")
            } else {
                format!("Write buffer edited at 0x{offset:08X}")
            }
        }
        BufferPasted | BufferInserted => {
            let insert = id == BufferInserted;
            let offset = uint(params, "offset").unwrap_or(0);
            let len = uint(params, "len").unwrap_or(0);
            let source_len = uint(params, "source_len").unwrap_or(len);
            let clipped = len < source_len;
            let end = offset.saturating_add(len);
            if zh {
                let verb = if insert {
                    "插入粘贴到写入缓冲"
                } else {
                    "覆盖粘贴到写入缓冲"
                };
                let clip = if clipped {
                    format!("（剪贴板 {source_len} 字节，超出末尾部分已截断）")
                } else {
                    String::new()
                };
                format!("{verb}：0x{offset:X}..0x{end:X}，{len} 字节{clip}")
            } else {
                let verb = if insert { "Inserted" } else { "Pasted" };
                let clip = if clipped {
                    format!(" (clipboard had {source_len} bytes; tail truncated)")
                } else {
                    String::new()
                };
                format!("{verb} into write buffer: 0x{offset:X}..0x{end:X}, {len} bytes{clip}")
            }
        }
        BufferFilled => {
            let value = uint(params, "value").unwrap_or(0);
            let pattern = params
                .get("pattern")
                .and_then(ParamValue::as_text)
                .unwrap_or("byte");
            let (offset, len) = params
                .get("range")
                .and_then(ParamValue::as_range)
                .map(|r| (r.offset, r.len))
                .unwrap_or((0, 0));
            let end = offset.saturating_add(len);
            match (pattern, zh) {
                ("word", true) => format!(
                    "已填充写入缓冲：0x{offset:X}..0x{end:X}，{len} 字节，字填充值 0x{value:04X}（小端）"
                ),
                ("word", false) => format!(
                    "Filled write buffer: 0x{offset:X}..0x{end:X}, {len} bytes, word value 0x{value:04X} (little-endian)"
                ),
                ("random", true) => {
                    format!("已填充写入缓冲：0x{offset:X}..0x{end:X}，{len} 字节，随机非 0xFF 填充")
                }
                ("random", false) => format!(
                    "Filled write buffer: 0x{offset:X}..0x{end:X}, {len} bytes, random non-0xFF fill"
                ),
                (_, true) => format!(
                    "已填充写入缓冲：0x{offset:X}..0x{end:X}，{len} 字节，填充值 0x{value:02X}"
                ),
                (_, false) => format!(
                    "Filled write buffer: 0x{offset:X}..0x{end:X}, {len} bytes, fill value 0x{value:02X}"
                ),
            }
        }
        BufferEditFailed => {
            if zh {
                "缓冲区修改失败".into()
            } else {
                "Buffer edit failed".into()
            }
        }
        BufferCopiedToWrite => {
            if flag(params, "swapped") == Some(true) {
                if zh {
                    "已交换写入缓冲与读出缓冲；写入缓冲现为原读出数据".into()
                } else {
                    "Swapped write and read buffers; write buffer now contains the former read data"
                        .into()
                }
            } else if zh {
                "已将读出缓冲完整复制到写入缓冲；读出缓冲保持不变".into()
            } else {
                "Copied the full read buffer into the write buffer; the read buffer is unchanged"
                    .into()
            }
        }
        BufferUnavailable => {
            if zh {
                "缓冲区不可用（请先连接设备并选择芯片）".into()
            } else {
                "Buffer unavailable (connect a device and select a chip first)".into()
            }
        }
        BufferRangeRead => {
            if zh {
                format!("已读取缓冲区范围 {range}")
            } else {
                format!("Read buffer range {range}")
            }
        }
        BufferRangeFailed => {
            if zh {
                format!("读取缓冲区范围失败 {range}")
            } else {
                format!("Failed to read buffer range {range}")
            }
        }
        FileLoaded => {
            let file = text(params, "path")
                .or_else(|| text(params, "file"))
                .unwrap_or("?");
            let bytes = uint(params, "bytes").unwrap_or(0);
            let offset = uint(params, "offset").unwrap_or(0);
            let ranges = uint(params, "ranges").unwrap_or(0);
            let crc = uint(params, "write_crc32").unwrap_or(0) as u32;
            let size = fmt_size_core(bytes);
            if zh {
                format!(
                    "已加载 {file} 到写入缓冲：{size}，{bytes} 字节，{ranges} 段，写入缓冲 CRC32=0x{crc:08X}"
                )
            } else if offset == 0 {
                format!(
                    "Loaded {file} into write buffer: {size}, {bytes} bytes, {ranges} ranges, write buffer CRC32=0x{crc:08X}"
                )
            } else {
                format!(
                    "Loaded {file} into write buffer (+0x{offset:X}): {size}, {bytes} bytes, {ranges} ranges, write buffer CRC32=0x{crc:08X}"
                )
            }
        }
        FileLoadFailed => {
            let file = text(params, "path")
                .or_else(|| text(params, "file"))
                .unwrap_or("?");
            if zh {
                format!("文件加载失败：{file}")
            } else {
                format!("File load failed: {file}")
            }
        }
        FileSaved => {
            let file = text(params, "path")
                .or_else(|| text(params, "file"))
                .unwrap_or("?");
            let source = text(params, "source").unwrap_or("write");
            let crc = uint(params, "crc32");
            let crc_text = crc
                .map(|crc| {
                    if zh {
                        format!("，CRC32=0x{crc:08X}")
                    } else {
                        format!(", CRC32=0x{crc:08X}")
                    }
                })
                .unwrap_or_default();
            let (offset, end, len) = range_bounds(params, "range").unwrap_or((0, 0, 0));
            let range_legacy = format!("0x{offset:X} - 0x{end:X}");
            let size = fmt_size_core(len);
            if zh {
                let label = if source == "read" {
                    "读出缓冲"
                } else {
                    "写入缓冲"
                };
                format!("已保存{label} {range_legacy} ({size}) 到 {file}{crc_text}")
            } else {
                let label = if source == "read" {
                    "chip readout"
                } else {
                    "write buffer"
                };
                format!("Saved {label} {range_legacy} ({size}) to {file}{crc_text}")
            }
        }
        FileSaveFailed => {
            let file = text(params, "path")
                .or_else(|| text(params, "file"))
                .unwrap_or("?");
            if zh {
                format!("文件保存失败：{file}")
            } else {
                format!("File save failed: {file}")
            }
        }
        ReadBufferInvalidated => {
            if zh {
                format!("芯片内容已变更，读回区域 {range} 已失效，请重新读取")
            } else {
                format!("Chip contents changed; readout range {range} is stale, read again")
            }
        }

        // ---- read-only operations --------------------------------------
        OperationStarted => {
            let op = text(params, "operation").unwrap_or("?");
            if zh {
                format!("操作开始：{op}")
            } else {
                format!("Operation started: {op}")
            }
        }
        OperationFinished => {
            if zh {
                "操作完成".into()
            } else {
                "Operation finished".into()
            }
        }
        OperationFailed => {
            if zh {
                "操作失败".into()
            } else {
                "Operation failed".into()
            }
        }
        ReadCompleted => completion_log_text(
            lang,
            if zh { "读取完成" } else { "Read complete" },
            if zh { "读取" } else { "read" },
            params,
        ),
        ReadFailed => with_failure_reason(
            lang,
            params,
            if zh {
                format!("读取失败{}", range_suffix(range))
            } else {
                format!("Read failed{}", range_suffix(range))
            },
        ),
        ReadBufferUpdated => {
            let crc = uint(params, "crc32")
                .map(|crc| {
                    if zh {
                        format!("（CRC32=0x{crc:08X}）")
                    } else {
                        format!(" (CRC32=0x{crc:08X})")
                    }
                })
                .unwrap_or_default();
            if zh {
                format!("读出缓冲已更新为芯片读取结果{crc}，写入缓冲保持不变")
            } else {
                format!("Read buffer updated from chip readback{crc}; write buffer unchanged")
            }
        }
        SlowVerifyPassed => {
            let crc = uint(params, "crc32").unwrap_or(0) as u32;
            if zh {
                format!("慢速校验通过: 读出缓冲与写入缓冲一致（CRC32=0x{crc:08X}）")
            } else {
                format!("Slow verify passed: read and write buffers match (CRC32=0x{crc:08X})")
            }
        }
        SlowVerifyFailed => {
            let read = uint(params, "read_crc32").unwrap_or(0) as u32;
            let write = uint(params, "write_crc32").unwrap_or(0) as u32;
            if zh {
                format!("慢速校验失败: 读出缓冲 CRC32=0x{read:08X}，写入缓冲 CRC32=0x{write:08X}")
            } else {
                format!(
                    "Slow verify failed: read buffer CRC32=0x{read:08X}, write buffer CRC32=0x{write:08X}"
                )
            }
        }
        SelectionReadAllFf => {
            if zh {
                "选区读取结果全为 0xFF（全空）".into()
            } else {
                "Selection readback is all 0xFF (blank)".into()
            }
        }
        OperationNote => {
            if zh {
                "操作提示".into()
            } else {
                "Operation note".into()
            }
        }
        PostVerifyCrc => {
            let subject = text(params, "subject").unwrap_or("write");
            let (offset, end, len) = range_bounds(params, "range").unwrap_or((0, 0, 0));
            let crc = uint(params, "crc32").unwrap_or(0) as u32;
            let passed = flag(params, "passed").unwrap_or(false);
            match (lang, subject, passed) {
                (Lang::Zh, "copy", true) => format!(
                    "复制后校验通过: 读回范围 0x{offset:X} - 0x{end:X}, 读回长度 0x{len:X}, CRC32=0x{crc:08X}"
                ),
                (Lang::Zh, "copy", false) => format!(
                    "复制后校验失败: 读回范围 0x{offset:X} - 0x{end:X}, 读回长度 0x{len:X}, CRC32=0x{crc:08X}"
                ),
                (Lang::Zh, _, true) => format!(
                    "写入后校验通过: 读回范围 0x{offset:X} - 0x{end:X}, 读回长度 0x{len:X}, CRC32=0x{crc:08X}"
                ),
                (Lang::Zh, _, false) => format!(
                    "写入后校验失败: 读回范围 0x{offset:X} - 0x{end:X}, 读回长度 0x{len:X}, CRC32=0x{crc:08X}"
                ),
                (Lang::En, "copy", true) => format!(
                    "Copy post-verify passed: readback range 0x{offset:X} - 0x{end:X}, length 0x{len:X}, CRC32=0x{crc:08X}"
                ),
                (Lang::En, "copy", false) => format!(
                    "Copy post-verify failed: readback range 0x{offset:X} - 0x{end:X}, length 0x{len:X}, CRC32=0x{crc:08X}"
                ),
                (Lang::En, _, true) => format!(
                    "Write post-verify passed: readback range 0x{offset:X} - 0x{end:X}, length 0x{len:X}, CRC32=0x{crc:08X}"
                ),
                (Lang::En, _, false) => format!(
                    "Write post-verify failed: readback range 0x{offset:X} - 0x{end:X}, length 0x{len:X}, CRC32=0x{crc:08X}"
                ),
            }
        }
        PostVerifySegmented => {
            let subject = text(params, "subject").unwrap_or("write");
            let passed = flag(params, "passed").unwrap_or(false);
            match (lang, subject, passed) {
                (Lang::Zh, "copy", true) => "复制后校验通过: 分段校验完成，未计算整段读回 CRC32".into(),
                (Lang::Zh, "copy", false) => "复制后校验失败: 复制操作未完成，分段校验未覆盖全部写入范围".into(),
                (Lang::Zh, _, true) => "写入后校验通过: 分段校验完成，未计算整段读回 CRC32".into(),
                (Lang::Zh, _, false) => "写入后校验失败: 写入操作未完成，分段校验未覆盖全部写入范围".into(),
                (Lang::En, "copy", true) => "Copy post-verify passed: segmented verification completed without a whole-range readback CRC32".into(),
                (Lang::En, "copy", false) => "Copy post-verify failed: copy did not complete; segmented verification did not cover the whole written range".into(),
                (Lang::En, _, true) => "Write post-verify passed: segmented verification completed without a whole-range readback CRC32".into(),
                (Lang::En, _, false) => "Write post-verify failed: write did not complete; segmented verification did not cover the whole written range".into(),
            }
        }
        CopyAlreadyEqual => {
            if zh {
                "片内复制: 目标芯片已与源芯片内容一致，无需擦写".into()
            } else {
                "Mass copy: destination chip already matches the source; no erase or program needed"
                    .into()
            }
        }
        WriteRealtimeDiffDone => {
            let mutated = flag(params, "mutated").unwrap_or(false);
            match (zh, mutated) {
                (true, true) => "实时差分按擦除单元分段完成；已修改段的读出缓冲基线已失效，未变化段保持有效".into(),
                (true, false) => "实时差分按擦除单元分段完成；各段均无差异，未修改芯片；读出缓冲已更新".into(),
                (false, true) => "Realtime differential finished per erase-unit segment; modified segments' read-buffer baselines are stale, unchanged segments remain valid".into(),
                (false, false) => "Realtime differential finished per erase-unit segment; no differences found, chip unchanged, read buffer updated".into(),
            }
        }
        WriteFullDiffDone => {
            let mutated = flag(params, "mutated").unwrap_or(false);
            match (zh, mutated) {
                (true, true) => "全量差分完成；芯片已修改，读出缓冲在该范围的基线已失效；如需再次差分写入请先重新读取".into(),
                (true, false) => "全量差分完成；无差异，未修改芯片".into(),
                (false, true) => "Full-range differential finished; chip modified, read-buffer baseline in range is stale; read again before another differential write".into(),
                (false, false) => "Full-range differential finished; no differences, chip unchanged".into(),
            }
        }
        WriteSkipBlankDone => {
            let mutated = flag(params, "mutated").unwrap_or(false);
            match (zh, mutated) {
                (true, true) => "跳空写入完成；芯片已修改，读出缓冲在该范围的基线已失效；如需再次差分写入请先重新读取".into(),
                (true, false) => "跳空写入完成；写入缓冲目标范围全为 0xFF，未修改芯片".into(),
                (false, true) => "Skip-blank write finished; chip modified, read-buffer baseline in range is stale; read again before another differential write".into(),
                (false, false) => "Skip-blank write finished; write buffer target range is all 0xFF, chip unchanged".into(),
            }
        }
        WriteReadBufferStale => {
            if zh {
                "读出缓冲在该范围已失效（芯片内容已变化）；如需再次差分写入请先重新读取".into()
            } else {
                "Read buffer is stale in that range (chip contents changed); read again before another differential write".into()
            }
        }
        EraseDoneHint => {
            if zh {
                "设备内容已擦除；写入缓冲保持不变；读出缓冲该范围已失效，可点击读取刷新".into()
            } else {
                "Device contents erased; write buffer unchanged; read buffer is stale in that range and can be refreshed with Read".into()
            }
        }
        VerifyPassed => completion_log_text(
            lang,
            if zh { "校验通过" } else { "Verify passed" },
            if zh { "校验" } else { "verify" },
            params,
        ),
        VerifySkipped => {
            if zh {
                "已跳过校验".into()
            } else {
                "Verify skipped".into()
            }
        }
        VerifyFailed => {
            let offset = uint(params, "offset");
            let exp = uint(params, "expected");
            let act = uint(params, "actual");
            let base = match (zh, offset, exp, act) {
                (true, Some(o), Some(e), Some(a)) => {
                    format!("校验失败：首个不匹配位于 0x{o:08X}（期望 0x{e:02X}，实际 0x{a:02X}）")
                }
                (true, Some(o), _, _) => format!("校验失败：首个不匹配位于 0x{o:08X}"),
                (true, _, _, _) => "校验失败：芯片回读与写入缓冲不一致".to_string(),
                (false, Some(o), Some(e), Some(a)) => format!(
                    "Verify failed: first mismatch at 0x{o:08X} (expected 0x{e:02X}, actual 0x{a:02X})"
                ),
                (false, Some(o), _, _) => format!("Verify failed: first mismatch at 0x{o:08X}"),
                (false, _, _, _) => "Verify failed: chip readback differs from write buffer".into(),
            };
            if offset.is_none() {
                with_failure_reason(lang, params, base)
            } else {
                base
            }
        }
        ChipIdPassed => {
            let family = text(params, "family").unwrap_or(chip);
            let act = bytes_text(params, "actual").unwrap_or_default();
            if zh {
                format!("ID 校验通过: {family} ID {act}")
            } else {
                format!("ID check passed: {family} ID {act}")
            }
        }
        ChipIdSkipped => {
            let family = text(params, "family").unwrap_or(chip);
            let raw_note = text(params, "note").unwrap_or("该芯片不提供标准 ID");
            let note = chip_id_note_text(lang, raw_note);
            if zh {
                format!("ID 校验跳过: {family}，{note}")
            } else {
                format!("ID check skipped: {family}, {note}")
            }
        }
        ChipIdFailed => with_failure_reason(
            lang,
            params,
            if zh {
                "ID 校验失败"
            } else {
                "ID check failed"
            }
            .into(),
        ),
        BlankCheckPassed => completion_log_text(
            lang,
            if zh {
                "查空通过（全为 0xFF）"
            } else {
                "Blank check passed (all 0xFF)"
            },
            if zh { "查空" } else { "blank check" },
            params,
        ),
        BlankCheckFailed => {
            let offset = uint(params, "offset");
            let base = if zh {
                match offset {
                    Some(o) => format!("查空未通过：首个非空字节位于 0x{o:08X}"),
                    None => format!("查空未通过{}", range_suffix(range)),
                }
            } else {
                match offset {
                    Some(o) => format!("Blank check failed: first non-blank byte at 0x{o:08X}"),
                    None => format!("Blank check failed{}", range_suffix(range)),
                }
            };
            if offset.is_none() {
                with_failure_reason(lang, params, base)
            } else {
                base
            }
        }
        PatternCheckPassed => {
            let pattern = text(params, "pattern").unwrap_or("");
            let title = if zh {
                format!("图案检查通过（全为 {pattern}）")
            } else {
                format!("Pattern check passed (all {pattern})")
            };
            completion_log_text(
                lang,
                &title,
                if zh { "图案检查" } else { "pattern check" },
                params,
            )
        }
        PatternCheckFailed => {
            let offset = uint(params, "offset");
            let base = if zh {
                match offset {
                    Some(o) => format!("图案检查失败：首个不匹配位于 0x{o:08X}"),
                    None => "图案检查失败".to_string(),
                }
            } else {
                match offset {
                    Some(o) => format!("Pattern check failed: first mismatch at 0x{o:08X}"),
                    None => "Pattern check failed".to_string(),
                }
            };
            if offset.is_none() {
                with_failure_reason(lang, params, base)
            } else {
                base
            }
        }
        SecurityRegisterRead => {
            let number = uint(params, "number").unwrap_or(0);
            let bytes = uint(params, "bytes").unwrap_or(0);
            let address = uint(params, "address").unwrap_or(0);
            let crc = uint(params, "crc32").unwrap_or(0) as u32;
            let ms = uint(params, "elapsed_ms").unwrap_or(0);
            if zh {
                format!(
                    "安全寄存器 {number} 读取完成: 地址 0x{address:04X}, {bytes} B, CRC32=0x{crc:08X}, {ms} ms"
                )
            } else {
                format!(
                    "Security Register {number} read complete: address 0x{address:04X}, {bytes} B, CRC32=0x{crc:08X}, {ms} ms"
                )
            }
        }
        SecurityRegisterReadFailed => {
            if zh {
                "读取安全寄存器失败".into()
            } else {
                "Security register read failed".into()
            }
        }
        SecurityRegisterWritten => {
            let number = uint(params, "number").unwrap_or(0);
            let bytes = uint(params, "bytes").unwrap_or(0);
            let address = uint(params, "address").unwrap_or(0);
            let crc = uint(params, "crc32").unwrap_or(0) as u32;
            let ms = uint(params, "elapsed_ms").unwrap_or(0);
            if zh {
                format!(
                    "安全寄存器 {number} 写入完成: 地址 0x{address:04X}, {bytes} B, CRC32=0x{crc:08X}, {ms} ms"
                )
            } else {
                format!(
                    "Security Register {number} write complete: address 0x{address:04X}, {bytes} B, CRC32=0x{crc:08X}, {ms} ms"
                )
            }
        }
        SecurityRegisterWriteFailed => {
            if zh {
                "写入安全寄存器失败".into()
            } else {
                "Write security register failed".into()
            }
        }
        SecurityRegisterErased => {
            let number = uint(params, "number").unwrap_or(0);
            let address = uint(params, "address").unwrap_or(0);
            let ms = uint(params, "elapsed_ms").unwrap_or(0);
            if zh {
                format!("安全寄存器 {number} 擦除完成: 地址 0x{address:04X}, {ms} ms")
            } else {
                format!(
                    "Security Register {number} erase complete: address 0x{address:04X}, {ms} ms"
                )
            }
        }
        SecurityRegisterEraseFailed => {
            if zh {
                "擦除安全寄存器失败".into()
            } else {
                "Erase security register failed".into()
            }
        }
        SfdpRead => {
            let major = uint(params, "major").unwrap_or(0);
            let minor = uint(params, "minor").unwrap_or(0);
            let page = uint(params, "page_size").unwrap_or(0);
            let ops = uint(params, "erase_ops").unwrap_or(0);
            let density = uint(params, "density_bytes")
                .map(|d| format!("0x{d:X}"))
                .unwrap_or_else(|| {
                    if zh {
                        "未知".into()
                    } else {
                        "unknown".into()
                    }
                });
            if zh {
                format!("SFDP {major}.{minor}: 密度 {density}，页 {page} B，擦除指令 {ops} 条")
            } else {
                format!(
                    "SFDP {major}.{minor}: density {density}, page {page} B, {ops} erase command(s)"
                )
            }
        }
        SfdpFailed => with_failure_reason(
            lang,
            params,
            if zh {
                "SFDP 读取失败"
            } else {
                "SFDP read failed"
            }
            .into(),
        ),
        BadBlocksScanned => {
            let count = uint(params, "count").unwrap_or(0);
            let blocks = match params.get("blocks") {
                Some(ParamValue::UintList(items)) => items.clone(),
                _ => Vec::new(),
            };
            if zh {
                if count == 0 {
                    "未发现坏块".into()
                } else {
                    format!(
                        "发现 {count} 个坏块: {}",
                        blocks
                            .iter()
                            .take(64)
                            .map(|b| b.to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                }
            } else if count == 0 {
                "No bad blocks found".into()
            } else {
                format!(
                    "Found {count} bad block(s): {}",
                    blocks
                        .iter()
                        .take(64)
                        .map(|b| b.to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }
        }
        BadBlocksFailed => with_failure_reason(
            lang,
            params,
            if zh {
                "坏块扫描失败"
            } else {
                "Bad-block scan failed"
            }
            .into(),
        ),
        BenchmarkCompleted => completion_log_text(
            lang,
            if zh {
                "测速完成"
            } else {
                "Benchmark complete"
            },
            if zh { "测速" } else { "benchmark" },
            params,
        ),
        BenchmarkFailed => with_failure_reason(
            lang,
            params,
            if zh {
                "测速失败"
            } else {
                "Benchmark failed"
            }
            .into(),
        ),
        BackupSaved => {
            let dir = text(params, "dir").unwrap_or("?");
            let files = uint(params, "files").unwrap_or(0);
            if zh {
                format!("备份已保存到 {dir}（{files} 个文件）")
            } else {
                format!("Backup saved to {dir} ({files} files)")
            }
        }
        BackupSaveFailed => {
            if zh {
                "备份保存失败".into()
            } else {
                "Backup save failed".into()
            }
        }
        OperationCancelled => {
            if zh {
                "操作已取消".into()
            } else {
                "Operation cancelled".into()
            }
        }
        OperationTimedOut => {
            if zh {
                "操作超时".into()
            } else {
                "Operation timed out".into()
            }
        }

        // ---- safety gate ------------------------------------------------
        MutationPrepared => {
            let mutation = text(params, "mutation").unwrap_or("mutation");
            if zh {
                format!("写入准备就绪：{mutation} {range}（一次性令牌已签发）")
            } else {
                format!("Mutation prepared: {mutation} {range} (single-use token issued)")
            }
        }
        MutationCompleted => {
            if zh {
                "写入操作完成".into()
            } else {
                "Mutation completed".into()
            }
        }
        MutationFailed => {
            if zh {
                "写入操作失败".into()
            } else {
                "Mutation failed".into()
            }
        }
        MutationBlockedReadOnly => {
            let reason = message_text(params, "reason").unwrap_or("ReadOnlyUnvalidatedFirmware");
            let model = text(params, "model").or_else(|| text(params, "chip"));
            let firmware = text(params, "firmware");
            let explanation = read_only_reason_text(
                lang,
                MessageId::ReadOnlyUnvalidatedFirmware,
                model,
                firmware,
            );
            let _ = reason;
            if explanation.is_empty() {
                if zh {
                    "已阻止写入：设备只读".into()
                } else {
                    "Mutation blocked: device is read-only".into()
                }
            } else {
                format!(
                    "{}: {explanation}",
                    if zh {
                        "已阻止写入"
                    } else {
                        "Mutation blocked"
                    }
                )
            }
        }
        MutationBlockedIndeterminate => {
            if zh {
                "已阻止写入：芯片状态不确定，请先重新检测芯片".into()
            } else {
                "Mutation blocked: chip state is indeterminate; re-detect the chip first".into()
            }
        }
        MutationBlockedNoSession => {
            if zh {
                "已阻止写入：尚未连接编程器".into()
            } else {
                "Mutation blocked: no programmer session is open".into()
            }
        }
        MutationBlockedNoChip => {
            if zh {
                "已阻止写入：尚未选择芯片".into()
            } else {
                "Mutation blocked: no chip is selected".into()
            }
        }
        MutationBlockedChannelAuto => {
            if zh {
                "已阻止写入：双通道编程器需要先选择明确通道（CH0 或 CH1）".into()
            } else {
                "Mutation blocked: dual-channel programmer requires an explicit channel (CH0 or CH1)".into()
            }
        }
        MutationBlockedUnsupportedChannel => {
            let is_copy = text(params, "mutation") == Some("copy_to_second_chip");
            if is_copy {
                let src = uint(params, "source_channel");
                let dst = uint(params, "destination_channel");
                if src.is_some() && src == dst {
                    if zh {
                        "复制源通道与目标通道不能相同".into()
                    } else {
                        "Copy source and destination channels must differ".into()
                    }
                } else if src.is_some_and(|c| c > 1) || dst.is_some_and(|c| c > 1) {
                    if zh {
                        "XTW-5 SPI 通道无效（仅支持 0/1）".into()
                    } else {
                        "Invalid XTW-5 SPI channel (0/1 only)".into()
                    }
                } else if zh {
                    "当前编程器/固件不支持显式 SPI 通道选择".into()
                } else {
                    "Current programmer/firmware does not support explicit SPI channel selection"
                        .into()
                }
            } else if zh {
                "已阻止写入：通道选择无效或当前不可用".into()
            } else {
                "Mutation blocked: channel setting is invalid or unavailable".into()
            }
        }
        MutationBlockedChipMismatch => {
            let expected = bytes_text(params, "expected");
            let actual = bytes_text(params, "actual");
            match (zh, expected, actual) {
                (true, Some(e), Some(a)) => {
                    format!("已阻止写入：所选芯片与实测 ID 不一致（期望 {e}，实测 {a}）")
                }
                (true, _, _) => "已阻止写入：所选芯片与实测 ID 不一致".into(),
                (false, Some(e), Some(a)) => format!(
                    "Mutation blocked: selected chip differs from detected ID (expected {e}, detected {a})"
                ),
                (false, _, _) => "Mutation blocked: selected chip differs from detected ID".into(),
            }
        }
        MutationBlockedChipNotWritable => {
            if text(params, "mutation") == Some("copy_to_second_chip") {
                if zh {
                    format!("{chip}: 量产复制目标芯片不可写")
                } else {
                    format!("{chip}: Production copy destination is not writable")
                }
            } else if zh {
                format!("已阻止写入：芯片 {chip} 不可写或几何参数不受支持")
            } else {
                format!(
                    "Mutation blocked: chip {chip} is not writable or its geometry is unsupported"
                )
            }
        }
        MutationBlockedChipIdentityUnverifiable => {
            if zh {
                format!("已阻止写入：无法通过标准 ID 复核芯片 {chip} 的身份")
            } else {
                format!(
                    "Mutation blocked: chip {chip} identity cannot be re-verified via a standard ID"
                )
            }
        }
        MutationBlockedTokenInvalid => {
            let reason = text(params, "invalidation_reason").unwrap_or("consumed_or_unknown");
            let reason_zh = match reason {
                "consumed_or_unknown" => "令牌已使用或不存在",
                "buffer_changed" => "缓冲区已变化",
                "settings_changed" | "device_config_changed" => "设备设置已变化",
                "chip_changed" => "芯片选择已变化",
                "session_changed" | "disconnected" => "设备会话已变化或断开",
                "state_changed" => "操作状态已变化",
                _ => "前置条件已变化",
            };
            let reason_en = match reason {
                "consumed_or_unknown" => "token consumed or unknown",
                "buffer_changed" => "buffer changed",
                "settings_changed" | "device_config_changed" => "settings changed",
                "chip_changed" => "chip selection changed",
                "session_changed" | "disconnected" => "session changed or disconnected",
                "state_changed" => "state changed",
                _ => "precondition changed",
            };
            if zh {
                format!("已阻止执行：操作令牌失效（{reason_zh}），请重新准备")
            } else {
                format!("Execution blocked: operation token invalid ({reason_en}); prepare again")
            }
        }
        MutationBlockedSessionChanged => {
            if zh {
                "已阻止执行：签发令牌的设备会话已变更".into()
            } else {
                "Execution blocked: the programmer session changed after the token was issued"
                    .into()
            }
        }
        MutationBlockedDeviceChanged => {
            if zh {
                "已阻止执行：编程器型号/固件已变化".into()
            } else {
                "Execution blocked: programmer model/firmware changed".into()
            }
        }
        MutationBlockedChannelChanged => {
            if zh {
                "已阻止执行：SPI 通道已变化".into()
            } else {
                "Execution blocked: SPI channel changed".into()
            }
        }
        MutationBlockedChipChanged => {
            if zh {
                "已阻止执行：芯片选择或实测身份已变化".into()
            } else {
                "Execution blocked: chip selection or detected identity changed".into()
            }
        }
        MutationBlockedGeometryChanged => {
            if zh {
                "已阻止执行：芯片几何参数已变化".into()
            } else {
                "Execution blocked: chip geometry changed".into()
            }
        }
        MutationBlockedSettingsChanged => {
            if zh {
                "已阻止执行：速度/电压/加速设置已变化".into()
            } else {
                "Execution blocked: speed/VCC/boost settings changed".into()
            }
        }
        MutationBlockedBufferChanged => {
            if zh {
                "已阻止执行：缓冲区内容或 revision 已变化".into()
            } else {
                "Execution blocked: buffer contents or revision changed".into()
            }
        }
        MutationBlockedRangeInvalid => {
            if zh {
                format!("已阻止执行：范围无效 {range}")
            } else {
                format!("Execution blocked: invalid range {range}")
            }
        }
        MutationBlockedUnsupported => {
            let mutation = text(params, "mutation").unwrap_or("mutation");
            if zh {
                format!("已阻止执行：{mutation} 已分类为写操作，但当前版本尚未实现")
            } else {
                format!(
                    "Execution blocked: {mutation} is classified as a mutation but is not implemented yet"
                )
            }
        }
        TokenIssued => {
            let id = uint(params, "token_id").unwrap_or(0);
            if zh {
                format!("已签发一次性操作令牌 #{id}")
            } else {
                format!("Single-use operation token #{id} issued")
            }
        }
        TokenConsumed => {
            let id = uint(params, "token_id").unwrap_or(0);
            if zh {
                format!("操作令牌 #{id} 已使用")
            } else {
                format!("Operation token #{id} consumed")
            }
        }
        TokenInvalidated => {
            let count = uint(params, "count").unwrap_or(0);
            let reason = text(params, "reason").unwrap_or("");
            let (rz, re) = match reason {
                "buffer_changed" => ("缓冲区已变化", "buffer changed"),
                "settings_changed" => ("设置已变化", "settings changed"),
                "chip_changed" => ("芯片选择已变化", "chip changed"),
                "device_config_changed" => ("设备配置已变化", "device config changed"),
                "state_changed" => ("状态已变化", "state changed"),
                "session_changed" => ("会话已变化", "session changed"),
                "disconnected" => ("设备已断开", "disconnected"),
                _ => ("状态已变化", "state changed"),
            };
            if zh {
                format!("已作废 {count} 个待执行令牌（{rz}）")
            } else {
                format!("Invalidated {count} pending token(s) ({re})")
            }
        }
        IndeterminateStateEntered => {
            let mutation = text(params, "mutation").unwrap_or("mutation");
            if zh {
                format!("状态不确定：{mutation} 被中断，受影响区域不可信；请重新检测芯片后再继续")
            } else {
                format!(
                    "State indeterminate: {mutation} was interrupted; affected region is unreliable; re-detect the chip before continuing"
                )
            }
        }
        IndeterminateStateCleared => {
            if zh {
                "状态不确定已解除：重新检测成功".into()
            } else {
                "Indeterminate state cleared after successful re-detection".into()
            }
        }
        ChipRedetected => {
            if zh {
                "芯片已重新检测".into()
            } else {
                "Chip re-detected".into()
            }
        }
        ReadOnlyUnvalidatedFirmware => {
            let model = text(params, "model");
            let firmware = text(params, "firmware");
            read_only_reason_text(
                lang,
                MessageId::ReadOnlyUnvalidatedFirmware,
                model,
                firmware,
            )
        }

        // ---- generic command rejection ---------------------------------
        UnsupportedOperation => {
            if zh {
                "不支持此命令".into()
            } else {
                "Unsupported operation".into()
            }
        }
        NotImplemented => {
            if zh {
                "该功能尚未实现".into()
            } else {
                "Not implemented yet".into()
            }
        }
        AlreadyRunning => {
            if zh {
                "已有操作进行中".into()
            } else {
                "An operation is already running".into()
            }
        }
        NotConnected => {
            if zh {
                "尚未连接设备".into()
            } else {
                "Not connected to a device".into()
            }
        }
        NotFound => {
            if zh {
                "未找到请求的对象".into()
            } else {
                "Requested object not found".into()
            }
        }

        // ---- mutation completion ---------------------------------------
        WriteCompleted => completion_log_text(
            lang,
            if zh { "写入完成" } else { "Write complete" },
            if zh { "写入" } else { "write" },
            params,
        ),
        WriteFailed => with_failure_reason(
            lang,
            params,
            if zh {
                format!("写入失败{}", range_suffix(range))
            } else {
                format!("Write failed{}", range_suffix(range))
            },
        ),
        EraseCompleted => completion_log_text(
            lang,
            if zh { "擦除完成" } else { "Erase complete" },
            if zh { "擦除" } else { "erase" },
            params,
        ),
        EraseFailed => with_failure_reason(
            lang,
            params,
            if zh {
                format!("擦除失败{}", range_suffix(range))
            } else {
                format!("Erase failed{}", range_suffix(range))
            },
        ),
        MutationBlockedCopySource => {
            let channel = uint(params, "source_channel").unwrap_or(0);
            let chip = text(params, "source_chip").or_else(|| text(params, "chip"));
            if chip.is_none() {
                if zh {
                    format!(
                        "{} 尚未选择芯片（请先切换到该通道检测或选择芯片型号）",
                        crate::i18n::channel_label_for_log(lang, channel as u8)
                    )
                } else {
                    format!(
                        "{}: no chip selected (switch to this channel and detect or select a chip first)",
                        crate::i18n::channel_label_for_log(lang, channel as u8)
                    )
                }
            } else if zh {
                format!(
                    "已阻止量产复制：SPI{} 源芯片 {} 不可写或不受支持",
                    channel + 1,
                    chip.unwrap_or("?")
                )
            } else {
                format!(
                    "Mass copy blocked: SPI{} source chip {} is not writable or unsupported",
                    channel + 1,
                    chip.unwrap_or("?")
                )
            }
        }
        MutationBlockedCopyDestination => {
            let channel = uint(params, "destination_channel").unwrap_or(1);
            let chip = text(params, "destination_chip").or_else(|| text(params, "chip"));
            if chip.is_none() {
                if zh {
                    format!(
                        "{} 尚未选择芯片（请先切换到该通道检测或选择芯片型号）",
                        crate::i18n::channel_label_for_log(lang, channel as u8)
                    )
                } else {
                    format!(
                        "{}: no chip selected (switch to this channel and detect or select a chip first)",
                        crate::i18n::channel_label_for_log(lang, channel as u8)
                    )
                }
            } else if zh {
                format!(
                    "已阻止量产复制：SPI{} 目标芯片 {} 不可写或不受支持",
                    channel + 1,
                    chip.unwrap_or("?")
                )
            } else {
                format!(
                    "Mass copy blocked: SPI{} destination chip {} is not writable or unsupported",
                    channel + 1,
                    chip.unwrap_or("?")
                )
            }
        }
        MutationBlockedCopyGeometry => {
            if zh {
                "量产（片内复制）目前仅支持 SPI NOR 芯片".into()
            } else {
                "Production copy currently supports SPI NOR chips only".into()
            }
        }
        MutationBlockedCopySizeMismatch => {
            let src = uint(params, "source_size_bytes").unwrap_or(0);
            let dst = uint(params, "destination_size_bytes").unwrap_or(0);
            let src_name = text(params, "source_chip").unwrap_or("?");
            let dst_name = text(params, "destination_chip").unwrap_or("?");
            if zh {
                format!(
                    "量产复制要求源芯片与目标芯片容量一致：源 {src_name}（{}），目标 {dst_name}（{}）",
                    crate::i18n::fmt_bytes(src),
                    crate::i18n::fmt_bytes(dst)
                )
            } else {
                format!(
                    "Production copy requires the source and destination chips to have the same capacity: source {src_name} ({}), destination {dst_name} ({})",
                    crate::i18n::fmt_bytes(src),
                    crate::i18n::fmt_bytes(dst)
                )
            }
        }
        CopyStartedLog => {
            let src_ch = uint(params, "source_channel").unwrap_or(0);
            let dst_ch = uint(params, "destination_channel").unwrap_or(1);
            let src_chip = text(params, "source_chip").unwrap_or("?");
            let dst_chip = text(params, "destination_chip").unwrap_or("?");
            let size = uint(params, "size_bytes").unwrap_or(0);
            if zh {
                let src_label = omniprog_core::bus::spi_channel_label(src_ch as u8);
                let dst_label = omniprog_core::bus::spi_channel_label(dst_ch as u8);
                format!(
                    "量产复制开始: {src_label} [{src_chip}] → {dst_label} [{dst_chip}]，整片 0x0 - 0x{size:X}（{size} 字节），目标使用基线差分 RMW"
                )
            } else {
                format!(
                    "Mass copy start: channel {src_ch} (SPI{}) [{src_chip}] → channel {dst_ch} (SPI{}) [{dst_chip}], full chip 0x0 - 0x{size:X} ({size} bytes), destination uses baseline differential RMW",
                    src_ch + 1,
                    dst_ch + 1
                )
            }
        }
        CopyCompleted => completion_log_text(
            lang,
            if zh {
                "片内复制完成"
            } else {
                "Mass copy complete"
            },
            if zh { "片内复制" } else { "mass copy" },
            params,
        ),
        CopyFailed => {
            let src_ch = uint(params, "source_channel").unwrap_or(0) + 1;
            let dst_ch = uint(params, "destination_channel").unwrap_or(1) + 1;
            with_failure_reason(
                lang,
                params,
                if zh {
                    format!("量产复制失败：SPI{src_ch} → SPI{dst_ch}")
                } else {
                    format!("Mass copy failed: SPI{src_ch} → SPI{dst_ch}")
                },
            )
        }
        FirmwareUpdated => {
            let firmware = text(params, "firmware").unwrap_or("—");
            let path = text(params, "path").unwrap_or("");
            let ms = uint(params, "elapsed_ms").unwrap_or(0);
            if zh {
                format!("XTW-5 固件更新成功：{firmware}（{path}），用时 {ms} ms")
            } else {
                format!("XTW-5 firmware updated: {firmware} ({path}) in {ms} ms")
            }
        }
        FirmwareUpdateFailed => {
            let path = text(params, "path").unwrap_or("");
            if zh {
                format!("XTW-5 固件更新失败：{path}；请重新连接或再次选择官方 .iap 固件恢复")
            } else {
                format!(
                    "XTW-5 firmware update failed: {path}; reconnect or pick the official .iap package to recover"
                )
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SecurityFailureOp {
    Read,
    Write,
    Erase,
}

impl SecurityFailureOp {
    fn title(self, lang: Lang) -> &'static str {
        match (self, lang) {
            (Self::Read, Lang::Zh) => "读取安全寄存器失败",
            (Self::Read, Lang::En) => "Security register read failed",
            (Self::Write, Lang::Zh) => "写入安全寄存器失败",
            (Self::Write, Lang::En) => "Write security register failed",
            (Self::Erase, Lang::Zh) => "擦除安全寄存器失败",
            (Self::Erase, Lang::En) => "Erase security register failed",
        }
    }
}

fn security_op_from_mutation(params: &Params) -> Option<SecurityFailureOp> {
    match text(params, "mutation")? {
        "security_register_write" => Some(SecurityFailureOp::Write),
        "security_register_erase" => Some(SecurityFailureOp::Erase),
        _ => None,
    }
}

fn error_code_param(params: &Params, key: &str) -> Option<ErrorCode> {
    match params.get(key)? {
        ParamValue::ErrorCode(code) => Some(*code),
        _ => None,
    }
}

fn security_reason_detail(lang: Lang, params: &Params, reason: &str) -> Option<String> {
    let zh = lang == Lang::Zh;
    let detail = match reason {
        "no_session" => match lang {
            Lang::Zh => "尚未连接编程器".into(),
            Lang::En => "Not connected to programmer".into(),
        },
        "no_chip" => match lang {
            Lang::Zh => "尚未选择芯片".into(),
            Lang::En => "No chip selected".into(),
        },
        "profile_missing" => match lang {
            Lang::Zh => "当前芯片没有受支持的安全寄存器配置".into(),
            Lang::En => "No supported security-register profile for this chip".into(),
        },
        "index_out_of_range" => {
            let index = uint(params, "index").unwrap_or(0);
            match lang {
                Lang::Zh => format!("安全寄存器索引 {index} 超出范围"),
                Lang::En => format!("Security register index {index} out of range"),
            }
        }
        "no_write_opcode" => {
            let chip = text(params, "chip").unwrap_or("?");
            let manufacturer = text(params, "manufacturer").unwrap_or("");
            if manufacturer.is_empty() {
                format!("unsupported: {chip} security-register profile has no program command")
            } else {
                format!(
                    "unsupported: {chip} ({manufacturer}) security-register profile has no program command"
                )
            }
        }
        "no_erase_opcode" => match lang {
            Lang::Zh => "当前芯片的安全寄存器配置不支持擦除命令".into(),
            Lang::En => "This chip's security-register profile does not support erase".into(),
        },
        "data_length_mismatch" => {
            let number = uint(params, "number").unwrap_or(0);
            let actual = uint(params, "actual_len").unwrap_or(0);
            let expected = uint(params, "expected_len").unwrap_or(0);
            if zh {
                format!("安全寄存器 {number} 数据长度 {actual} 与寄存器大小 {expected} 不一致")
            } else {
                format!(
                    "Security Register {number} data length {actual} does not match register size {expected}"
                )
            }
        }
        _ => return None,
    };
    Some(detail)
}

/// Legacy "title: detail" pair for security-register failures, including the
/// prepare-gate rejections that correspond to the legacy service's local
/// validation. Returns `None` for generic safety-gate rejections so they keep
/// the engine's own localized wording.
pub fn security_failure_parts(
    lang: Lang,
    id: MessageId,
    params: &Params,
    detail: Option<&str>,
) -> Option<(String, String)> {
    use MessageId::*;
    let detail = detail.filter(|d| !d.is_empty());
    let (op, forced_reason) = match id {
        SecurityRegisterReadFailed => (SecurityFailureOp::Read, None),
        SecurityRegisterWriteFailed => (SecurityFailureOp::Write, None),
        SecurityRegisterEraseFailed => (SecurityFailureOp::Erase, None),
        MutationBlockedNoSession => (security_op_from_mutation(params)?, Some("no_session")),
        MutationBlockedNoChip => (security_op_from_mutation(params)?, Some("no_chip")),
        MutationBlockedUnsupported | MutationBlockedRangeInvalid => {
            let op = security_op_from_mutation(params)?;
            let reason = text(params, "security_reason")?;
            security_reason_detail(lang, params, reason)?;
            (op, Some(reason))
        }
        _ => return None,
    };
    let reason = text(params, "security_reason").or(forced_reason);
    let localized = reason.and_then(|reason| security_reason_detail(lang, params, reason));
    let detail = localized
        .or_else(|| detail.map(str::to_string))
        .or_else(|| {
            (error_code_param(params, "cause_code") == Some(ErrorCode::Cancelled))
                .then(|| "operation cancelled".to_string())
        })
        .unwrap_or_default();
    Some((op.title(lang).to_string(), detail))
}

#[allow(clippy::too_many_arguments)]
pub fn security_hex_info_line(
    lang: Lang,
    number: u8,
    address: u16,
    size: usize,
    data: &[u8],
    elapsed_ms: u64,
    modified: bool,
    start_row: usize,
    visible_rows: usize,
    total_rows: usize,
) -> String {
    let crc = omniprog_core::crc32(data);
    let end_row = start_row + visible_rows;
    match lang {
        Lang::Zh => format!(
            "安全寄存器 {number}，地址 0x{address:04X}，{size} B，CRC32=0x{crc:08X}，耗时 {elapsed_ms} ms{}，窗口行 0x{start_row:X}..0x{end_row:X} / 0x{total_rows:X}",
            if modified {
                "，已修改（未写入）"
            } else {
                ""
            }
        ),
        Lang::En => format!(
            "Security Register {number}, Address 0x{address:04X}, {size} B, CRC32=0x{crc:08X}, {elapsed_ms} ms{}, Rows 0x{start_row:X}..0x{end_row:X} / 0x{total_rows:X}",
            if modified {
                ", Modified (not written)"
            } else {
                ""
            }
        ),
    }
}

pub fn security_hex_not_read_line(lang: Lang, number: u8, address: u16, size: usize) -> String {
    match lang {
        Lang::Zh => format!("安全寄存器 {number}，地址 0x{address:04X}，{size} B，尚未读取"),
        Lang::En => {
            format!("Security Register {number}, Address 0x{address:04X}, {size} B, Not read yet")
        }
    }
}

/// Legacy buffer-side source label (e.g. `空白缓冲区 (0xFF)` or
/// `芯片读取 0x0..0x1000`) rendered in the active UI language.
pub fn read_buffer_source_text(lang: Lang, source: &omniprog_engine::ReadBufferSource) -> String {
    match source {
        omniprog_engine::ReadBufferSource::Blank => match lang {
            Lang::Zh => "空白缓冲区 (0xFF)".into(),
            Lang::En => "Empty buffer (0xFF)".into(),
        },
        omniprog_engine::ReadBufferSource::ChipRead { range } => {
            let end = range.end().unwrap_or(range.offset);
            match lang {
                Lang::Zh => format!("芯片读取 0x{:X}..0x{:X}", range.offset, end),
                Lang::En => format!("Chip read 0x{:X}..0x{:X}", range.offset, end),
            }
        }
    }
}

/// Legacy write-buffer source label rendered in the active UI language.
pub fn write_buffer_source_text(lang: Lang, source: &omniprog_engine::WriteBufferSource) -> String {
    use omniprog_engine::WriteBufferSource as Src;
    match source {
        Src::Blank => match lang {
            Lang::Zh => "空白缓冲区 (0xFF)".into(),
            Lang::En => "Empty buffer (0xFF)".into(),
        },
        Src::File { name, offset } => match lang {
            Lang::Zh => format!("已加载 {name} (+0x{offset:X})"),
            Lang::En => format!("Loaded {name} (+0x{offset:X})"),
        },
        Src::ManualEdit => match lang {
            Lang::Zh => "手动编辑".into(),
            Lang::En => "Manual edit".into(),
        },
        Src::Paste { insert: true } => match lang {
            Lang::Zh => "插入粘贴".into(),
            Lang::En => "Paste Insert".into(),
        },
        Src::Paste { insert: false } => match lang {
            Lang::Zh => "粘贴".into(),
            Lang::En => "Paste".into(),
        },
        Src::Fill { pattern } => match (lang, pattern) {
            (Lang::Zh, omniprog_core::image::FillPattern::Byte(value)) => {
                format!("填充 0x{value:02X}")
            }
            (Lang::En, omniprog_core::image::FillPattern::Byte(value)) => {
                format!("Fill 0x{value:02X}")
            }
            (Lang::Zh, omniprog_core::image::FillPattern::Word(value)) => {
                format!("字填充 0x{value:04X}")
            }
            (Lang::En, omniprog_core::image::FillPattern::Word(value)) => {
                format!("Word fill 0x{value:04X}")
            }
            (Lang::Zh, omniprog_core::image::FillPattern::Random) => "随机填充".into(),
            (Lang::En, omniprog_core::image::FillPattern::Random) => "Random fill".into(),
        },
        Src::CopiedFromRead => match lang {
            Lang::Zh => "从读出缓冲复制".into(),
            Lang::En => "Copy Read to Write".into(),
        },
    }
}

/// Single-buffer HEX info bar matching the legacy workbench line.
#[allow(clippy::too_many_arguments)]
pub fn hex_info_line(
    lang: Lang,
    source: &str,
    chip_size_text: &str,
    buffer_label: &str,
    view_label: &str,
    crc: u32,
    segments: usize,
    diff_bytes: u64,
    diff_runs: usize,
    spare_size_text: &str,
    start_row: usize,
    visible_rows: usize,
    total_rows: usize,
) -> String {
    let end_row = start_row + visible_rows;
    match lang {
        Lang::Zh => format!(
            "{source} | {chip_size_text} | {buffer_label} | {view_label} | CRC32=0x{crc:08X} | 段 {segments} | 差异 {diff_bytes} B/{diff_runs} 段 | spare {spare_size_text} B | 行 0x{start_row:X}..0x{end_row:X}/0x{total_rows:X}"
        ),
        Lang::En => format!(
            "{source} | {chip_size_text} | {buffer_label} | {view_label} | CRC32=0x{crc:08X} | Runs {segments} | Diff {diff_bytes} B/{diff_runs} runs | Spare {spare_size_text} B | Row 0x{start_row:X}..0x{end_row:X}/0x{total_rows:X}"
        ),
    }
}

/// Dual-column sync HEX info bar matching the legacy workbench line.
#[allow(clippy::too_many_arguments)]
pub fn dual_hex_info_line(
    lang: Lang,
    chip_size_text: &str,
    view_label: &str,
    read_crc: u32,
    write_crc: u32,
    diff_bytes: u64,
    diff_runs: usize,
    start_row: usize,
    visible_rows: usize,
    total_rows: usize,
) -> String {
    let end_row = start_row + visible_rows;
    match lang {
        Lang::Zh => format!(
            "双列同步 | 左=读出缓冲(只读)，右=写入缓冲(可编辑) | {chip_size_text} | {view_label} | 读 CRC32=0x{read_crc:08X}，写 CRC32=0x{write_crc:08X} | 主区差异 {diff_bytes} B/{diff_runs} 段(橙读/绿写) | 行 0x{start_row:X}..0x{end_row:X}/0x{total_rows:X}"
        ),
        Lang::En => format!(
            "Dual sync | Left=Read(RO), Right=Write(RW) | {chip_size_text} | {view_label} | Read CRC32=0x{read_crc:08X}, Write CRC32=0x{write_crc:08X} | Main diff {diff_bytes} B/{diff_runs} runs(orange read/green write) | Row 0x{start_row:X}..0x{end_row:X}/0x{total_rows:X}"
        ),
    }
}

/// Render an engine log entry, folding raw technical detail into the firmware
/// messages where the legacy UI showed the OS/transport error on the same line.
fn translate_training_log(line: &str) -> String {
    if line == "SPI 自动训练: 基准 1.125 MHz，从头查找 4 KiB 非 FF 参考段" {
        return "SPI Auto Train: 1.125 MHz baseline, scanning from start for a 4 KiB non-FF reference range".into();
    }
    if line == "SPI 自动训练完成: 最高稳定配置 18 MHz + 读取翻倍（36 MHz），已自动选择"
    {
        return "SPI Auto Train complete: highest stable mode 18 MHz + Read Boost (36 MHz), selected automatically".into();
    }
    if let Some(rest) = line.strip_prefix("SPI 自动训练完成: 最高稳定速率 ")
        && let Some(speed) = rest.strip_suffix("，已自动选择")
    {
        return format!(
            "SPI Auto Train complete: highest stable speed {speed}, selected automatically"
        );
    }
    if let Some(rest) = line.strip_prefix("SPI 自动训练: 参考段 ") {
        let rest = rest.replace("，CRC32=", ", CRC32=");
        return format!("SPI Auto Train: reference range {rest}");
    }
    if let Some(rest) = line.strip_prefix("SPI 自动训练失败：") {
        return format!(
            "SPI Auto Train failed: {}",
            localize_error_detail(Lang::En, rest)
        );
    }
    if let Some(rest) = line.strip_prefix("SPI 自动训练失败: ") {
        return format!(
            "SPI Auto Train failed: {}",
            localize_error_detail(Lang::En, rest)
        );
    }
    if let Some(rest) = line.strip_prefix("SPI 训练 36 MHz（18 MHz + 读取翻倍）: ") {
        let prefix = "SPI training 36 MHz (18 MHz + Read Boost): ";
        let body = if let Some(r) = rest.strip_prefix("通过（") {
            let r = r
                .replace(
                    " 次读回一致，主机补偿有效）",
                    " matching reads, host compensation effective)",
                )
                .replace(" 次读回一致）", " matching reads)");
            format!("passed ({r}")
        } else if let Some(r) = rest.strip_prefix("失败（") {
            let r = r.replace("），使用 18 MHz 基础挡位", "); using 18 MHz baseline");
            let r = localize_error_detail(Lang::En, &r);
            format!("failed ({r}")
        } else if let Some(r) = rest.strip_prefix("跳过（") {
            let r = r
                .replace("18 MHz 基础挡位未通过", "18 MHz baseline failed")
                .replace("参考段末尾没有额外 1 字节", "no extra byte at end of reference range")
                .replace("当前固件不支持读取翻倍", "current firmware does not support Read Boost")
                .replace("当前为 XTW-5 通道 0 (SPI1)，SPI2 固定最高 18 MHz，读取翻倍仅作用于通道 0/SPI1", "current XTW-5 channel 0 (SPI1); SPI2 is limited to 18 MHz, Read Boost applies only to channel 0/SPI1")
                .replace("当前为 XTW-5 通道 1 (SPI2)，SPI2 固定最高 18 MHz，读取翻倍仅作用于通道 0/SPI1", "current XTW-5 channel 1 (SPI2); SPI2 is limited to 18 MHz, Read Boost applies only to channel 0/SPI1")
                .replace("）", ")");
            format!("skipped ({r}")
        } else {
            rest.to_string()
        };
        return format!("{prefix}{body}");
    }
    if let Some(rest) = line.strip_prefix("SPI 训练 ")
        && let Some((speed, body)) = rest.split_once(": ")
    {
        let body = if let Some(r) = body.strip_prefix("通过（") {
            let r = r.replace(" 次读回一致）", " matching reads)");
            format!("passed ({r}")
        } else if let Some(r) = body.strip_prefix("失败（") {
            let r = r.replace("），停止继续升频", "); stopping frequency increase");
            let r = localize_error_detail(Lang::En, &r);
            format!("failed ({r}")
        } else {
            body.to_string()
        };
        return format!("SPI training {speed}: {body}");
    }
    if line == "SPI 自动训练仅支持 SPI NOR 芯片" {
        return "SPI Auto Train supports SPI NOR chips only".into();
    }
    localize_error_detail(Lang::En, line)
}

pub fn engine_log_text(lang: Lang, id: MessageId, params: &Params, detail: Option<&str>) -> String {
    use MessageId::*;
    let zh = lang == Lang::Zh;
    let detail_owned = localized_error_detail(lang, id, params, detail);
    let detail = detail_owned.as_deref();
    if let Some((title, detail)) = security_failure_parts(lang, id, params, detail) {
        return if detail.is_empty() {
            title
        } else {
            format!("{title}: {detail}")
        };
    }
    match id {
        FirmwareUpdated => {
            let firmware = text(params, "firmware").unwrap_or("—");
            let reconnected = flag(params, "reconnected").unwrap_or(true);
            if reconnected {
                if zh {
                    format!("XTW-5 固件更新成功，设备已重启：固件 {firmware}")
                } else {
                    format!("XTW-5 firmware updated, device restarted: firmware {firmware}")
                }
            } else if let Some(detail) = detail {
                if zh {
                    format!("固件已更新，但自动重连失败: {detail}")
                } else {
                    format!("Firmware updated, but automatic reconnection failed: {detail}")
                }
            } else if zh {
                "固件已更新，但自动重连失败".into()
            } else {
                "Firmware updated, but automatic reconnection failed".into()
            }
        }
        FirmwareUpdateFailed => match detail {
            Some(detail) if zh => format!("XTW-5 固件更新失败: {detail}"),
            Some(detail) => format!("XTW-5 firmware update failed: {detail}"),
            None => engine_message_text(lang, id, params),
        },
        SpiTrainingFailed => match detail {
            Some(detail) if zh => format!("SPI 训练失败: {detail}"),
            Some(detail) => format!("SPI training failed: {detail}"),
            None => engine_message_text(lang, id, params),
        },
        ConnectionFailed => {
            let base = engine_message_text(lang, id, params);
            match detail {
                Some(detail) if !detail.is_empty() => format!("{base}: {detail}"),
                _ => base,
            }
        }
        MockSessionFailed | MockNoChip => match detail {
            Some(detail) if zh => format!("{}: {detail}", engine_message_text(lang, id, params)),
            Some(detail) => format!("{}: {detail}", engine_message_text(lang, id, params)),
            None => engine_message_text(lang, id, params),
        },
        FileLoadFailed => match detail {
            Some(detail) if zh => format!("加载文件失败: {detail}"),
            Some(detail) => format!("Failed to load file: {detail}"),
            None => engine_message_text(lang, id, params),
        },
        FileSaveFailed => match detail {
            Some(detail) if zh => format!("保存文件失败: {detail}"),
            Some(detail) => format!("Failed to save file: {detail}"),
            None => engine_message_text(lang, id, params),
        },
        ChipDetectionFailed => match detail {
            Some(detail) => {
                let title = engine_message_text(lang, id, params);
                format!("{title}: {detail}")
            }
            None => engine_message_text(lang, id, params),
        },
        SpiReadBoostChangeFailed if flag(params, "restored") == Some(false) => match detail {
            Some(detail) if zh => format!("量产复制后恢复读取翻倍失败: {detail}"),
            Some(detail) => format!("Failed to restore read boost after mass copy: {detail}"),
            None if zh => "量产复制后恢复读取翻倍失败".into(),
            None => "Failed to restore read boost after mass copy".into(),
        },
        SpiWriteBoostChangeFailed if flag(params, "restored") == Some(false) => match detail {
            Some(detail) if zh => format!("量产复制后恢复写入翻倍失败: {detail}"),
            Some(detail) => format!("Failed to restore write boost after mass copy: {detail}"),
            None if zh => "量产复制后恢复写入翻倍失败".into(),
            None => "Failed to restore write boost after mass copy".into(),
        },
        SpiSpeedChangeFailed
        | SpiChannelChangeFailed
        | SpiVccChangeFailed
        | SpiWriteBoostChangeFailed
        | SpiReadBoostChangeFailed => match detail {
            Some(detail) => {
                let title = engine_message_text(lang, id, params);
                format!("{title}: {detail}")
            }
            None => engine_message_text(lang, id, params),
        },
        OperationNote => detail
            .map(|note| core_note_text(lang, note))
            .unwrap_or_else(|| engine_message_text(lang, id, params)),
        I2cProbeFailed => match detail {
            Some(detail) if zh => format!("I2C 探测失败: {detail}"),
            Some(detail) => format!("I2C probe failed: {detail}"),
            None => engine_message_text(lang, id, params),
        },
        ChipIdFailed => match detail {
            Some(detail) if zh => format!("ID 校验失败: {detail}"),
            Some(detail) => format!("ID check failed: {detail}"),
            None => engine_message_text(lang, id, params),
        },
        ReadFailed | VerifyFailed | BlankCheckFailed | PatternCheckFailed | BenchmarkFailed
        | WriteFailed | EraseFailed | CopyFailed
            if uint(params, "elapsed_ms").is_some() =>
        {
            let ms = uint(params, "elapsed_ms").unwrap_or(0);
            let title = match (zh, id) {
                (true, ReadFailed) => "读取失败",
                (true, VerifyFailed) => "校验失败",
                (true, BlankCheckFailed) => "查空失败",
                (true, PatternCheckFailed) => "图案检查失败",
                (true, BenchmarkFailed) => "测速失败",
                (true, WriteFailed) => "写入失败",
                (true, EraseFailed) => "擦除失败",
                (true, CopyFailed) => "片内复制失败",
                (false, ReadFailed) => "Read failed",
                (false, VerifyFailed) => "Verify failed",
                (false, BlankCheckFailed) => "Blank check failed",
                (false, PatternCheckFailed) => "Pattern check failed",
                (false, BenchmarkFailed) => "Benchmark failed",
                (false, WriteFailed) => "Write failed",
                (false, EraseFailed) => "Erase failed",
                (false, CopyFailed) => "Mass copy failed",
                _ => "",
            };
            let message = detail
                .map(str::to_string)
                .unwrap_or_else(|| engine_message_text(lang, id, params));
            format!("{title}: {message} ({ms} ms)")
        }
        _ => engine_message_text(lang, id, params),
    }
}

/// Localize an imported chip metadata line. Unknown factual notes are passed
/// through unchanged.
pub fn chip_metadata_text(lang: Lang, line: &str) -> String {
    if lang == Lang::Zh {
        return line.to_string();
    }
    if let Some(rest) = line.strip_prefix("同 ID 别名补充: ") {
        return format!("Same-ID alias supplement: {rest}");
    }
    if let Some(rest) = line.strip_prefix("同 ID 别名: ") {
        return format!("Same-ID alias: {rest}");
    }
    if let Some(rest) = line.strip_prefix("原始记录电压不一致: ")
        && let Some((labels, kept)) = rest.split_once('（')
    {
        let kept = kept.trim_end_matches('）');
        let kept = kept.strip_prefix("保留 ").unwrap_or(kept);
        return format!("Raw record voltage mismatch: {labels} (keeping {kept})");
    }
    if let Some(rest) = line.strip_prefix("手册校正: ") {
        if let Some((head, tail)) = rest.split_once('（') {
            let tail = tail.trim_end_matches('）');
            return format!("Datasheet correction: {head} ({tail})");
        }
        return format!("Datasheet correction: {rest}");
    }
    match line {
        "AVR ISP/high-voltage programming is not implemented" => line.to_string(),
        _ => line.to_string(),
    }
}

fn range_suffix(range: String) -> String {
    if range.is_empty() {
        String::new()
    } else {
        format!(" ({range})")
    }
}

// ---------------------------------------------------------------------------
// Platform diagnostics
// ---------------------------------------------------------------------------

fn diag_param(d: &Diagnostic, key: DiagnosticParamKey) -> Option<&str> {
    d.param(key)
}

fn diag_device(d: &Diagnostic) -> String {
    let name = diag_param(d, DiagnosticParamKey::DeviceName).unwrap_or("");
    if !name.is_empty() {
        return name.to_string();
    }
    diag_param(d, DiagnosticParamKey::Kind)
        .unwrap_or("USB device")
        .to_string()
}

/// One-line localized diagnostic summary for the notice strip.
pub fn diagnostic_notice_text(lang: Lang, d: &Diagnostic) -> String {
    use DiagnosticId::*;
    let device = diag_device(d);
    let node = diag_param(d, DiagnosticParamKey::DeviceNode);
    let zh = lang == Lang::Zh;
    match d.id {
        UsbMissing => {
            if zh {
                "未发现 OmniProg 支持的 USB 编程器（1a86:1001 / 1a86:5512）".into()
            } else {
                "No supported USB programmer found (1a86:1001 / 1a86:5512)".into()
            }
        }
        UsbPermissionDenied => {
            if cfg!(target_os = "linux") {
                if zh {
                    format!(
                        "USB 权限不足：无法打开 {}；请安装 udev 规则并重新插拔设备（详见结果区）",
                        node.unwrap_or(&device)
                    )
                } else {
                    format!(
                        "USB permission denied opening {}; install the udev rule and replug the device (details in results)",
                        node.unwrap_or(&device)
                    )
                }
            } else if zh {
                format!(
                    "USB 权限不足：无法打开 {}；请检查当前用户的设备访问权限并重新插拔设备",
                    node.unwrap_or(&device)
                )
            } else {
                format!(
                    "USB permission denied opening {}; check device access permissions for your user and replug the device",
                    node.unwrap_or(&device)
                )
            }
        }
        UsbBusy => {
            if zh {
                format!("{device} 被占用：请关闭其他使用该编程器的程序后重试")
            } else {
                format!("{device} is busy: close other programs using it and retry")
            }
        }
        UsbKernelDriverBound => {
            let driver = diag_param(d, DiagnosticParamKey::Driver).unwrap_or("kernel");
            if zh {
                format!("{device} 接口被内核驱动 {driver} 占用")
            } else {
                format!("{device} interface is bound to kernel driver {driver}")
            }
        }
        UsbEndpointMismatch => {
            if zh {
                format!("{device} 接口 0 的端点与预期不符")
            } else {
                format!("{device} interface 0 endpoints do not match expectations")
            }
        }
        UsbNodeMissing => {
            if zh {
                format!("{device} 已枚举，但设备节点缺失")
            } else {
                format!("{device} is enumerated but its device node is missing")
            }
        }
        UsbUnsupportedInterface => {
            if zh {
                "当前系统/驱动不支持直接访问该 USB 接口".into()
            } else {
                "Direct access to this USB interface is not supported on this system/driver".into()
            }
        }
        UsbOpenFailed => {
            if zh {
                format!("打开 {device} 失败")
            } else {
                format!("Failed to open {device}")
            }
        }
        UsbInspectionFailed => {
            if zh {
                "USB 只读枚举失败".into()
            } else {
                "Read-only USB inspection failed".into()
            }
        }
        UsbReady => {
            if zh {
                format!("{device} USB 状态正常")
            } else {
                format!("{device} USB state is ready")
            }
        }
    }
}

/// Full localized diagnostic text with actionable next steps for the results
/// pane. The raw OS detail is kept as a final technical line.
pub fn diagnostic_lines(lang: Lang, d: &Diagnostic) -> Vec<String> {
    use DiagnosticId::*;
    let zh = lang == Lang::Zh;
    let summary = diagnostic_notice_text(lang, d);
    let mut lines = vec![summary];
    match d.id {
        UsbPermissionDenied => {
            let node = diag_param(d, DiagnosticParamKey::DeviceNode).unwrap_or("?");
            let mode = diag_param(d, DiagnosticParamKey::NodeMode).unwrap_or("?");
            let uid = diag_param(d, DiagnosticParamKey::NodeUid).unwrap_or("?");
            let gid = diag_param(d, DiagnosticParamKey::NodeGid).unwrap_or("?");
            if !cfg!(target_os = "linux") {
                if zh {
                    lines.push(format!(
                        "设备：{node}；请确认当前用户有访问该设备的权限，并关闭可能占用设备的程序后重新插拔。"
                    ));
                } else {
                    lines.push(format!(
                        "Device: {node}; verify that your user can access this device, close programs that may hold it, and replug it."
                    ));
                }
            } else if zh {
                lines.push(format!(
                    "设备节点：{node}（uid {uid}，gid {gid}，权限 {mode}）"
                ));
                lines.push(
                    "桌面会话：安装 udev 规则后重新插拔（不要以 root 运行，也不要使用 0666）："
                        .into(),
                );
                lines.push(
                    "sudo install -m 0644 packaging/linux/udev/99-omniprog-xtw5.rules /etc/udev/rules.d/ && sudo install -m 0644 packaging/linux/udev/99-omniprog-ch341a.rules /etc/udev/rules.d/ && sudo udevadm control --reload-rules && sudo udevadm trigger --subsystem-match=usb --attr-match=idVendor=1a86".into(),
                );
                lines.push(
                    "无桌面会话：将用户加入 omniprog 组并安装 headless 规则（root:omniprog 0660），重新登录后重新插拔。".into(),
                );
            } else {
                lines.push(format!(
                    "Device node: {node} (uid {uid}, gid {gid}, mode {mode})"
                ));
                lines.push(
                    "Desktop session: install the udev rules and replug (do not run as root and do not use 0666):".into(),
                );
                lines.push(
                    "sudo install -m 0644 packaging/linux/udev/99-omniprog-xtw5.rules /etc/udev/rules.d/ && sudo install -m 0644 packaging/linux/udev/99-omniprog-ch341a.rules /etc/udev/rules.d/ && sudo udevadm control --reload-rules && sudo udevadm trigger --subsystem-match=usb --attr-match=idVendor=1a86".into(),
                );
                lines.push(
                    "Headless session: add your user to the omniprog group and install the headless rules (root:omniprog 0660), then log in again and replug.".into(),
                );
            }
        }
        UsbKernelDriverBound => {
            let iface = diag_param(d, DiagnosticParamKey::Interface).unwrap_or("0");
            let driver = diag_param(d, DiagnosticParamKey::Driver).unwrap_or("?");
            if zh {
                lines.push(format!(
                    "接口 {iface} 当前绑定驱动 {driver}；需要解除绑定/卸载该驱动后才能直接访问。"
                ));
            } else {
                lines.push(format!(
                    "Interface {iface} is bound to {driver}; unbind/unload it before direct access."
                ));
            }
        }
        UsbEndpointMismatch => {
            let expected = diag_param(d, DiagnosticParamKey::ExpectedEndpoints).unwrap_or("?");
            let found = diag_param(d, DiagnosticParamKey::FoundEndpoints).unwrap_or("?");
            if zh {
                lines.push(format!(
                    "期望端点：{expected}；实际端点：{found}。请确认设备固件与型号。"
                ));
            } else {
                lines.push(format!(
                    "Expected endpoints: {expected}; found: {found}. Check device firmware/model."
                ));
            }
        }
        UsbBusy => {
            if zh {
                lines.push("关闭其他占用该编程器的程序（或等待其释放接口），然后重新连接。".into());
            } else {
                lines.push("Close other programs using this programmer (or wait for them to release the interface) and reconnect.".into());
            }
        }
        UsbMissing => {
            if zh {
                lines.push(
                    "检查 USB 线缆与设备是否插入；XTW-5/XTW-5F 为 1a86:1001，CH341A 为 1a86:5512。"
                        .into(),
                );
                lines.push("也可在设备下拉列表中显式选择“模拟器”条目进行离线界面测试。".into());
            } else {
                lines.push("Check the USB cable and that the programmer is plugged in; XTW-5/XTW-5F is 1a86:1001, CH341A is 1a86:5512.".into());
                lines.push("You can also explicitly select a Simulator entry in the device list for offline UI testing.".into());
            }
        }
        _ => {}
    }
    if let Some(detail) = &d.detail
        && !detail.is_empty()
    {
        lines.push(format!(
            "{}: {detail}",
            if zh {
                "技术细节"
            } else {
                "Technical detail"
            }
        ));
    }
    lines
}
