// SPDX-License-Identifier: GPL-3.0-or-later

//! Runtime Chinese/English localization for the OmniProg-rs UI.
//!
//! Canonical UI and service strings stay Chinese internally; English is produced
//! at display time so switching language also updates existing logs and results.

use std::borrow::Cow;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Language {
    Zh,
    En,
}

impl Language {
    pub fn toggled(self) -> Self {
        match self {
            Self::Zh => Self::En,
            Self::En => Self::Zh,
        }
    }

    fn code(self) -> u8 {
        match self {
            Self::Zh => 0,
            Self::En => 1,
        }
    }

    fn from_code(code: u8) -> Self {
        if code == 1 { Self::En } else { Self::Zh }
    }
}

static CURRENT: AtomicU8 = AtomicU8::new(0);

pub fn current() -> Language {
    Language::from_code(CURRENT.load(Ordering::Relaxed))
}

pub fn set(language: Language) {
    CURRENT.store(language.code(), Ordering::Relaxed);
}

/// Translate a static UI string for the active language.
pub fn tr(zh: &str) -> &str {
    tr_in(current(), zh)
}

/// Translate a static UI string for an explicit language.
pub fn tr_in(language: Language, zh: &str) -> &str {
    if language == Language::Zh {
        return zh;
    }
    exact(zh).unwrap_or(zh)
}

/// Translate a dynamic string (logs, reports, errors) for the active language.
pub fn text(s: &str) -> Cow<'_, str> {
    text_in(current(), s)
}

pub fn string(s: &str) -> String {
    text(s).into_owned()
}

/// Translate a possibly multi-line report or log block for the active language.
/// Whole-block templates (for example the security-register summary) are
/// preferred; otherwise each line is translated independently.
pub fn translated_block(s: &str) -> String {
    translated_block_in(current(), s)
}

pub fn translated_block_in(language: Language, s: &str) -> String {
    if language == Language::Zh || !needs_translation(s) {
        return s.to_string();
    }
    if let Some(translated) = translate_en(s) {
        return translated;
    }
    s.split('\n')
        .map(|line| text_in(language, line).into_owned())
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn text_in(language: Language, s: &str) -> Cow<'_, str> {
    if language == Language::Zh || !needs_translation(s) {
        return Cow::Borrowed(s);
    }
    match translate_en(s) {
        Some(translated) => Cow::Owned(translated),
        None => Cow::Owned(phrase_fallback(s)),
    }
}

fn needs_translation(s: &str) -> bool {
    s.chars().any(|ch| {
        ('\u{4e00}'..='\u{9fff}').contains(&ch)
            || matches!(
                ch,
                '：' | '，'
                    | '。'
                    | '；'
                    | '！'
                    | '？'
                    | '（'
                    | '）'
                    | '、'
                    | '“'
                    | '”'
                    | '‘'
                    | '’'
                    | '…'
            )
    })
}

fn exact(zh: &str) -> Option<&'static str> {
    ENTRIES
        .binary_search_by(|(key, _)| (*key).cmp(zh))
        .ok()
        .map(|index| ENTRIES[index].1)
}

#[derive(Clone, Debug)]
enum Part {
    Literal(String),
    Placeholder,
}

#[derive(Clone, Debug)]
struct ParsedTemplate {
    source_literals: Vec<String>,
    target_parts: Vec<Part>,
    source_has_newline: bool,
}

fn parse_source_literals(template: &str) -> Vec<String> {
    let mut literals = vec![String::new()];
    let mut chars = template.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '{' if chars.peek() == Some(&'{') => {
                chars.next();
                literals.last_mut().unwrap().push('{');
            }
            '}' if chars.peek() == Some(&'}') => {
                chars.next();
                literals.last_mut().unwrap().push('}');
            }
            '{' => {
                for next in chars.by_ref() {
                    if next == '}' {
                        break;
                    }
                }
                literals.push(String::new());
            }
            _ => literals.last_mut().unwrap().push(ch),
        }
    }
    literals
}

fn parse_target_parts(template: &str) -> Vec<Part> {
    let mut parts = Vec::new();
    let mut literal = String::new();
    let mut chars = template.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '{' if chars.peek() == Some(&'{') => {
                chars.next();
                literal.push('{');
            }
            '}' if chars.peek() == Some(&'}') => {
                chars.next();
                literal.push('}');
            }
            '{' => {
                if !literal.is_empty() {
                    parts.push(Part::Literal(std::mem::take(&mut literal)));
                }
                for next in chars.by_ref() {
                    if next == '}' {
                        break;
                    }
                }
                parts.push(Part::Placeholder);
            }
            _ => literal.push(ch),
        }
    }
    if !literal.is_empty() {
        parts.push(Part::Literal(literal));
    }
    parts
}

fn parsed_templates() -> &'static [ParsedTemplate] {
    static PARSED: OnceLock<Vec<ParsedTemplate>> = OnceLock::new();
    PARSED.get_or_init(|| {
        TEMPLATES
            .iter()
            .map(|(source, target)| ParsedTemplate {
                source_literals: parse_source_literals(source),
                target_parts: parse_target_parts(target),
                source_has_newline: source.contains('\n'),
            })
            .collect()
    })
}

fn match_template<'a>(template: &ParsedTemplate, input: &'a str) -> Option<Vec<&'a str>> {
    let literals = &template.source_literals;
    let placeholders = literals.len() - 1;
    let leading = literals[0].as_str();
    let trailing = literals[placeholders].as_str();
    if input.len() < leading.len() + trailing.len() {
        return None;
    }
    if !input.starts_with(leading) || !input.ends_with(trailing) {
        return None;
    }
    let mut pos = leading.len();
    let limit = input.len() - trailing.len();
    let mut captures = Vec::with_capacity(placeholders);
    for index in 0..placeholders {
        if index + 1 == placeholders {
            if limit < pos {
                return None;
            }
            captures.push(&input[pos..limit]);
            pos = limit;
        } else {
            let next = literals[index + 1].as_str();
            if next.is_empty() {
                // Adjacent placeholders are ambiguous after formatting; skip.
                return None;
            }
            let haystack = &input[pos..limit];
            let offset = haystack.find(next)?;
            let end = pos + offset;
            captures.push(&input[pos..end]);
            pos = end + next.len();
        }
    }
    (pos == limit).then_some(captures)
}

fn render_template(template: &ParsedTemplate, captures: &[String]) -> String {
    let mut out = String::new();
    let mut capture_index = 0usize;
    for part in &template.target_parts {
        match part {
            Part::Literal(text) => out.push_str(text),
            Part::Placeholder => {
                if let Some(value) = captures.get(capture_index) {
                    out.push_str(value);
                }
                capture_index += 1;
            }
        }
    }
    out
}

fn translate_template(input: &str) -> Option<String> {
    let input_has_newline = input.contains('\n');
    for template in parsed_templates() {
        // Single-line templates must not swallow an entire multi-line report
        // through a placeholder capture; whole-block templates declare newlines.
        if input_has_newline && !template.source_has_newline {
            continue;
        }
        let leading = &template.source_literals[0];
        if !leading.is_empty() && !input.starts_with(leading.as_str()) {
            continue;
        }
        if let Some(raw_captures) = match_template(template, input) {
            let captures: Vec<String> = raw_captures
                .iter()
                .map(|capture| {
                    if !needs_translation(capture) {
                        return (*capture).to_string();
                    }
                    if capture.len() < input.len() {
                        translate_en(capture).unwrap_or_else(|| phrase_fallback(capture))
                    } else {
                        phrase_fallback(capture)
                    }
                })
                .collect();
            let rendered = render_template(template, &captures);
            if needs_translation(&rendered) {
                return Some(phrase_fallback(&rendered));
            }
            return Some(rendered);
        }
    }
    None
}

fn translate_en(input: &str) -> Option<String> {
    if let Some(exact) = exact(input) {
        return Some(exact.to_string());
    }
    translate_template(input)
}

fn phrase_fallback(input: &str) -> String {
    let mut out = input.to_string();
    for (zh, en) in PHRASES {
        if out.contains(zh) {
            out = out.replace(zh, en);
        }
    }
    for (from, to) in [
        ('：', ": "),
        ('，', ", "),
        ('。', ". "),
        ('；', "; "),
        ('！', "! "),
        ('？', "? "),
        ('（', " ("),
        ('）', ")"),
        ('、', ", "),
        ('“', "\""),
        ('”', "\""),
        ('‘', "'"),
        ('’', "'"),
        ('…', "..."),
    ] {
        if out.contains(from) {
            out = out.replace(from, to);
        }
    }
    collapse_spaces(&out)
}

fn collapse_spaces(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut pending_space = false;
    for ch in input.chars() {
        if ch == ' ' || ch == '\t' {
            pending_space = !out.is_empty() && !out.ends_with('\n');
        } else {
            if pending_space && ch != '\n' {
                out.push(' ');
            }
            pending_space = false;
            out.push(ch);
        }
    }
    out
}

const ENTRIES: &[(&str, &str)] = &[
    ("\n块号: {}", "\nBlock: {}"),
    ("  写入缓冲: {}", "  Write buffer: {}"),
    ("  读出缓冲: {}", "  Read buffer: {}"),
    (" · RMW段 0x{:X} - 0x{:X}", " · RMW segment 0x{:X} - 0x{:X}"),
    (" · 型号 {model}", " · Model {model}"),
    (" · 安全寄存器 {}", " · Security Register {}"),
    (" · 已修改（未写入）", " · Modified (not written)"),
    (" · 序列号 {serial}", " · Serial {serial}"),
    (" · 硬件 {hardware}", " · Hardware {hardware}"),
    (" · 高半字节 {high:X}_", " · high nibble {high:X}_"),
    (
        ".iap 包中的 iap.bin 范围溢出",
        "iap.bin range overflow in .iap package",
    ),
    (
        ".iap 包中的 iap.bin 范围越界（偏移 0x{offset:X}，长度 0x{len:X}）",
        "iap.bin range out of bounds in .iap package (offset 0x{offset:X}, length 0x{len:X})",
    ),
    (
        ".iap 固件包中未找到 iap.bin 条目",
        "iap.bin entry not found in .iap package",
    ),
    ("1 条", "1 entry"),
    (
        "1-2 位十六进制，例如 FF / AA",
        "1-2 hex digits, e.g. FF / AA",
    ),
    (
        "1-64 字节循环写入，例如 FF、AA55 或 AA 55 55 AA（0x 前缀可选）",
        "1-64 bytes repeated in a loop, e.g. FF, AA55, or AA 55 55 AA (0x prefix optional)",
    ),
    (
        "1-8 位十六进制，例如 12345678（内存字节 78 56 34 12）",
        "1-8 hex digits, e.g. 12345678 (bytes 78 56 34 12)",
    ),
    ("1.8V 适配器警告", "1.8 V adapter warning"),
    (
        "10 秒内未能安全暂停，已自动继续执行任务",
        "Could not pause safely within 10 seconds; the operation continued",
    ),
    (
        "16 位字按小端写入（如 1234 写入 34 12）；长度向下取偶数",
        "16-bit words are written little-endian (e.g. 1234 writes 34 12); length is rounded down to whole words",
    ),
    ("3 字节", "3 bytes"),
    ("36 MHz（{} + 读取翻倍）", "36 MHz ({} + Read Boost)"),
    ("4 字节 ({:?})", "4 bytes ({:?})"),
    ("CH341A (WCH 驱动)", "CH341A (WCH)"),
    ("CH341A 1.8V 适配器", "CH341A 1.8V Adapter"),
    ("CH341A 3.3V 配置", "CH341A 3.3V Profile"),
    ("CH341A 5V 配置", "CH341A 5V Profile"),
    ("CH347 (WCH 驱动)", "CH347 (WCH driver)"),
    ("CH347 SPI 模式 3 警告", "CH347 SPI Mode 3 Warning"),
    (
        "CH347 SPI 速率（最高 30 MHz 起逐档二分，最低 468.75 kHz；读取/写入翻倍可升一档至 60 MHz）",
        "CH347 SPI speed (up to 30 MHz in 2x steps down to 468.75 kHz; Read/Write Boost can step up to 60 MHz)",
    ),
    (
        "DWORD 图案值不能超过 8 位十六进制",
        "DWORD pattern must be at most 8 hex digits",
    ),
    ("DWORD 图案值无效", "Invalid DWORD pattern"),
    (
        "DWORD 检查要求范围长度为 4 的倍数。",
        "DWORD check requires a length divisible by 4.",
    ),
    ("DataFlash 45xx", "DataFlash 45xx"),
    ("ECC 已纠正页数: {}", "ECC corrected pages: {}"),
    ("EZP2025 1.8V 适配器", "EZP2025 1.8V Adapter"),
    ("EZP2025 3.3V 配置", "EZP2025 3.3V Profile"),
    ("EZP2025 参数", "EZP2025 Parameters"),
    (
        "EZP2025 扩展功能：序列号写入/自动递增、按地址加载文件、熔丝与加密位读写",
        "EZP2025 extensions: serial number write/auto increment, load file at address, fuse and lock byte read/write",
    ),
    (
        "EZP2025 扩展功能：序列号写入、按地址加载文件、熔丝与加密位原始字节读写。",
        "EZP2025 extensions: serial number write, load file at address, raw fuse and lock byte read/write.",
    ),
    ("EZP2025 扩展设置", "EZP2025 Extensions"),
    (
        "EZP2025 编程速度（厂商 0x09 配置包速率档位，最高 12MHz，最低 95KHz；Auto train 为主机侧实测最高稳定档位）",
        "EZP2025 programming speed (vendor 0x09 configure speed index: 12MHz down to 95KHz; Auto train measures the highest stable index host-side)",
    ),
    ("EZP2025扩展设置", "EZP2025 Extensions"),
    ("EZP2025速率", "EZP2025 Speed"),
    ("EZP批量自动烧录", "EZP Batch Auto Burn"),
    ("I2C 探测", "I2C Probe"),
    ("I2C 探测失败", "I2C probe failed"),
    ("ID 校验", "ID Check"),
    ("ID 校验失败", "ID Check Failed"),
    ("ID 校验失败: {message}", "ID check failed: {message}"),
    ("ID 校验跳过", "ID Check Skipped"),
    (
        "ID 校验跳过: {family}，{note}",
        "ID check skipped: {family}, {note}",
    ),
    ("ID 校验通过", "ID Check Passed"),
    (
        "ID 校验通过: {family} ID {actual_text}",
        "ID check passed: {family} ID {actual_text}",
    ),
    (
        "JEDEC ID 不在数据库中，请手动选择或更新数据库",
        "JEDEC ID is not in the database; select manually or update the database",
    ),
    (
        "JEDEC ID 对应 {} 个候选，请确认具体型号",
        "JEDEC ID matches {} candidate(s); confirm the exact model",
    ),
    ("Mock 模拟器", "Mock Simulator"),
    (
        "Mock 模拟器已连接 · 板型 {profile_id}",
        "Mock simulator connected · profile {profile_id}",
    ),
    (
        "NAND ID 不在数据库中；NAND 还需要明确的几何参数，不能自动写入",
        "NAND ID is not in the database; NAND also requires explicit geometry and cannot be written automatically",
    ),
    (
        "OmniProg-rs · 通用编程器",
        "OmniProg-rs · Universal Programmer",
    ),
    ("Pattern (HEX)", "Pattern (HEX)"),
    ("Pattern 不能为空", "Pattern cannot be empty"),
    ("Pattern 填充", "Pattern Fill"),
    ("Pattern 填充 ({})", "Pattern fill ({})"),
    ("Pattern 填充失败", "Pattern fill failed"),
    (
        "Pattern 填充完成；读/写缓冲保持不变；读出缓冲该范围已失效，可点击读取刷新",
        "Pattern fill completed; read/write buffers are unchanged; the read-buffer range is now stale—click Read to refresh",
    ),
    (
        "Pattern 填充范围不能为空",
        "Pattern fill range cannot be empty",
    ),
    (
        "Pattern 字节必须为 1-2 位十六进制: {token}",
        "Pattern bytes must be 1-2 hex digits each: {token}",
    ),
    (
        "Pattern 输入无效：请输入 1-64 字节十六进制，例如 FF、AA55 或 AA 55 55 AA。",
        "Invalid pattern: enter 1-64 bytes in hex, e.g. FF, AA55, or AA 55 55 AA.",
    ),
    (
        "Pattern 长度必须为 1-64 字节",
        "Pattern length must be 1-64 bytes",
    ),
    ("RMW段", "RMW segment"),
    (
        "SFDP {}.{}: 密度 {}，页 {} B，擦除指令 {} 条",
        "SFDP {}.{}: density {}, page {} B, {} erase command(s)",
    ),
    ("SFDP 参数", "SFDP Parameters"),
    ("SFDP 版本", "SFDP version"),
    ("SFDP 版本: {}.{}", "SFDP version: {}.{}"),
    ("SFDP 读取失败", "SFDP read failed"),
    ("SPI EEPROM 25xx", "SPI EEPROM 25xx"),
    ("SPI EEPROM 95xx", "SPI EEPROM 95xx"),
    (
        "SPI NAND ID 不在数据库中；NAND 还需要明确的几何参数，不能自动写入",
        "SPI NAND ID is not in the database; NAND also requires explicit geometry and cannot be written automatically",
    ),
    (
        "SPI NAND 以块为擦除单位；局部写入需要读改写整块，并保持 spare/ECC。",
        "SPI NAND erases in blocks; partial writes require read-modify-write of whole blocks while preserving spare/ECC.",
    ),
    (
        "SPI NOR ID 不在数据库中，请手动选择或更新数据库",
        "SPI NOR ID is not in the database; select manually or update the database",
    ),
    (
        "SPI NOR 与 SPI NAND 均未匹配到数据库芯片",
        "Neither SPI NOR nor SPI NAND matched a database chip",
    ),
    ("SPI NOR 无响应", "SPI NOR is not responding"),
    (
        "SPI 模式由 CPOL（时钟空闲电平）和 CPHA（采样边沿）决定：Mode 0 = CPOL 0 / CPHA 0（默认，最通用）；Mode 1 = CPOL 0 / CPHA 1；Mode 2 = CPOL 1 / CPHA 0；Mode 3 = CPOL 1 / CPHA 1（CH347T 上部分写操作可能异常）。SPI NOR 通常兼容 Mode 0 和 Mode 3。",
        "SPI mode is set by CPOL (clock idle level) and CPHA (sampling edge): Mode 0 = CPOL 0 / CPHA 0 (default, most compatible); Mode 1 = CPOL 0 / CPHA 1; Mode 2 = CPOL 1 / CPHA 0; Mode 3 = CPOL 1 / CPHA 1 (some CH347T writes can fail). SPI NOR normally supports Mode 0 and Mode 3.",
    ),
    (
        "SPI 自动训练: 参考段 0x{:X} - 0x{:X}，CRC32=0x{:08X}",
        "SPI Auto Train: reference range 0x{:X} - 0x{:X}, CRC32=0x{:08X}",
    ),
    (
        "SPI 自动训练: 基准 {}，在芯片 8 个等分分区查找 {} 字节非 FF 参考段",
        "SPI Auto Train: {} baseline, scanning the chip's 8 equal partitions for a {} byte non-FF reference range",
    ),
    (
        "SPI 自动训练失败: {err}；恢复原 SPI 速率 {} 也失败: {restore_err}",
        "SPI Auto Train failed: {err}; restoring previous SPI speed {} also failed: {restore_err}",
    ),
    (
        "SPI 自动训练失败：1.125 MHz 基准重复读取不一致",
        "SPI Auto Train failed: 1.125 MHz baseline repeated reads are inconsistent",
    ),
    (
        "SPI 自动训练失败：芯片 8 个等分分区内未找到非 FF 参考段",
        "SPI Auto Train failed: no non-FF reference range found in the chip's 8 equal partitions",
    ),
    (
        "SPI 自动训练完成: 最高稳定速率 {}，已自动选择",
        "SPI Auto Train complete: highest stable speed {}, selected automatically",
    ),
    (
        "SPI 自动训练完成: 最高稳定配置 18 MHz + 读取翻倍（36 MHz），已自动选择",
        "SPI Auto Train complete: highest stable mode 18 MHz + Read Boost (36 MHz), selected automatically",
    ),
    (
        "SPI 自动训练完成: 最高稳定配置 30 MHz + 读取翻倍（60 MHz），已自动选择",
        "SPI Auto Train complete: highest stable mode 30 MHz + Read Boost (60 MHz), selected automatically",
    ),
    (
        "SPI 训练 36 MHz（18 MHz + 读取翻倍）: 失败（{error}），使用 18 MHz 基础挡位",
        "SPI training 36 MHz (18 MHz + Read Boost): failed ({error}); using 18 MHz baseline",
    ),
    (
        "SPI 训练 36 MHz（18 MHz + 读取翻倍）: 跳过（18 MHz 基础挡位未通过）",
        "SPI training 36 MHz (18 MHz + Read Boost): skipped (18 MHz baseline failed)",
    ),
    (
        "SPI 训练 36 MHz（18 MHz + 读取翻倍）: 跳过（参考段末尾没有额外 1 字节）",
        "SPI training 36 MHz (18 MHz + Read Boost): skipped (no extra byte at end of reference range)",
    ),
    (
        "SPI 训练 36 MHz（18 MHz + 读取翻倍）: 跳过（当前为 XTW-5 {}，SPI2 固定最高 18 MHz，读取翻倍仅作用于通道 0/SPI1）",
        "SPI training 36 MHz (18 MHz + Read Boost): skipped (current XTW-5 {}; SPI2 is limited to 18 MHz, Read Boost applies only to channel 0/SPI1)",
    ),
    (
        "SPI 训练 36 MHz（18 MHz + 读取翻倍）: 跳过（当前固件不支持读取翻倍）",
        "SPI training 36 MHz (18 MHz + Read Boost): skipped (current firmware does not support Read Boost)",
    ),
    (
        "SPI 训练 36 MHz（18 MHz + 读取翻倍）: 通过（{matched_reads}/{total_reads} 次读回一致，主机补偿有效）",
        "SPI training 36 MHz (18 MHz + Read Boost): passed ({matched_reads}/{total_reads} matching reads, host compensation effective)",
    ),
    (
        "SPI 训练 60 MHz（30 MHz + 读取翻倍）: 跳过（30 MHz 基础挡位未通过）",
        "SPI training 60 MHz (30 MHz + Read Boost): skipped (30 MHz baseline failed)",
    ),
    (
        "SPI 训练 {}: 失败（{error}），继续测试下一档",
        "SPI training {}: failed ({error}); continuing to the next step",
    ),
    (
        "SPI 训练 {}: 通过（{matched_reads}/{total_reads} 次读回一致）",
        "SPI training {}: passed ({matched_reads}/{total_reads} matching reads)",
    ),
    ("SPI 训练失败: {message}", "SPI training failed: {message}"),
    (
        "SPI 训练结果建议: 使用 {suggestion}（已自动选择）",
        "SPI training suggestion: use {suggestion} (auto-selected)",
    ),
    (
        "SPI1（通道 0） → SPI2（通道 1）",
        "SPI1 (channel 0) → SPI2 (channel 1)",
    ),
    (
        "SPI2（通道 1） → SPI1（通道 0）",
        "SPI2 (channel 1) → SPI1 (channel 0)",
    ),
    ("SPI模式", "SPI Mode"),
    ("SPI自动训练", "SPI Auto Train"),
    ("SPI训练失败", "SPI training failed"),
    ("SPI训练完成", "SPI training complete"),
    ("SWD ARM", "SWD ARM"),
    (
        "USB 传输: {} 次   OUT {} B   IN {} B   延时 {} ms",
        "USB transfers: {}   OUT {} B   IN {} B   delay {} ms",
    ),
    ("USB 大容量存储", "USB mass storage"),
    ("USB 访问受阻", "USB access blocked"),
    (
        "WCH CH341 驱动 IOCTL 0x{WCH_IOCTL:08X} 失败（Win32 错误 {err}）",
        "WCH CH341 driver IOCTL 0x{WCH_IOCTL:08X} failed (Win32 error {err})",
    ),
    ("WCH 驱动", "WCH driver"),
    ("WCH 驱动 · {path}", "WCH driver · {path}"),
    (
        "WinUSB 打开失败：{e}。请用 Zadig 将接口 0 绑定 WinUSB；若已安装 WCH 或 libusb 驱动，可改选对应的驱动后端。",
        "WinUSB open failed: {e}. Bind interface 0 to WinUSB with Zadig, or select the matching driver backend if WCH/libusb is installed.",
    ),
    (
        "WinUSB 打开失败：{e}。请确认 XTW-5 接口 0 已由 WinUSB 驱动接管，且未被其他程序占用。",
        "WinUSB open failed: {e}. Confirm XTW-5 interface 0 is bound to WinUSB and not in use by another program.",
    ),
    ("XTW-3 (USB 大容量存储)", "XTW-3 (USB mass storage)"),
    ("XTW-3 (U盘模式)", "XTW-3 (USB Drive)"),
    ("XTW-3 U盘", "XTW-3 USB"),
    (
        "XTW-3 写入地址超出 32 位",
        "XTW-3 write address exceeds 32-bit range",
    ),
    ("XTW-3 写入范围溢出", "XTW-3 write range overflow"),
    (
        "XTW-3 写入长度超出 32 位",
        "XTW-3 write length exceeds 32-bit range",
    ),
    ("XTW-3 参数", "XTW-3 Params"),
    ("XTW-3 固件包", "XTW-3 Firmware"),
    ("XTW-3 固件更新", "XTW-3 Firmware Update"),
    ("XTW-3 固件更新: {}", "XTW-3 firmware update: {}"),
    (
        "XTW-3 固件更新后已重新连接",
        "XTW-3 reconnected after firmware update",
    ),
    ("XTW-3 固件更新失败", "XTW-3 firmware update failed"),
    (
        "XTW-3 固件更新失败: {message}",
        "XTW-3 firmware update failed: {message}",
    ),
    ("XTW-3 固件更新成功", "XTW-3 firmware update succeeded"),
    (
        "XTW-3 固件更新成功，设备已重启：{}",
        "XTW-3 firmware update succeeded; device rebooted: {}",
    ),
    (
        "XTW-3 固件更新进行中，不能取消；请等待完成",
        "XTW-3 firmware update in progress; cannot cancel, please wait",
    ),
    (
        "XTW-3 固件更新：选择 .iap 固件包，确认后进入 BOOT 模式刷写（仅 XTW-3 可用）",
        "XTW-3 firmware update: select an .iap package and flash via BOOT after confirmation (XTW-3 only)",
    ),
    ("XTW-3 已断开连接", "XTW-3 disconnected"),
    ("XTW-3 擦除范围溢出", "XTW-3 erase range overflow"),
    (
        "XTW-3 烧录模式已切换为 {}（一拖二模式对 CH1/CH2 发送同一通道广播，普通模式使用 CH1）",
        "XTW-3 socket mode switched to {} (Dual broadcasts the same channel to CH1/CH2; Normal uses CH1)",
    ),
    (
        "XTW-3 烧录模式：普通模式（CH1）/ 一拖二模式（CH1 与 CH2 同步写入/擦除）",
        "XTW-3 socket mode: Normal (CH1) / Dual (CH1 and CH2 programmed and erased together)",
    ),
    (
        "XTW-3 读取结束地址超出 32 位",
        "XTW-3 read end address exceeds 32-bit range",
    ),
    ("XTW-3 读取范围溢出", "XTW-3 read range overflow"),
    (
        "XTW-3 读取起始地址超出 32 位",
        "XTW-3 read start address exceeds 32-bit range",
    ),
    (
        "XTW-3 通道检测: 设备未返回 0x38 双通道状态（可能未放入芯片或固件不返回该查询）；当前模式 {}",
        "XTW-3 channel check: device did not return a 0x38 dual-channel status (no chip or firmware does not implement it); current mode {}",
    ),
    (
        "XTW-3 通道检测（{}，芯片类型按所选型号或默认 25 FLASH）: CH1 {}，CH2 {}",
        "XTW-3 channel check ({}; chip type from selection or default 25 FLASH): CH1 {}, CH2 {}",
    ),
    (
        "XTW-3 邮箱文件已打开，但设备未响应信息查询命令（0x13/0x10）。请关闭占用该盘符的官方上位机并重新插拔设备后重试。",
        "XTW-3 mailbox files are open, but the device did not answer the info queries (0x13/0x10). Close the vendor app using the drive and replug the device before retrying.",
    ),
    ("XTW-3烧录模式", "XTW-3 Socket Mode"),
    (
        "XTW-5 Auto train 仅支持 SPI NOR 芯片",
        "XTW-5 Auto Train supports SPI NOR chips only",
    ),
    (
        "XTW-5 Auto train 仅支持 SPI NOR 芯片，已退出 Auto train",
        "XTW-5 Auto Train supports SPI NOR chips only; exited Auto Train",
    ),
    (
        "XTW-5 Auto train 需要先选择 SPI NOR 芯片",
        "Select an SPI NOR chip before XTW-5 Auto Train",
    ),
    (
        "XTW-5 DWORD 图案检查范围长度必须是 4 的倍数",
        "XTW-5 DWORD pattern-check range length must be a multiple of 4",
    ),
    (
        "XTW-5 SPI VCC 覆盖: {label}{suffix}",
        "XTW-5 SPI VCC override: {label}{suffix}",
    ),
    (
        "XTW-5 SPI 通道 {channel} 无效（仅支持 0/1）",
        "Invalid XTW-5 SPI channel {channel} (only 0/1 supported)",
    ),
    (
        "XTW-5 SPI 通道已切换为 {}（当前活动：{}，检测标志：通道0={}，通道1={}）",
        "XTW-5 SPI channel switched to {} (active: {}, flags: ch0={}, ch1={})",
    ),
    (
        "XTW-5 SPI 通道无效（仅支持 0/1）",
        "Invalid XTW-5 SPI channel (0/1 only)",
    ),
    (
        "XTW-5 SPI 速率已设置为 {}: 成功",
        "XTW-5 SPI speed set to {}: success",
    ),
    (
        "XTW-5 SPI 速率（通道 1/SPI2 固定最高 18 MHz）",
        "XTW-5 SPI speed (channel 1/SPI2 max 18 MHz)",
    ),
    (
        "XTW-5 sector erase failed at 0x{addr:X}: 固件拒绝了擦除请求（状态 0x04）",
        "XTW-5 sector erase failed at 0x{addr:X}: firmware rejected the erase request (status 0x04)",
    ),
    (
        "XTW-5 sector erase failed at 0x{addr:X}: 擦除前芯片仍处于忙状态（状态 0x03）",
        "XTW-5 sector erase failed at 0x{addr:X}: chip was still busy before erase (status 0x03)",
    ),
    (
        "XTW-5 sector erase failed at 0x{addr:X}: 等待擦除完成超时（状态 0x02）",
        "XTW-5 sector erase failed at 0x{addr:X}: timed out waiting for erase completion (status 0x02)",
    ),
    (
        "XTW-5 sector erase failed at 0x{addr:X}: 芯片状态寄存器读取异常（SR1=0xFF，芯片未响应或通道/供电异常，状态 0x05）",
        "XTW-5 sector erase failed at 0x{addr:X}: abnormal chip status read (SR1=0xFF; chip not responding or channel/power fault, status 0x05)",
    ),
    (
        "XTW-5 {description}（固件错误码 0x{:02X}，最后状态寄存器 SR1=0x{:02X}）",
        "XTW-5 {description} (firmware error 0x{:02X}, last status register SR1=0x{:02X})",
    ),
    (
        "XTW-5 {} 未检测到芯片（请检查显式通道选择与接线）",
        "XTW-5 {}: no chip detected (check explicit channel selection and wiring)",
    ),
    (
        "XTW-5 不支持擦除 {} 字节的擦除单元",
        "XTW-5 does not support erasing {}-byte erase units",
    ),
    ("XTW-5 写入 SPI 翻倍: {}", "XTW-5 write SPI boost: {}"),
    (
        "XTW-5 准备原始 SPI 命令缓冲区失败（响应类型 0x{:02X}，{} 字节）",
        "XTW-5 failed to prepare raw SPI command buffer (response type 0x{:02X}, {} bytes)",
    ),
    ("XTW-5 参数", "XTW-5 Settings"),
    (
        "XTW-5 双 SPI 通道：自动按 0x31 检测标志选择；通道 0 (SPI1) 最高 36 MHz 并支持读写翻倍；通道 1 (SPI2) 固定最高 18 MHz，不支持翻倍",
        "XTW-5 dual SPI channels: selected from 0x31 flags; channel 0 (SPI1) supports up to 36 MHz with boost, channel 1 (SPI2) is limited to 18 MHz",
    ),
    (
        "XTW-5 固件写入失败（偏移 0x{offset:X}）: {}",
        "XTW-5 firmware write failed (offset 0x{offset:X}): {}",
    ),
    ("XTW-5 固件包", "XTW-5 Firmware"),
    (
        "XTW-5 固件拒绝了原始 SPI 请求（通道或长度无效）",
        "XTW-5 firmware rejected the raw SPI request (invalid channel or length)",
    ),
    ("XTW-5 固件更新", "XTW-5 Firmware Update"),
    ("XTW-5 固件更新: {}", "XTW-5 firmware update: {}"),
    (
        "XTW-5 固件更新后已重新连接",
        "XTW-5 reconnected after firmware update",
    ),
    ("XTW-5 固件更新失败", "XTW-5 firmware update failed"),
    (
        "XTW-5 固件更新失败: {message}",
        "XTW-5 firmware update failed: {message}",
    ),
    ("XTW-5 固件更新成功", "XTW-5 firmware update succeeded"),
    (
        "XTW-5 固件更新成功，设备已重启：固件 {firmware}",
        "XTW-5 firmware update succeeded; device rebooted: firmware {firmware}",
    ),
    (
        "XTW-5 固件更新进行中，不能取消；请等待完成",
        "XTW-5 firmware update in progress; cannot cancel, please wait",
    ),
    (
        "XTW-5 固件更新：选择 .iap 固件包并通过 BOOT 协议刷写（仅 XTW-5 可用）",
        "XTW-5 firmware update: select an .iap package and flash via BOOT (XTW-5 only)",
    ),
    (
        "XTW-5 固件校验失败（响应类型 0x{:02X}）",
        "XTW-5 firmware verification failed (response type 0x{:02X})",
    ),
    (
        "XTW-5 当前处于 BOOT 固件升级模式（指示灯熄灭）。请重新上电/拔插 USB，或刷回官方 IAP 固件后再连接。",
        "XTW-5 is in BOOT firmware-update mode (LED off). Power-cycle or replug USB, or flash the official IAP firmware before connecting.",
    ),
    (
        "XTW-5 擦除不支持 {unit_len} 字节擦除单元",
        "XTW-5 erase does not support {unit_len}-byte erase units",
    ),
    (
        "XTW-5 擦除命令只支持整片擦除（请将范围设为 0x0..0x{:X}）",
        "XTW-5 erase command only supports full-chip erase (set range to 0x0..0x{:X})",
    ),
    (
        "XTW-5 旧固件只对通道 0（SPI1）支持固件内快速校验；通道 1（SPI2）需要带 .8P 标记的 v19+ 固件",
        "Old XTW-5 firmware only supports fast on-chip verify on channel 0 (SPI1); channel 1 (SPI2) requires v19+ firmware marked .8P",
    ),
    (
        "XTW-5 旧固件只对通道 0（SPI1）支持固件内查空；通道 1（SPI2）需要带 .8P 标记的 v19+ 固件",
        "Old XTW-5 firmware only supports fast on-chip blank check on channel 0 (SPI1); channel 1 (SPI2) requires v19+ firmware marked .8P",
    ),
    (
        "XTW-5 旧固件只对通道 0（SPI1）支持扇区/块擦除；通道 1（SPI2）需要带 .8P 标记的 v19+ 固件",
        "Old XTW-5 firmware only supports sector/block erase on channel 0 (SPI1); channel 1 (SPI2) requires v19+ firmware marked .8P",
    ),
    (
        "XTW-5 未响应 SPI 速率命令 0x3A（{}）；当前固件可能不支持 SPI 调速",
        "XTW-5 did not respond to SPI speed command 0x3A ({}); current firmware may not support SPI speed control",
    ),
    (
        "XTW-5 未进入 BOOT 模式（固件响应 {boot_firmware:?}）",
        "XTW-5 did not enter BOOT mode (firmware response {boot_firmware:?})",
    ),
    ("XTW-5 读取 SPI 翻倍: {}", "XTW-5 read SPI boost: {}"),
    (
        "XTW-5 读取倍频校准失败：0x{start:X} 处读回数据既不是直通也不是 1-bit 延迟模式",
        "XTW-5 read-boost calibration failed: data read at 0x{start:X} matches neither pass-through nor 1-bit-delay mode",
    ),
    ("XTWSPI训练", "XTW5 SPI Train"),
    ("XTWSPI通道", "XTW SPI Channel"),
    ("XTW固件更新", "XTW Firmware Update"),
    (
        "bundled IMSProg.Dat + 公开芯片资料",
        "bundled IMSProg.Dat + public chip data",
    ),
    (
        "libusb0 IN 包长度不匹配：期望 {expected}，实际 {actual}",
        "libusb0 IN packet length mismatch: expected {expected}, got {actual}",
    ),
    (
        "libusb0 批量传输失败（错误码 {code}）",
        "libusb0 bulk transfer failed (error code {code})",
    ),
    (
        "libusb0 提交 {direction} 异步传输失败（错误码 {code}）",
        "libusb0 failed to submit {direction} async transfer (error code {code})",
    ),
    (
        "libusb0.dll 缺少导出函数 {}；请安装/更新 libusb-win32 驱动（libusb0.sys）",
        "libusb0.dll is missing export function {}; install/update the libusb-win32 driver (libusb0.sys)",
    ),
    (
        "preserve_outside=false（同擦除单元内的范围外数据也会被擦除）",
        "preserve_outside=false (data outside the range in the same erase unit is also erased)",
    ),
    (
        "preserve_outside=true（保留范围外数据）",
        "preserve_outside=true (preserve data outside the range)",
    ),
    ("spare 区", "Spare"),
    (
        "{action_line}\n\n接近硬件时序极限，实测需要通过固件校正补偿，是否接受风险？\n\n确认后主机会在读取时自动探测 36 MHz 数据采样；若检测到 1-bit 延迟，则按每 8192 B 原始数据解码 8191 B 进行对齐补偿，末尾不足部分回退到未升档读取。补偿依赖板卡与芯片时序，仍可能失败。",
        "{action_line}\n\nNear the hardware timing limit; firmware compensation is required in practice. Accept the risk?\n\nAfter confirming, the host calibrates 36 MHz read sampling; if a 1-bit delay is detected, every 8192 raw bytes are decoded as 8191 bytes for alignment, with the tail falling back to unboosted reads. Compensation depends on board and chip timing and may still fail.",
    ),
    ("{action}失败", "{action} failed"),
    ("{b} 字节", "{b} bytes"),
    (
        "{err}（XTW-5 旧版 1.1.1 固件未实现 0x3A SPI 速率命令）",
        "{err} (XTW-5 1.1.1 firmware does not implement the 0x3A SPI speed command)",
    ),
    (
        "{family} ID {id}：{} 个候选",
        "{family} ID {id}: {} candidate(s)",
    ),
    (
        "{family} ID {id}：{} 个候选 · {}",
        "{family} ID {id}: {} candidate(s) · {}",
    ),
    ("{label} 1 条", "{label} ×1"),
    (
        "{label}: {status}（{}/{} 次一致{detail}）",
        "{label}: {status} ({}/{} consistent{detail})",
    ),
    (
        "{pct:.0}% · 已用时间 {} · 预计时间 {} · 瞬时速率 {}",
        "{pct:.0}% · Elapsed {} · ETA {} · Rate {}",
    ),
    (
        "{title}: {action}范围 0x{:X} - 0x{:X}, {action}长度 0x{:X}, {} ms, 读 {} / 写 {} / 擦 {}",
        "{title}: {action} range 0x{:X} - 0x{:X}, {action} length 0x{:X}, {} ms, read {} / written {} / erased {}",
    ),
    ("{} + 读取翻倍（36 MHz）", "{} + Read Boost (36 MHz)"),
    (
        "{} via WinUSB · 固件 {firmware}",
        "{} via WinUSB · firmware {firmware}",
    ),
    (
        "{} · {} · {} · {} · CRC32=0x{:08X} · 段 {} · 差异 {} B/{} 段 · spare {} B · 行 0x{:X}..0x{:X}/0x{:X}",
        "{} · {} · {} · {} · CRC32=0x{:08X} · Runs {} · Diff {} B/{} runs · Spare {} B · Row 0x{:X}..0x{:X}/0x{:X}",
    ),
    (
        "{} 为只读/未实现协议，模拟器不创建会话",
        "{} is read-only/unimplemented; simulator does not create a session",
    ),
    ("{} 分 {:.1} s", "{} min {:.1} s"),
    (
        "{} 固定最高 18 MHz，不支持读取翻倍/写入翻倍（仅通道 0/SPI1 支持）",
        "{} is limited to 18 MHz; read/write boost are only available on channel 0 (SPI1)",
    ),
    (
        "{} 尚未选择芯片（请先切换到该通道检测或选择芯片型号）",
        "{}: no chip selected (switch to this channel and detect or select a chip first)",
    ),
    (
        "{} 已加载芯片配置: {}（独立芯片型号与读写缓冲区）",
        "{} loaded chip configuration: {} (independent chip and buffers)",
    ),
    (
        "{} 当前尚未选择芯片（可独立检测或手动选择型号）",
        "{}: no chip selected yet (detect or select a chip manually)",
    ),
    ("{} 等{}款 · {} · {} · {}", "{} +{} · {} · {} · {}"),
    ("{}/{} 块", "{}/{} blocks"),
    (
        "{}: SPI 自动训练仅支持 SPI NOR 芯片",
        "{}: SPI Auto Train supports SPI NOR chips only",
    ),
    (
        "{}: XTW-5 不支持电压 {}",
        "{}: XTW-5 does not support voltage {}",
    ),
    (
        "{}: XTW-5 兼容层暂不支持 Microwire 93 系列",
        "{}: XTW-5 compatibility layer does not support Microwire 93 series yet",
    ),
    (
        "{}: XTW-5 兼容层暂不支持 SPI NAND",
        "{}: XTW-5 compatibility layer does not support SPI NAND yet",
    ),
    (
        "{}: XTW-5 擦除暂不支持该芯片家族 {}",
        "{}: XTW-5 erase does not support chip family {} yet",
    ),
    (
        "{}: XTW-5 无法确定 PageSize",
        "{}: XTW-5 cannot determine PageSize",
    ),
    ("{}: 不是 SPI NOR 芯片", "{}: not a SPI NOR chip"),
    (
        "{}: 固件内图案检查仅支持 SPI NOR 芯片",
        "{}: on-chip pattern check supports SPI NOR chips only",
    ),
    (
        "{}: 固件内快速校验仅支持 SPI NOR 芯片",
        "{}: on-chip fast verify supports SPI NOR chips only",
    ),
    (
        "{}: 固件内查空仅支持 SPI NOR 芯片",
        "{}: on-chip blank check supports SPI NOR chips only",
    ),
    (
        "{}: 芯片容量为 0，无法建立训练参考段",
        "{}: chip capacity is 0; cannot build a training reference range",
    ),
    (
        "{}: 跳空写入目前仅支持 SPI NOR 芯片",
        "{}: Skip Blank currently supports SPI NOR chips only",
    ),
    (
        "{}: 量产复制源芯片目前仅支持 SPI NOR 芯片",
        "{}: Production copy source currently supports SPI NOR chips only",
    ),
    (
        "{}: 量产复制目标芯片不可写",
        "{}: Production copy destination is not writable",
    ),
    (
        "{}: 量产复制目标芯片目前仅支持 SPI NOR 芯片（目标采用 RMW 差分擦写）",
        "{}: Production copy destination currently supports SPI NOR chips only (destination uses differential RMW)",
    ),
    (
        "{}写入缓冲：0x{:X}..0x{:X}，{} 字节{clipped}",
        "{} write buffer: 0x{:X}..0x{:X}, {} bytes{clipped}",
    ),
    ("↓ 最新", "↓ Latest"),
    (
        "▸ 来源详情（点击展开）",
        "▸ Source details (click to expand)",
    ),
    (
        "▾ 来源详情（点击收起）",
        "▾ Source details (click to collapse)",
    ),
    (
        "。请确认 CH341A 已绑定 libusb-win32 驱动（libusb0.sys），且未被其他程序占用。",
        ". Confirm CH341A is bound to the libusb-win32 driver (libusb0.sys) and not in use by another program.",
    ),
    ("一拖二模式", "Dual"),
    (
        "一致（比较 {checked_bytes} B）",
        "Match (checked {checked_bytes} B)",
    ),
    (
        "不一致（CRC32 不同 / 比较 {checked_bytes} B；缓冲 CRC32=0x{expected_crc32:08X}，芯片 CRC32=0x{actual_crc32:08X}）",
        "Mismatch (CRC32 differs / checked {checked_bytes} B; buffer CRC32=0x{expected_crc32:08X}, chip CRC32=0x{actual_crc32:08X})",
    ),
    (
        "不一致（{mismatch_bytes} B 不同 / 比较 {checked_bytes} B；首个差异 0x{:X}: 缓冲 0x{:02X}，芯片 0x{:02X}）",
        "Mismatch ({mismatch_bytes} B differ / checked {checked_bytes} B; first at 0x{:X}: buffer 0x{:02X}, chip 0x{:02X})",
    ),
    ("不匹配", "mismatch"),
    ("不可用", "unavailable"),
    ("不存在", "None"),
    ("不支持", "Unsupported"),
    ("不支持的几何: {reason}", "Unsupported geometry: {reason}"),
    (
        "不是有效的 .iap 固件包（头部长度无效）",
        "Not a valid .iap firmware package (invalid header length)",
    ),
    (
        "不是有效的 .iap 固件包（文件头无效）",
        "Not a valid .iap firmware package (invalid header)",
    ),
    ("中止", "aborted"),
    ("主存储区", "Main"),
    ("二进制 BIN", "Binary BIN"),
    ("从读出缓冲复制", "Copy Read to Write"),
    (
        "依次探测 CH341A WinUSB / libusb / WCH 与 XTW-5 并连接一次；无实机时回退到 Mock 模拟器",
        "Probe CH341A WinUSB / libusb / WCH and XTW-5 once; fall back to Mock when no device is found",
    ),
    ("保存", "Save"),
    ("保存备份失败", "Backup save failed"),
    ("保存指定offset段", "Save at Offset Range"),
    ("保存文件失败", "Save file failed"),
    ("保存选区", "Save"),
    ("保存选区到文件", "Save range to file"),
    ("保留前半部分", "Keep First Part"),
    ("修改SPI速率失败", "Failed to change SPI speed"),
    ("偏移", "Offset"),
    ("偏移 + 文件长度溢出", "Offset + file length overflow"),
    ("偏移 + 长度溢出", "Offset + length overflow"),
    ("偏移 / 长度 ⇄", "Offset / Length ⇄"),
    (
        "偏移 0x{offset:X} 超出{}缓冲区长度 0x{len:X}",
        "Offset 0x{offset:X} exceeds {} buffer length 0x{len:X}",
    ),
    (
        "偏移 0x{offset:X} 超出缓冲区长度 0x{len:X}",
        "Offset 0x{offset:X} exceeds buffer length 0x{len:X}",
    ),
    ("偏移格式无效", "Invalid offset format"),
    ("偏移超出缓冲区范围", "Offset out of buffer range"),
    ("停止", "Stop"),
    ("停止烧录", "Stop Burn"),
    ("全选", "Select All"),
    ("全部类型", "All Types"),
    (
        "全量差分完成；无差异，未修改芯片",
        "Full-range differential complete; no differences, chip not modified",
    ),
    (
        "全量差分完成；芯片已修改，读出缓冲在该范围的基线已失效；如需再次差分写入请先重新读取",
        "Full-range differential complete; chip modified and read baseline invalidated; read again before another differential write",
    ),
    (
        "全量差分（复用完整读出基线）",
        "Full-range differential (reuse complete read baseline)",
    ),
    (
        "全量差分：{} 字节不同（{} 段），仅处理受影响的最小单元",
        "Full-range differential: {} bytes differ ({} runs); only the smallest affected units are processed",
    ),
    (
        "全量差分：主存储区在 0x{:x}..0x{:x} 内一致，仅处理 NAND 备用区修改",
        "Full-range differential: main area matches in 0x{:x}..0x{:x}; only NAND spare edits are processed",
    ),
    (
        "全量差分：读出缓冲与写入缓冲在 0x{:x}..0x{:x} 内一致，没有需要写入的差异",
        "Full-range differential: read and write buffers match in 0x{:x}..0x{:x}; no differences to write",
    ),
    ("公开芯片资料", "public chip data"),
    ("关闭", "Off"),
    ("关闭窗口", "Close"),
    ("写入", "Write"),
    ("写入中", "Writing"),
    ("写入前芯片仍处于忙状态", "Chip is still busy before write"),
    ("写入剪贴板失败", "Failed to write clipboard"),
    ("写入加密位", "Write Lock"),
    ("写入加密位失败", "Write lock failed"),
    ("写入加密位完成", "Write lock complete"),
    ("写入后校验", "Post-write verify"),
    (
        "写入后校验{status}: 读回范围 0x{:X} - 0x{:X}, 读回长度 0x{:X}, CRC32=0x{crc:08X}",
        "Post-write verify {status}: readback range 0x{:X} - 0x{:X}, length 0x{:X}, CRC32=0x{crc:08X}",
    ),
    ("写入后校验失败", "Post-write verify failed"),
    (
        "写入后校验失败: 写入操作未完成，分段校验未覆盖全部写入范围",
        "Post-write verify failed: write did not complete; segmented verify did not cover the full range",
    ),
    ("写入后校验通过", "Post-write verify passed"),
    (
        "写入后校验通过: 分段校验完成，未计算整段读回 CRC32",
        "Post-write verify passed: segmented verify complete; whole-range readback CRC32 not computed",
    ),
    ("写入固件中", "Flashing firmware"),
    ("写入失败", "Write failed"),
    ("写入安全寄存器", "Write Security Register"),
    ("写入安全寄存器 {}", "Write Security Register {}"),
    ("写入安全寄存器失败", "Write security register failed"),
    ("写入完成", "Write complete"),
    ("写入完成（Pattern 填充）", "Write complete (Pattern fill)"),
    ("写入序列号", "Write Serial"),
    ("写入序列号到缓冲", "Write Serial to Buffer"),
    ("写入序列号失败", "Write serial failed"),
    ("写入序列号完成", "Write serial complete"),
    (
        "写入模式: 全量差分写入（复用完整读出基线，整段比较后仅修改差异单元）",
        "Write mode: full-range differential (reuse the complete read baseline, compare once, modify only differing units)",
    ),
    (
        "写入模式: 实时差分写入（按擦除单元分段：逐段读取→比较→差分写入）",
        "Write mode: realtime differential (per erase unit: read → compare → differential write)",
    ),
    (
        "写入模式: 跳空写入（从写入缓冲判定并跳过全 0xFF 页，不读改写、不擦除）",
        "Write mode: Skip Blank (skip all-0xFF pages from the write buffer, program directly without RMW or erase)",
    ),
    (
        "写入模式: 跳空写入（同时勾选了差分写入，但不会自动查空；跳空路径直接编程非全 FF 页，不执行差分 RMW）",
        "Write mode: Skip Blank (Differential is also checked, but no automatic blank check runs; non-FF pages are programmed directly without differential RMW)",
    ),
    ("写入熔丝", "Write Fuse"),
    ("写入熔丝/加密位失败", "Write fuse/lock failed"),
    ("写入熔丝/加密位完成", "Write fuse/lock complete"),
    ("写入熔丝失败", "Write fuse failed"),
    ("写入熔丝完成", "Write fuse complete"),
    ("写入缓冲", "Write Buffer"),
    ("写入缓冲 · spare / OOB", "Write Buffer · Spare / OOB"),
    ("写入缓冲 · 主存储区", "Write Buffer · Main"),
    ("写入缓冲 · 可编辑", "Write Buffer · Editable"),
    (
        "写入缓冲 · 可编辑（待写入）",
        "Write Buffer · Editable (pending)",
    ),
    ("写入缓冲不可用", "Write buffer unavailable"),
    ("写入翻倍", "Write Boost"),
    ("写入速率", "Write rate"),
    ("写后校验", "Verify"),
    (
        "写后校验失败: 写入操作未完成，分段校验未覆盖全部写入范围",
        "Post-write verify failed: write did not complete; segmented verify did not cover the full range",
    ),
    (
        "写后校验通过: 分段校验完成，未计算整段读回 CRC32",
        "Post-write verify passed: segmented verify complete; whole-range readback CRC32 not computed",
    ),
    (
        "写操作未对齐到擦除单元：如果出现 0→1 位变化，需要擦除并回写整个受影响单元，范围外数据会自动保留。",
        "Write is not aligned to an erase unit: any 0→1 bit change requires erasing and rewriting the whole affected unit; data outside the range is preserved.",
    ),
    (
        "分段: {} 段（范围 0x{:X}..0x{:X}）",
        "Segments: {} (range 0x{:X}..0x{:X})",
    ),
    ("分进度", "Operation progress"),
    ("分进度：", "Local:"),
    ("分配剪贴板内存失败", "Failed to allocate clipboard memory"),
    (
        "切换XTW-5 SPI通道失败",
        "Failed to switch XTW-5 SPI channel",
    ),
    ("切换保存范围模式", "Toggle save range mode"),
    ("切换到中文", "Switch to Chinese"),
    ("切换到英文", "Switch to English"),
    ("切换填充范围模式", "Toggle fill range mode"),
    ("切换缓冲区", "Switch buffer"),
    ("切换范围模式", "Toggle range mode"),
    ("切换速率失败: {err}", "Failed to switch speed: {err}"),
    (
        "创建 {direction} 异步传输失败",
        "Failed to create {direction} async transfer",
    ),
    ("创建缓冲区失败", "Failed to create buffer"),
    ("刷新", "Refresh"),
    ("剪贴板中没有文本内容", "Clipboard contains no text"),
    ("剪贴板内容为空", "Clipboard is empty"),
    ("剪贴板文本过大", "Clipboard text is too large"),
    ("加密位数据 (HEX)", "Lock Data (HEX)"),
    ("加载", "Load"),
    ("加载文件", "Load"),
    ("加载文件到写入缓冲", "Load file into write buffer"),
    ("加载文件失败", "Load file failed"),
    ("匹配", "Match"),
    (
        "单个字节，默认 FF，例如 0A",
        "Single byte, default FF, e.g. 0A",
    ),
    ("单字节", "Byte"),
    ("占用接口 0 失败", "Failed to claim interface 0"),
    (
        "即将切换到 SPI 速率 18 MHz；当前已勾选“读取翻倍” → 读数据阶段 36 MHz。",
        "Switching to 18 MHz; Read Boost is enabled → 36 MHz read-data phase.",
    ),
    (
        "即将切换到 SPI 速率 30 MHz；当前已勾选“读取翻倍” → 读取阶段 60 MHz。",
        "Switching to SPI speed 30 MHz; Read Boost is already checked -> 60 MHz read phase.",
    ),
    (
        "即将开启“读取翻倍”：SPI 速率 18 MHz + 读取翻倍 → 读数据阶段 36 MHz。",
        "Enabling Read Boost: 18 MHz SPI + Read Boost → 36 MHz read-data phase.",
    ),
    (
        "即将开启“读取翻倍”：SPI 速率 30 MHz + 读取翻倍 → 读取阶段 60 MHz。",
        "Enabling Read Boost: SPI speed 30 MHz + Read Boost -> 60 MHz read phase.",
    ),
    ("厂商", "Vendor"),
    ("厂商 / 型号", "Vendor / Model"),
    (
        "原始记录电压不一致: {}（保留 {}）",
        "Raw record voltage mismatch: {} (keeping {})",
    ),
    ("参数头", "Parameter headers"),
    ("参数头: {} 个 [{}]", "Parameter headers: {} [{}]"),
    (
        "参考段: 0x{:X} - 0x{:X}，CRC32=0x{:08X}",
        "Reference range: 0x{:X} - 0x{:X}, CRC32=0x{:08X}",
    ),
    (
        "双列同步 · 左=读出缓冲(只读) / 右=写入缓冲(可编辑) · {} · {} · 读 CRC32=0x{:08X} · 写 CRC32=0x{:08X} · 主区差异 {} B/{} 段(橙读/绿写) · 行 0x{:X}..0x{:X}/0x{:X}",
        "Dual sync · Left=Read(RO) / Right=Write(RW) · {} · {} · Read CRC32=0x{:08X} · Write CRC32=0x{:08X} · Main diff {} B/{} runs(orange read/green write) · Row 0x{:X}..0x{:X}/0x{:X}",
    ),
    ("发现", "Found"),
    ("发现 I2C 地址: {}", "Found I2C address: {}"),
    ("发现 {found} 台设备", "Found {found} device(s)"),
    ("发现 {} 个坏块: {}", "Found {} bad block(s): {}"),
    ("发现设备", "Devices found"),
    ("取消", "Cancel"),
    ("取消中", "Cancelling"),
    (
        "受影响单元: {}   写回: {}   校验: {}",
        "Affected units: {}   Writeback: {}   Verify: {}",
    ),
    (
        "受影响单元: {} 个，共 {}（0x{:X}）",
        "Affected units: {}, total {} (0x{:X})",
    ),
    ("可写", "Writable"),
    ("可写: {}", "Writable: {}"),
    ("同 ID 别名: ", "Same-ID alias: "),
    ("同 ID 别名: {}", "Same-ID alias: {}"),
    ("同 ID 别名补充: ", "Same-ID alias supplement: "),
    (
        "后台操作进行中，暂时无法编辑缓冲区",
        "Operation in progress; buffer editing is temporarily disabled",
    ),
    ("否", "No"),
    ("否（只读/不支持）", "No (read-only/unsupported)"),
    ("唯一匹配", "Unique match"),
    ("固件 / 镜像", "Firmware / Image"),
    (
        "固件已更新，但自动重连失败: {err}",
        "Firmware updated, but automatic reconnect failed: {err}",
    ),
    ("固件报告擦除失败", "Firmware reported erase failure"),
    ("固件报告芯片写入错误", "Firmware reported chip write error"),
    ("固件拒绝了擦除请求", "Firmware rejected the erase request"),
    ("固件文件: {}", "Firmware file: {}"),
    ("固件更新", "Firmware"),
    (
        "固件更新文件必须使用 .iap 扩展名: {}",
        "Firmware update file must use the .iap extension: {}",
    ),
    ("图案值 (HEX)", "Pattern (HEX)"),
    (
        "图案值必须为 1-2 位十六进制字节（如 FF 或 AA）",
        "Pattern must be 1-2 hex digits for byte mode (e.g. FF or AA)",
    ),
    (
        "图案值必须为 1-8 位十六进制 DWORD（如 12345678）",
        "Pattern must be 1-8 hex digits for DWORD mode (e.g. 12345678)",
    ),
    (
        "图案值无效：字节模式输入 1-2 位十六进制，DWORD 模式输入 1-8 位十六进制。",
        "Invalid pattern: use 1-2 hex digits for byte mode or 1-8 hex digits for DWORD mode.",
    ),
    ("图案检查", "Pattern"),
    ("图案检查值", "Pattern value"),
    ("图案检查失败", "Pattern check failed"),
    (
        "图案检查范围不能为空",
        "Pattern check range cannot be empty",
    ),
    ("图案检查通过（全为 {}）", "Pattern check passed (all {})"),
    (
        "在写入/擦除阶段将 SPI 时钟升一档（2×，例如 30 MHz → 60 MHz）；读回校验仍使用当前基础速率",
        "Step the SPI clock up one step (2x, e.g. 30 MHz -> 60 MHz) during program/erase phases; readback verification stays at the base speed",
    ),
    (
        "在数据读取阶段将 SPI 时钟升一档（2×，例如 30 MHz → 60 MHz）；CH347T 在 60 MHz 读取时可能偶发采样误码，建议先运行自动训练验证",
        "Step the SPI clock up one step (2x, e.g. 30 MHz -> 60 MHz) during data reads; CH347T 60 MHz reads can show sporadic sampling errors, so run Auto Train first",
    ),
    ("地址", "Address"),
    ("地址 (HEX)", "Address (HEX)"),
    (
        "地址: 0x{address:04X}\n大小: {} B\n耗时: {elapsed_ms} ms\n安全寄存器 {number} {action}，数据已显示在 HEX 预览的“安全寄存器 {number}”页签。",
        "Address: 0x{address:04X}\nSize: {} B\nTime: {elapsed_ms} ms\nSecurity Register {number} {action}; data is shown in the Security Register {number} tab.",
    ),
    ("地址位数", "Address bits"),
    ("地址位数: {address_bits}", "Address bits: {address_bits}"),
    ("地址宽度", "Address width"),
    ("地址宽度: {}", "Address width: {}"),
    ("地址模式: {}", "Addr mode: {}"),
    ("坏块", "Blocks"),
    ("坏块: {} 个 [{}]", "Bad blocks: {} [{}]"),
    ("坏块扫描", "Bad Block Scan"),
    ("坏块扫描失败", "Bad block scan failed"),
    ("块", "block"),
    ("块大小", "Block size"),
    ("块大小: 0x{block:X} ({})", "Block size: 0x{block:X} ({})"),
    ("型号", "Model"),
    ("型号 / 厂商 / 系列", "Model / Vendor / Series"),
    ("型号: {} {}", "Model: {} {}"),
    ("填充", "Fill"),
    ("填充 0x{value:02X}", "Fill 0x{value:02X}"),
    ("填充...", "Fill..."),
    ("填充{first_label}", "Fill {first_label}"),
    ("填充{second_label}", "Fill {second_label}"),
    ("填充写入缓冲", "Fill Write Buffer"),
    ("填充失败", "Fill failed"),
    ("填充字 (HEX)", "Fill Word (HEX)"),
    ("填充字节", "Fill Byte"),
    ("填充字节 (HEX)", "Fill Byte (HEX)"),
    ("填充字节为空", "Fill byte is empty"),
    (
        "填充字节必须为单个十六进制字节（如 FF 或 0A）",
        "Fill byte must be a single hex byte (e.g. FF or 0A)",
    ),
    ("填充字节无效", "Invalid fill byte"),
    ("填充模式", "Fill Mode"),
    ("填充范围", "Fill Range"),
    ("填充范围不能为空", "Fill range cannot be empty"),
    (
        "填充范围默认取当前缓冲区选区；也可在此修改。Pattern 从起点开始循环写入，范围外数据自动保留。",
        "The fill range defaults to the current buffer selection; edit it here. The pattern repeats from the start and bytes outside the range are preserved automatically.",
    ),
    ("填充长度不能为 0", "Fill length cannot be 0"),
    ("处理中", "Processing"),
    ("复制", "Copy"),
    ("复制中", "Copying"),
    (
        "复制后校验{status}: 读回范围 0x{:X} - 0x{:X}, 读回长度 0x{:X}, CRC32=0x{crc:08X}",
        "Post-copy verify {status}: readback range 0x{:X} - 0x{:X}, length 0x{:X}, CRC32=0x{crc:08X}",
    ),
    ("复制后校验失败", "Post-copy verify failed"),
    (
        "复制后校验失败: 复制操作未完成，分段校验未覆盖全部写入范围",
        "Post-copy verify failed: copy did not complete; segmented verify did not cover the full range",
    ),
    ("复制后校验通过", "Post-copy verify passed"),
    (
        "复制后校验通过: 分段校验完成，未计算整段读回 CRC32",
        "Post-copy verify passed: segmented verify complete; whole-range readback CRC32 not computed",
    ),
    ("复制失败", "Copy failed"),
    ("复制失败: 当前没有选区", "Copy failed: no selection"),
    (
        "复制失败: 当前视图没有数据",
        "Copy failed: no data in current view",
    ),
    ("复制失败: 选区为空", "Copy failed: empty selection"),
    (
        "复制源通道与目标通道不能相同",
        "Source and destination channels must differ",
    ),
    ("复制读出缓冲失败", "Failed to copy read buffer"),
    ("失败", "failed"),
    ("字地址字节", "Address bytes"),
    (
        "字地址字节: {address_bytes}",
        "Word addr bytes: {address_bytes}",
    ),
    ("字宽", "Word width"),
    ("字宽: {} B", "Word width: {} B"),
    ("字组织", "Word organization"),
    ("字组织: {org_bits} 位", "Word org: {org_bits} bit"),
    ("字节", "bytes"),
    (
        "字节图案值必须为 1-2 位十六进制",
        "Byte pattern must be 1-2 hex digits",
    ),
    ("字节图案值无效", "Invalid byte pattern"),
    ("字（16 位小端）", "Word (16-bit LE)"),
    (
        "存在（当前版本未解析）",
        "Present (not parsed in this version)",
    ),
    ("安全寄存器", "Security Register"),
    (
        "安全寄存器 {number} {action}",
        "Security Register {number} {action}",
    ),
    ("安全寄存器 {}", "Security Register {}"),
    (
        "安全寄存器 {} · 地址 0x{:04X} · {} B · CRC32=0x{:08X} · 耗时 {} ms{} · 窗口行 0x{:X}..0x{:X} / 0x{:X}",
        "Security Register {} · Address 0x{:04X} · {} B · CRC32=0x{:08X} · {} ms{} · Rows 0x{:X}..0x{:X} / 0x{:X}",
    ),
    (
        "安全寄存器 {} · 地址 0x{:04X} · {} B · 尚未读取",
        "Security Register {} · Address 0x{:04X} · {} B · Not read yet",
    ),
    (
        "安全寄存器 {} 写入完成: 地址 0x{:04X}, {} B, CRC32=0x{:08X}, {} ms",
        "Security Register {} write complete: address 0x{:04X}, {} B, CRC32=0x{:08X}, {} ms",
    ),
    (
        "安全寄存器 {} 擦除完成: 地址 0x{:04X}, {} ms",
        "Security Register {} erase complete: address 0x{:04X}, {} ms",
    ),
    (
        "安全寄存器 {} 数据长度 {} 与寄存器大小 {} 不一致",
        "Security Register {} data length {} does not match register size {}",
    ),
    (
        "安全寄存器 {} 读取完成: 地址 0x{:04X}, {} B, CRC32=0x{:08X}, {} ms",
        "Security Register {} read complete: address 0x{:04X}, {} B, CRC32=0x{:08X}, {} ms",
    ),
    ("安全寄存器: {} 个 × {} B", "Security regs: {} × {} B"),
    ("安全寄存器: {} 个（{} B）", "Security regs: {} ({} B)"),
    ("安全寄存器: 无", "Security registers: none"),
    ("安全寄存器为空", "Security register is empty"),
    ("安全寄存器尚未读取", "Security register has not been read"),
    (
        "安全寄存器尚未读取，无法编辑",
        "Read the security register before editing",
    ),
    (
        "安全寄存器当前不可编辑",
        "Security register is not editable",
    ),
    (
        "安全寄存器没有可写入空间",
        "No writable space in security register",
    ),
    (
        "安全寄存器索引 {index} 超出范围",
        "Security register index {index} out of range",
    ),
    ("完成", "complete"),
    (
        "完整缓冲长度（范围外填充 FF）",
        "Full buffer length (fill outside range with FF)",
    ),
    (
        "实时差分按擦除单元分段完成；各段均无差异，未修改芯片；读出缓冲已更新",
        "Realtime differential complete; no differences in any segment, chip not modified; read buffer updated",
    ),
    (
        "实时差分按擦除单元分段完成；已修改段的读出缓冲基线已失效，未变化段保持有效",
        "Realtime differential complete; modified segment read baselines invalidated; unchanged segments remain valid",
    ),
    (
        "实时差分（按擦除单元分段读取）",
        "Realtime differential (read per erase unit)",
    ),
    (
        "实时差分：按擦除单元分为 {total_segments} 段，{changed_segments} 段有差异（{diff_bytes} 字节/{diff_runs} 段），{unchanged_segments} 段一致跳过",
        "Realtime differential: {total_segments} erase-unit segments, {changed_segments} differ ({diff_bytes} bytes/{diff_runs} runs), {unchanged_segments} unchanged skipped",
    ),
    ("容量", "Capacity"),
    ("容量: 0x{:X} ({})", "Capacity: 0x{:X} ({})"),
    ("密度", "Density"),
    ("密度: {}", "Density: {}"),
    (
        "对 XTW-5 执行 SPI 速率自动训练",
        "Run XTW-5 SPI speed auto-training",
    ),
    (
        "对当前编程器执行 SPI 速率自动训练（主机侧实测）",
        "Run host-side SPI speed auto-training on the current programmer",
    ),
    (
        "对芯片执行只读吞吐测试并显示速率",
        "Run a read-only throughput benchmark",
    ),
    ("导出备份", "Backup"),
    (
        "将 SPI1 写入数据阶段时钟升一档（仅通道 0/SPI1 支持；通道 1/SPI2 固定最高 18 MHz）",
        "Double the SPI1 write-data clock (channel 0/SPI1 only; channel 1/SPI2 max 18 MHz)",
    ),
    (
        "将 SPI1 读取数据阶段时钟升一档（18 MHz 时数据阶段 36 MHz，接近硬件采样时序极限）",
        "Double the SPI1 read-data clock (36 MHz data phase at 18 MHz, near the sampling limit)",
    ),
    (
        "将写入 0x{:X}..0x{:X}（{} 字节）：循环填充 {}（{} 字节图案），差分 RMW 保留范围外数据。",
        "Will write 0x{:X}..0x{:X} ({} bytes): repeating pattern {} ({} byte pattern); differential RMW preserves data outside the range.",
    ),
    (
        "将把 0x{:X}..0x{:X}（{} 字节）填充为 0x{value:02X}",
        "Fill 0x{:X}..0x{:X} ({} bytes) with 0x{value:02X}",
    ),
    (
        "将检查 0x{:X}..0x{:X}（{} 字节）内每 4 字节是否都为小端 DWORD 0x{value:08X}（内存字节 {:02X} {:02X} {:02X} {:02X}）。",
        "Check that every 4 bytes in 0x{:X}..0x{:X} ({} bytes) equal little-endian DWORD 0x{value:08X} (bytes {:02X} {:02X} {:02X} {:02X}).",
    ),
    (
        "将检查 0x{:X}..0x{:X}（{} 字节）内每个字节是否都为 0x{value:02X}。",
        "Check that every byte in 0x{:X}..0x{:X} ({} bytes) equals 0x{value:02X}.",
    ),
    (
        "将熔丝数据重置为指定长度的全 FF（原厂默认值来自其私有数据库，本项目不附带，使用 FF 默认值）",
        "Reset fuse data to the selected length of FF bytes (vendor defaults come from its proprietary database; OmniProg uses FF defaults)",
    ),
    (
        "将通过 XTW-3 BOOT 模式刷写固件包：\n\n{}\n\n刷写期间请勿断电或拔出 USB；否则烧录器可能无法恢复。完成后设备会自动重启并重新连接。\n只有点击“开始刷写”才会进入 BOOT 模式并写入；点击“取消”不会发送任何命令或写入设备。",
        "The XTW-3 BOOT flow will flash the firmware package:\n\n{}\n\nDo not cut power or unplug USB during flashing; the programmer may become unrecoverable. The device will reboot and reconnect automatically when finished.\nOnly clicking Flash enters BOOT mode and writes; clicking Cancel sends no command and writes nothing.",
    ),
    (
        "将通过 XTW-5 BOOT 模式刷写固件包：\n\n{}\n\n刷写期间请勿断电或拔出 USB；完成后设备会自动重启并重新连接。\n若刷写中断或设备停留在 BOOT 模式，可再次点击“XTW固件更新”选择官方 .iap 固件包恢复。",
        "The XTW-5 BOOT flow will flash the firmware package:\n\n{}\n\nDo not cut power or unplug USB during flashing; the device will reboot and reconnect automatically.\nIf flashing is interrupted or the device stays in BOOT mode, click XTW-5 Firmware Update again and select an official .iap package to recover.",
    ),
    (
        "尚无缓冲区：连接并选择芯片后点击“读出”，或加载文件到写入缓冲。",
        "No buffer yet: connect and select a chip, then click Read or load a file into the write buffer.",
    ),
    ("尚未", "not yet"),
    (
        "尚未读取安全寄存器 {}：点击上方“读取”",
        "Security Register {} not read yet: click Read above",
    ),
    ("尚未连接编程器", "Not connected to programmer"),
    (
        "尚未连接编程器：连接后点击上方“读取”",
        "Not connected: connect and click Read above",
    ),
    ("尚未选择芯片", "No chip selected"),
    ("就绪", "Ready"),
    (
        "左键保存选区到文件；右键保存指定offset段",
        "Left-click save range to file; right-click save specified offset range",
    ),
    (
        "左键加载文件到写入缓冲；右键打开到指定offset",
        "Left-click load file into write buffer; right-click open at offset",
    ),
    (
        "左键执行擦除；右键打开跳空擦除 / Pattern 填充",
        "Left-click to erase; right-click opens Skip Blank Erase / Pattern Fill",
    ),
    (
        "左键执行校验；右键打开图案检查",
        "Left-click to verify; right-click opens Pattern Check",
    ),
    (
        "差分: {} 字节不同 / {} 段",
        "Diff: {} bytes differ / {} runs",
    ),
    ("差分写入", "Differential"),
    ("差分模式: {}", "Differential mode: {}"),
    ("已保存", "Saved"),
    (
        "已保存{label} 0x{:X} - 0x{:X} ({}) 到 {}{}",
        "Saved {label} 0x{:X} - 0x{:X} ({}) to {}{}",
    ),
    (
        "已保存备份到 {}（{} 个文件）",
        "Saved backup to {} ({} file(s))",
    ),
    ("已写入", "Written"),
    (
        "已切换到 XTW-5 Auto train，连接并选择 SPI NOR 芯片后自动开始训练",
        "Switched to XTW-5 Auto Train; connect and select an SPI NOR chip to start training",
    ),
    (
        "已加载 {name} (+0x{offset:X})",
        "Loaded {name} (+0x{offset:X})",
    ),
    (
        "已加载 {} 到写入缓冲：{}，{} 字节，{} 段，写入缓冲 CRC32=0x{:08X}",
        "Loaded {} into write buffer: {}, {} bytes, {} segment(s), write CRC32=0x{:08X}",
    ),
    ("已取消", "cancelled"),
    ("已取消 Pattern 填充", "Pattern fill cancelled"),
    ("已取消 XTW-3 固件更新", "XTW-3 firmware update cancelled"),
    ("已取消 XTW-5 固件更新", "XTW-5 firmware update cancelled"),
    ("已取消保存文件", "Save cancelled"),
    (
        "已取消切换到 18 MHz（保持原 SPI 速率）",
        "Switch to 18 MHz cancelled (keeping current SPI speed)",
    ),
    (
        "已取消切换到 30 MHz（保持原 SPI 速率）",
        "Cancelled switching to 30 MHz (keeping the previous SPI speed)",
    ),
    ("已取消图案检查", "Pattern check cancelled"),
    ("已取消填充", "Fill cancelled"),
    (
        "已取消开启 CH347 读取翻倍",
        "Cancelled enabling CH347 Read Boost",
    ),
    (
        "已取消开启 CH347 读取翻倍：当前状态已变化",
        "Cancelled enabling CH347 Read Boost: current state changed",
    ),
    (
        "已取消开启 XTW-5 读取翻倍",
        "XTW-5 Read Boost enable cancelled",
    ),
    (
        "已取消开启 XTW-5 读取翻倍：当前状态已变化",
        "XTW-5 Read Boost enable cancelled: state changed",
    ),
    ("已取消操作", "Operation cancelled"),
    (
        "已取消选择 XTW-3 固件包",
        "XTW-3 firmware selection cancelled",
    ),
    (
        "已取消选择 XTW-5 固件包",
        "XTW-5 firmware selection cancelled",
    ),
    ("已取消选择备份文件夹", "Backup folder selection cancelled"),
    ("已取消选择文件", "File selection cancelled"),
    (
        "已填充写入缓冲：0x{:X}..0x{:X}，{} 字节，填充值 0x{value:02X}",
        "Filled write buffer: 0x{:X}..0x{:X}, {} bytes, value 0x{value:02X}",
    ),
    (
        "已复制选区 0x{:X}..0x{:X}（{} 字节）到剪贴板",
        "Copied selection 0x{:X}..0x{:X} ({} bytes) to clipboard",
    ),
    ("已安装，继续", "Installed, continue"),
    (
        "已将 SFDP 参数应用到当前芯片描述。",
        "Applied SFDP parameters to the current chip description.",
    ),
    (
        "已将读出缓冲完整复制到写入缓冲；读出缓冲保持不变",
        "Copied read buffer to write buffer; read buffer unchanged",
    ),
    ("已尝试 SPI NAND，无匹配", "Tried SPI NAND; no match"),
    (
        "已捕获备份: main {} B, spare {} B（{} 块）",
        "Backup captured: main {} B, spare {} B ({} block(s))",
    ),
    (
        "已接受 36 MHz 读取风险；主机会在读取时自动校准并补偿 1-bit 对齐",
        "Accepted 36 MHz read risk; the host will calibrate and compensate 1-bit alignment on reads",
    ),
    (
        "已接受 CH347 60 MHz 读取风险；读取阶段将使用翻倍时钟（建议先运行自动训练验证）",
        "Accepted CH347 60 MHz read risk; reads will use the boosted clock (run Auto Train first to validate)",
    ),
    ("已擦除", "Erased"),
    ("已断开编程器", "Disconnected from programmer"),
    ("已暂停", "Paused"),
    ("已用时间", "Elapsed"),
    ("已读取", "Read"),
    (
        "已跳过坏块中的 {skipped} 字节（读为 0xFF）",
        "Skipped {skipped} bytes in bad blocks (read as 0xFF)",
    ),
    ("已连接", "Connected"),
    ("已连接 {summary}", "Connected: {summary}"),
    (
        "已选择 CH347 SPI 模式 {}，连接后应用",
        "Selected CH347 SPI mode {}; it will be applied on connect",
    ),
    (
        "已选择 XTW-3 烧录模式 {}，连接后应用",
        "Selected XTW-3 socket mode {}; it will be applied on connect",
    ),
    (
        "已选择 XTW-5 SPI VCC 自动（跟随芯片元数据），连接后应用",
        "Selected automatic XTW-5 SPI VCC (follow chip metadata); it will be applied on connect",
    ),
    (
        "已选择 XTW-5 SPI VCC 覆盖: {}，连接后应用",
        "Selected XTW-5 SPI VCC override: {}; it will be applied on connect",
    ),
    (
        "已选择 XTW-5 SPI 通道 {}，连接后应用",
        "Selected XTW-5 SPI channel {}; it will be applied on connect",
    ),
    (
        "已选择 XTW-5 SPI 速率 {}，连接后应用",
        "Selected XTW-5 SPI speed {}; it will be applied on connect",
    ),
    (
        "已选择 XTW-5 写入翻倍{}，连接后应用",
        "Selected XTW-5 Write Boost{}; it will be applied on connect",
    ),
    (
        "已选择 XTW-5 读取翻倍{}，连接后应用",
        "Selected XTW-5 Read Boost{}; it will be applied on connect",
    ),
    (
        "已选择 {} · 容量 {} · 双缓冲区 {}",
        "Selected {} · capacity {} · dual buffers {}",
    ),
    ("并校验", "and verify"),
    ("序列号", "Serial"),
    ("序列号写入完成", "Serial write complete"),
    (
        "序列号按 32 位小端写入；自动流程勾选“序列号”时，每轮成功后按模式递增或递减。.cap 文件自动跳过前 2048 字节头。",
        "Serial numbers are written as 32-bit little-endian; with Serial enabled in the auto sequence each successful run increments or decrements it. .cap files skip the leading 2048-byte header.",
    ),
    ("序列号设置无效", "Invalid serial settings"),
    ("开启", "On"),
    (
        "开启读取翻倍失败: {err}",
        "Failed to enable Read Boost: {err}",
    ),
    ("开始刷写", "Flash"),
    ("开始自动", "Start Auto"),
    (
        "当前 CH347 后端不支持写入翻倍",
        "Current CH347 backend does not support Write Boost",
    ),
    (
        "当前 CH347 后端不支持读取翻倍",
        "Current CH347 backend does not support Read Boost",
    ),
    (
        "当前 XTW-5 固件不支持写入翻倍（需要带 .8B/.8S/.8R/.8C/.8K/.8P 标记的 v14+ 固件）",
        "Current XTW-5 firmware does not support Write Boost (requires v14+ with .8B/.8S/.8R/.8C/.8K/.8P)",
    ),
    (
        "当前 XTW-5 固件不支持原始 SPI 操作（读取/写入安全寄存器需要带 .8X/.8N 标记的 v20+ 固件，SPI NAND 需要 .8N 固件）",
        "Current XTW-5 firmware does not support raw SPI operations (security-register read/write requires v20+ firmware marked .8X/.8N; SPI NAND requires .8N firmware)",
    ),
    (
        "当前 XTW-5 固件不支持固件内图案检查（需要带 .8P 标记的 v19+ 固件）",
        "Current XTW-5 firmware does not support on-chip pattern check (requires v19+ firmware marked .8P)",
    ),
    (
        "当前 XTW-5 固件不支持固件内快速校验（需要带 .8C/.8K/.8P 标记的 v17+ 固件）",
        "Current XTW-5 firmware does not support on-chip fast verify (requires v17+ firmware marked .8C/.8K/.8P)",
    ),
    (
        "当前 XTW-5 固件不支持固件内查空（需要带 .8K/.8P 标记的 v18+ 固件）",
        "Current XTW-5 firmware does not support on-chip blank check (requires v18+ firmware marked .8K/.8P)",
    ),
    (
        "当前 XTW-5 固件不支持按扇区/块擦除（需要带 .8S/.8R/.8C/.8K/.8P 标记的 v15+ 固件）",
        "Current XTW-5 firmware does not support sector/block erase (requires v15+ firmware marked .8S/.8R/.8C/.8K/.8P)",
    ),
    (
        "当前 XTW-5 固件不支持按扇区/块擦除（需要带 .8S/.8R/.8C/.8K/.8P 标记的 v15+ 固件），只能整片擦除 0x0..0x{:X}",
        "Current XTW-5 firmware does not support sector/block erase (requires v15+ firmware marked .8S/.8R/.8C/.8K/.8P); only full-chip erase 0x0..0x{:X} is available",
    ),
    (
        "当前 XTW-5 固件不支持读取翻倍（需要带 .8R/.8C/.8K/.8P 标记的 v16+ 固件）",
        "Current XTW-5 firmware does not support Read Boost (requires v16+ with .8R/.8C/.8K/.8P)",
    ),
    (
        "当前 XTW-5 连接不支持显式 SPI 通道选择",
        "The connected XTW-5 does not support explicit SPI channel selection",
    ),
    ("当前: {} ⇄", "Current: {} ⇄"),
    (
        "当前为 XTW-5 {}，SPI2 固定最高 18 MHz，不支持{action}（仅通道 0/SPI1 支持）",
        "XTW-5 {}: SPI2 is limited to 18 MHz and does not support {action} (channel 0/SPI1 only)",
    ),
    (
        "当前为 XTW-5 {}，SPI2 最高固定 18 MHz，不支持写入翻倍（仅通道 0/SPI1 支持）",
        "Current XTW-5 {}: SPI2 is limited to 18 MHz and does not support Write Boost (channel 0/SPI1 only)",
    ),
    (
        "当前为 XTW-5 {}，SPI2 最高固定 18 MHz，不支持读取翻倍（仅通道 0/SPI1 支持）",
        "Current XTW-5 {}: SPI2 is limited to 18 MHz and does not support Read Boost (channel 0/SPI1 only)",
    ),
    (
        "当前为 XTW-5 通道 1（SPI2），固定最高 18 MHz，不支持写入翻倍（仅通道 0/SPI1 支持）",
        "XTW-5 channel 1 (SPI2) is limited to 18 MHz; Write Boost is only available on channel 0 (SPI1)",
    ),
    (
        "当前为 XTW-5 通道 1（SPI2），固定最高 18 MHz，不支持读取翻倍（仅通道 0/SPI1 支持）",
        "XTW-5 channel 1 (SPI2) is limited to 18 MHz; Read Boost is only available on channel 0 (SPI1)",
    ),
    (
        "当前为通道 1 (SPI2)，固定最高 18 MHz，不支持写入翻倍（仅通道 0/SPI1 支持）",
        "Channel 1 (SPI2) is limited to 18 MHz; Write Boost is only available on channel 0 (SPI1)",
    ),
    (
        "当前为通道 1 (SPI2)，固定最高 18 MHz，不支持读取翻倍（仅通道 0/SPI1 支持）",
        "Channel 1 (SPI2) is limited to 18 MHz; Read Boost is only available on channel 0 (SPI1)",
    ),
    (
        "当前按 偏移 / 长度 输入（左框=偏移，右框=长度）；点击切换为 起点 / 终点",
        "Offset / Length input (left = offset, right = length); click to switch to Start / End",
    ),
    (
        "当前按 起点 / 终点 输入（左框=起点，右框=终点）；终点为不包含的结束地址，长度 = 终点 - 起点；点击切换为 偏移 / 长度",
        "Start / End input (left = start, right = exclusive end; length = end - start); click to switch to Offset / Length",
    ),
    ("当前缓冲区不可编辑", "Current buffer is not editable"),
    (
        "当前编程器/固件不支持固件内快速校验（需要 XTW-5 .8C/.8K/.8P 固件与 SPI NOR 芯片）",
        "Current programmer/firmware does not support on-device fast verify (requires XTW-5 .8C/.8K/.8P firmware and SPI NOR)",
    ),
    (
        "当前编程器/固件不支持显式 SPI 通道选择",
        "Current programmer/firmware does not support explicit SPI channel selection",
    ),
    (
        "当前编程器不支持 SPI VCC 覆盖",
        "Current programmer does not support SPI VCC override",
    ),
    (
        "当前编程器不支持 SPI 模式选择",
        "Current programmer does not support SPI mode selection",
    ),
    (
        "当前编程器不支持 SPI 通道选择",
        "Current programmer does not support SPI channel selection",
    ),
    (
        "当前编程器不支持修改 SPI 速率",
        "Current programmer does not support SPI speed changes",
    ),
    (
        "当前编程器不支持熔丝/加密位操作",
        "The current programmer does not support fuse/lock operations",
    ),
    ("当前芯片不可写", "Chip is not writable"),
    (
        "当前芯片为只读/不支持写入，无法启动批量烧录",
        "The selected chip is read-only or unsupported for writing; batch burn cannot start",
    ),
    (
        "当前芯片为只读/不支持的协议，禁止擦除或写入",
        "Chip is read-only/unsupported; erase and write are disabled",
    ),
    (
        "当前芯片没有受支持的安全寄存器配置",
        "No supported security-register profile for this chip",
    ),
    (
        "当前芯片的安全寄存器配置不支持擦除命令",
        "This chip's security-register profile does not support erase",
    ),
    ("当前范围无效: {err}", "Invalid current range: {err}"),
    (
        "当前连接不支持 CH347 SPI 模式选择",
        "The current connection does not support CH347 SPI mode selection",
    ),
    (
        "当前连接不支持 XTW-5 SPI VCC 覆盖（仅 XTW-5 后端可用）",
        "The current connection does not support XTW-5 SPI VCC override (XTW-5 backend only)",
    ),
    (
        "当前连接的编程器不支持 SPI 自动训练（仅 XTW-5 / XTW100 / CH347 / EZP2025）",
        "Connected programmer does not support SPI Auto Train (XTW-5 / XTW100 / CH347 / EZP2025 only)",
    ),
    (
        "当前连接的编程器不支持写入翻倍",
        "Current programmer does not support Write Boost",
    ),
    (
        "当前连接的编程器不支持读取翻倍",
        "Current programmer does not support Read Boost",
    ),
    (
        "当前连接的编程器不是 XTW-3，无法执行 XTW-3 固件更新",
        "Connected programmer is not an XTW-3; XTW-3 firmware update is unavailable",
    ),
    (
        "当前连接的编程器不是 XTW-5",
        "Connected programmer is not an XTW-5",
    ),
    (
        "当前连接的编程器不是 XTW-5，无法执行 XTW-5 固件更新",
        "Connected programmer is not an XTW-5; XTW-5 firmware update is unavailable",
    ),
    (
        "当前连接的编程器已不在线，已断开连接",
        "Programmer is no longer online; disconnected",
    ),
    ("快速图案", "Fast pattern"),
    (
        "快速图案检查失败：MCU 内部检测到首个不匹配地址 0x{address:X}（期望 {}）；未执行 USB 慢速读出，如需定位具体字节请使用“读出”手动检查",
        "Fast pattern check failed: MCU found first mismatch at 0x{address:X} (expected {}); no slow USB readback was performed—use Read to inspect bytes manually",
    ),
    (
        "快速图案检查通过：MCU 内部检测全为 {}（无 USB 数据回传）",
        "Fast pattern check passed: MCU detected all {} (no USB data returned)",
    ),
    ("快速查空", "Fast blank"),
    (
        "快速查空失败：MCU 内部检测到非 0xFF 数据（首个非空地址 0x{address:X}）；未执行 USB 慢速读出，如需定位具体字节请使用“读出”手动检查",
        "Fast blank check failed: MCU detected non-0xFF data (first at 0x{address:X}); no slow USB readback was performed—use Read to inspect bytes manually",
    ),
    (
        "快速查空通过：MCU 内部读取并直接检测全 0xFF（无 USB 数据回传）",
        "Fast blank check passed: MCU scanned directly and detected all 0xFF (no USB data returned)",
    ),
    ("快速校验", "Fast verify"),
    ("快速校验 CRC32 不一致", "Fast verify CRC32 mismatch"),
    (
        "快速校验 CRC32 不一致（写入缓冲 0x{expected_crc:08X}，芯片 0x{actual_crc:08X}）；校验失败，不执行 USB 慢速回退。请检查连接/接触并重刷，或使用“读出”进行手动慢速校验",
        "Fast verify CRC32 mismatch (write buffer 0x{expected_crc:08X}, chip 0x{actual_crc:08X}); verify failed without slow USB fallback. Check connection/contact and reprogram, or use Read for manual slow verification",
    ),
    (
        "快速校验 CRC32 不一致（写入缓冲 0x{write_crc:08X}，芯片 0x{chip_crc:08X}）；校验失败，不执行 USB 慢速回退。请检查连接/接触并重刷，或使用“读出”进行手动慢速校验",
        "Fast verify CRC32 mismatch (write buffer 0x{write_crc:08X}, chip 0x{chip_crc:08X}); verify failed without slow USB fallback. Check connection/contact and reprogram, or use Read for manual slow verification",
    ),
    ("快速校验通过", "Fast verify passed"),
    (
        "快速校验通过：MCU 内部读取并计算 CRC32=0x{actual_crc:08X}（无 USB 数据回传）",
        "Fast verify passed: MCU read and computed CRC32=0x{actual_crc:08X} internally (no USB data returned)",
    ),
    (
        "快速校验通过：MCU 内部读取并计算 CRC32=0x{chip_crc:08X}（无 USB 数据回传）",
        "Fast verify passed: MCU read and computed CRC32=0x{chip_crc:08X} internally (no USB data returned)",
    ),
    ("总进度", "Overall"),
    ("总进度 --", "Overall --"),
    (
        "总进度 -- · 0x0 / 0x{overall_chip_size:X}",
        "Overall -- · 0x0 / 0x{overall_chip_size:X}",
    ),
    (
        "总进度 {overall_pct:.1}% · 0x{overall_offset:X} / 0x{overall_chip_size:X}",
        "Overall {overall_pct:.1}% · 0x{overall_offset:X} / 0x{overall_chip_size:X}",
    ),
    ("总进度信息", "Overall progress"),
    ("总进度：", "Overall:"),
    (
        "恢复写入翻倍失败: {err}",
        "Failed to restore write boost: {err}",
    ),
    (
        "恢复读取翻倍失败: {err}",
        "Failed to restore read boost: {err}",
    ),
    (
        "慢速校验失败: 读出缓冲 CRC32=0x{rc:08X}，写入缓冲 CRC32=0x{wc:08X}",
        "Slow verify failed: read buffer CRC32=0x{rc:08X}, write buffer CRC32=0x{wc:08X}",
    ),
    (
        "慢速校验通过: 读出缓冲与写入缓冲一致（CRC32=0x{rc:08X}）",
        "Slow verify passed: read and write buffers match (CRC32=0x{rc:08X})",
    ),
    ("成功", "success"),
    ("扇区映射表", "Sector map"),
    ("扇区映射表: {}", "Sector map: {}"),
    (
        "手册校正: {field} {current} -> {replacement}（{note}; {source}）",
        "Datasheet correction: {field} {current} -> {replacement} ({note}; {source})",
    ),
    ("手动编辑", "Manual edit"),
    ("打开", "Open"),
    ("打开 CH341A 失败", "Failed to open CH341A"),
    (
        "打开 WCH CH341 设备失败（Win32 错误 {}）。请确认已安装 WCH CH341 驱动且设备未被其他程序占用。",
        "Failed to open WCH CH341 device (Win32 error {}). Confirm the WCH CH341 driver is installed and the device is not in use.",
    ),
    ("打开到指定offset", "Open at Offset"),
    ("执行写入", "Run Write"),
    ("执行差分写入", "Run Differential Write"),
    ("执行擦除", "Run Erase"),
    ("执行跳空+差分写入", "Run Skip Blank + Differential"),
    ("执行跳空写入", "Run Skip Blank Write"),
    ("执行跳空擦除", "Run Skip Blank Erase"),
    ("扩展设置", "Extensions"),
    ("扫描坏块", "Scan Bad Blocks"),
    (
        "扫描并识别所有已连接的编程器设备：单台设备连接当前标签页，多台设备按顺序自动分配到标签页 1–4；无实机时回退到 Mock 模拟器",
        "Scan and identify all connected programmer devices: one device connects to the current tab, multiple devices are assigned to tabs 1–4 in order; fall back to Mock when none is found",
    ),
    ("批量烧录", "Batch Burn"),
    (
        "批量烧录: 未匹配到芯片型号，等待取出并更换芯片",
        "Batch burn: no matching chip model, remove and replace the chip",
    ),
    (
        "批量烧录: 未选择芯片，等待取出并更换芯片",
        "Batch burn: no chip selected, remove and replace the chip",
    ),
    (
        "批量烧录: 本轮失败，等待取出并更换芯片",
        "Batch burn: this cycle failed, remove and replace the chip",
    ),
    (
        "批量烧录: 本轮烧录完成，等待取出并更换芯片",
        "Batch burn: cycle completed, remove and replace the chip",
    ),
    (
        "批量烧录: 检测到芯片，开始执行自动序列",
        "Batch burn: chip detected, starting auto sequence",
    ),
    (
        "批量烧录: 缓冲区不可用，等待取出并更换芯片",
        "Batch burn: buffer unavailable, remove and replace the chip",
    ),
    (
        "批量烧录: 自动流程未启动，等待取出并更换芯片",
        "Batch burn: auto sequence did not start, remove and replace the chip",
    ),
    (
        "批量烧录: 芯片容量变化需要确认",
        "chip capacity changed and needs confirmation",
    ),
    (
        "批量烧录: 芯片已移除，等待放入下一颗芯片",
        "Batch burn: chip removed, waiting for the next chip",
    ),
    ("批量烧录已停止", "Batch burn stopped"),
    (
        "批量烧录已启动：等待放入芯片，检测到后按当前所选芯片执行自动序列；取出芯片后可放入下一颗",
        "Batch burn started: insert a chip; the selected chip model will run the auto sequence automatically; remove it and insert the next chip",
    ),
    (
        "批量烧录（检测芯片自动放入）：启动后定时检测芯片；检测到芯片后按当前所选芯片执行自动序列，取出芯片后等待下一颗；同一颗芯片不会被重复烧录",
        "Batch burn (burn on insert): polls for a chip; when detected, runs the auto sequence for the currently selected chip; after removal waits for the next chip; the same chip is never burned twice",
    ),
    (
        "把 32 位序列号按小端写入写入缓冲的地址偏移（自动流程可勾选“序列号”并在随后擦除/写入）",
        "Write a 32-bit serial number little-endian at the address offset in the write buffer (enable Serial in the auto sequence to erase/write it afterwards)",
    ),
    ("拒绝", "refused"),
    (
        "按 DWORD（32 位小端）检查",
        "Check as little-endian DWORD (32-bit)",
    ),
    ("按地址加载文件...", "Load File at Address..."),
    (
        "按芯片标称擦除时间估算",
        "Estimated from nominal chip erase time",
    ),
    ("探测 I2C", "Probe I2C"),
    ("探测跳过", "Probe skipped"),
    ("接受风险并继续", "Accept Risk and Continue"),
    ("接口", "Interface"),
    ("接近硬件时序极限", "Near hardware timing limit"),
    ("提示", "Note"),
    (
        "提示: 0x31 检测标志显示 {} 当前未检测到芯片；仍按显式选择继续",
        "Note: 0x31 flags report no chip on {}; continuing with the explicit selection",
    ),
    ("提示: {note}", "Hint: {note}"),
    (
        "提示: 一拖二模式需要 CH1 与 CH2 均检测到芯片，否则操作会被拒绝",
        "Note: Dual mode requires chips on both CH1 and CH2; operations are rejected otherwise",
    ),
    (
        "提示: 不会自动查空，请先自行确认芯片为空（可先执行查空/擦除）；如芯片可能非空，请关闭“跳空”以执行差分 RMW。",
        "Note: no automatic blank check; confirm the chip is blank first (Blank/Erase), or turn off Skip Blank for differential RMW.",
    ),
    (
        "提示: 当前 XTW-5 活动通道为 {}，SPI2 固定最高 18 MHz，读取翻倍/写入翻倍仅对通道 0（SPI1）有效，已禁用翻倍选项",
        "Note: active XTW-5 channel is {}; SPI2 is limited to 18 MHz and boost is only available on channel 0 (SPI1); boost options disabled",
    ),
    (
        "提示: 执行时会先读取芯片内容用于判断，不会修改写入缓冲；非空擦除单元仍按硬件擦除单元擦除。",
        "Note: the chip is read first to decide which units are blank; the write buffer is not modified, and non-blank units are still erased at hardware erase-unit granularity.",
    ),
    (
        "提示: 未加载/编辑的写入缓冲字节自动采用读出基线，保留已加载/编辑的目标数据。",
        "Note: untouched write-buffer bytes use the read baseline; loaded/edited target data is preserved.",
    ),
    (
        "提示: 没有新增差异，执行时不会修改芯片。",
        "Note: no new differences; the chip will not be modified.",
    ),
    (
        "提示: 跳空模式假设芯片在跳过区域已为空白；如不确定请先执行查空，或改为差分写入。",
        "Note: Skip Blank assumes skipped areas are blank; run Blank check first if unsure, or use Differential write.",
    ),
    (
        "提示: 逐段读取芯片补齐基线，保留写入缓冲已加载/编辑的字节，仅修改差异单元。",
        "Note: reads chip segments to fill the baseline, keeps loaded/edited write bytes, and modifies only differing units.",
    ),
    (
        "提示: 通道 1（SPI2）固定最高 18 MHz，读取翻倍/写入翻倍仅对通道 0（SPI1）有效，已关闭并禁用翻倍选项",
        "Note: channel 1 (SPI2) is limited to 18 MHz and boost is only available on channel 0 (SPI1); boost disabled",
    ),
    ("插入", "Insert"),
    ("插入粘贴", "Paste Insert"),
    ("插入粘贴到", "Paste insert at"),
    ("操作", "Operation"),
    ("操作: ID 校验", "Operation: ID Check"),
    (
        "操作: {mode}   目标范围: 0x{:X} - 0x{:X} ({})",
        "Operation: {mode}   Target range: 0x{:X} - 0x{:X} ({})",
    ),
    ("操作日志", "Log"),
    ("操作选项", "Options"),
    ("擦除", "Erase"),
    ("擦除中", "Erasing"),
    ("擦除前芯片仍处于忙状态", "Chip is still busy before erase"),
    ("擦除失败", "Erase failed"),
    ("擦除失败（跳空擦除）", "Erase failed (Skip Blank Erase)"),
    ("擦除安全寄存器", "Erase Security Register"),
    ("擦除安全寄存器 {}", "Erase Security Register {}"),
    ("擦除安全寄存器失败", "Erase security register failed"),
    ("擦除完成", "Erase complete"),
    ("擦除完成（跳空擦除）", "Erase complete (Skip Blank Erase)"),
    ("擦除指令", "Erase commands"),
    ("擦除指令: {ops}", "Erase ops: {ops}"),
    ("擦除指令: {}", "Erase ops: {}"),
    ("擦除映射", "Erase map"),
    ("擦除映射: {bands}", "Erase map: {bands}"),
    (
        "擦除模式: 跳空擦除（先读取受影响的擦除单元，仅擦除其中含非 0xFF 数据的单元；空白擦除单元跳过）",
        "Erase mode: Skip Blank Erase (read affected erase units first and erase only units containing non-0xFF data; blank units are skipped)",
    ),
    ("擦除语义", "Erase semantics"),
    ("擦除语义: {}", "Erase semantics: {}"),
    ("支持", "Supported"),
    (
        "支持 0x 十六进制、十进制、KiB / MiB",
        "Supports 0x hex, decimal, KiB / MiB",
    ),
    ("支持 0x 十六进制或十进制", "Supports 0x hex or decimal"),
    ("支持整片擦除", "Chip erase"),
    ("支持整片擦除: {}", "Chip erase: {}"),
    ("放置方式", "Placement"),
    ("数值为空", "Value is empty"),
    ("数值溢出: {text}", "Numeric overflow: {text}"),
    ("数据", "Data"),
    (
        "数据库中没有可模拟的 SPI NOR 芯片",
        "No simulated SPI NOR chip in the database",
    ),
    ("数据库中没有索引 {id}", "No database index {id}"),
    ("整片", "Full"),
    ("文件", "file"),
    ("文件不包含数据", "File contains no data"),
    ("文件夹对话框失败", "Folder dialog failed"),
    ("文件对话框失败", "File dialog failed"),
    ("断开", "Disconnect"),
    ("无", "None"),
    ("无匹配，保持未选择", "No match; keeping unselected"),
    ("无效", "invalid"),
    ("无效数值: {text}", "Invalid number: {text}"),
    (
        "无效的 Pattern 字节: {token}",
        "Invalid pattern byte: {token}",
    ),
    ("无法", "cannot"),
    (
        "无法占用接口 0：{e}。请关闭其他占用 XTW-5 的程序后重试。",
        "Failed to claim interface 0: {e}. Close other programs using XTW-5 and retry.",
    ),
    (
        "无法占用接口 0：{e}。请关闭其他占用设备的程序，并确认接口已绑定 WinUSB。",
        "Failed to claim interface 0: {e}. Close other programs using the device and confirm interface 0 is bound to WinUSB.",
    ),
    ("无法填充：{err}", "Cannot fill: {err}"),
    ("无法打开系统剪贴板", "Failed to open system clipboard"),
    (
        "无法枚举 WCH CH341 设备接口（Win32 错误 {}）。请安装 WCH CH341 驱动（CH341PAR/WDM，64 位系统为 CH341W64.SYS）。",
        "Failed to enumerate WCH CH341 device interface (Win32 error {}). Install the WCH CH341 driver (CH341PAR/WDM; CH341W64.SYS on 64-bit Windows).",
    ),
    ("无法检查：{err}", "Cannot check: {err}"),
    (
        "无法获取 XTW-5 SPI 通道检测状态",
        "Cannot get XTW-5 SPI channel detection state",
    ),
    (
        "无法获取 XTW-5 SPI 通道状态",
        "Cannot get XTW-5 SPI channel state",
    ),
    ("无芯片", "Absent"),
    ("日志回到底部", "Scroll logs to bottom"),
    ("是", "Yes"),
    ("普通模式", "Normal"),
    ("暂停", "Pause"),
    ("暂停中", "Pausing"),
    ("暂停失败", "Pause failed"),
    ("暂无日志", "No logs"),
    (
        "暂无输出：执行 SFDP、坏块扫描或读写操作后在此显示详情。",
        "No output yet. Run SFDP, Bad Blocks, or a read/write operation to see details here.",
    ),
    (
        "最高稳定速率: {}（已自动选择）",
        "Highest stable speed: {} (auto-selected)",
    ),
    (
        "最高稳定配置: {} + 读取翻倍（36 MHz）（已自动选择）",
        "Highest stable configuration: {} + Read Boost (36 MHz) (auto-selected)",
    ),
    ("有芯片", "Present"),
    ("期望 ID: {expected_text}", "Expected ID: {expected_text}"),
    ("未发现", "Not found"),
    (
        "未发现 0x50..0x57 范围内的 I2C 器件",
        "No I2C device found in range 0x50..0x57",
    ),
    ("未发现 CH341A", "No CH341A found"),
    ("未发现坏块", "No bad blocks found"),
    ("未发现设备", "No device found"),
    (
        "未发现设备（请确认驱动已绑定且与所选接口/驱动匹配）",
        "No device found (check that the driver is bound and matches the selected interface/driver)",
    ),
    (
        "未应用 SFDP 参数: {err}",
        "SFDP parameters not applied: {err}",
    ),
    (
        "未找到 WCH 驱动下的 CH341A 设备接口。请安装 WCH CH341 驱动（CH341PAR/WDM），或改用 WinUSB/libusb 后端。",
        "No CH341A device interface found under the WCH driver. Install the WCH CH341 driver (CH341PAR/WDM) or use the WinUSB/libusb backend.",
    ),
    (
        "未找到 XTW-3 可移动磁盘（卷容量 18,944 字节，VID 1a86:5722）",
        "XTW-3 removable volume not found (volume size 18,944 bytes, VID 1a86:5722)",
    ),
    (
        "未找到 XTW-5 (1a86:1001) 设备",
        "XTW-5 (1a86:1001) device not found",
    ),
    (
        "未找到 libusb0.dll（Win32 错误 {code}）。请安装 libusb-win32 驱动（libusb0.sys，驱动通常把 64 位 libusb0.dll 安装到 System32），或把 64 位 libusb0.dll 放到程序目录/PATH 中。",
        "libusb0.dll not found (Win32 error {code}). Install the libusb-win32 driver (libusb0.sys; 64-bit libusb0.dll is usually installed to System32) or place 64-bit libusb0.dll in the program directory or PATH.",
    ),
    ("未找到设备", "No device found"),
    ("未校验", "Not verified"),
    ("未校验/失败", "Not verified/failed"),
    (
        "未检测到 SPI NOR 或 SPI NAND 芯片（0x9F 返回全 0 或全 FF）",
        "No SPI NOR or SPI NAND detected (0x9F returned all 0 or all FF)",
    ),
    ("未检测到 SPI NOR 芯片", "No SPI NOR chip detected"),
    (
        "未检测到芯片（0x31 返回空）",
        "No chip detected (0x31 returned empty)",
    ),
    (
        "未检测到芯片（XTW-3 0x31 返回空检测结果）",
        "No chip detected (XTW-3 0x31 returned an empty detection result)",
    ),
    ("未知", "Unknown"),
    ("未知板型", "Unknown profile"),
    ("未知通道", "Unknown channel"),
    (
        "未覆盖（该范围尚未从芯片读取，未参与比对）",
        "Not covered (range not read from chip; not compared)",
    ),
    ("未连接", "Disconnected"),
    ("来源", "Sources"),
    ("来源: {}", "Source: {}"),
    ("来源详情", "Source Details"),
    ("板型", "Profile"),
    ("枚举 USB 总线失败", "Failed to enumerate USB buses"),
    ("枚举 USB 设备失败", "Failed to enumerate USB devices"),
    ("枚举设备失败", "Device enumeration failed"),
    ("查找", "Search"),
    ("查空", "Blank"),
    ("查空中", "Blank checking"),
    ("查空失败", "Blank check failed"),
    ("查空通过", "Blank check passed"),
    ("查空通过（全为 0xFF）", "Blank check passed (all 0xFF)"),
    (
        "查询 XTW-3 CH1/CH2 两个通道的芯片检测状态（命令 0x38）",
        "Query chip detection status on both XTW-3 CH1/CH2 channels (command 0x38)",
    ),
    ("校验", "Verify"),
    (
        "校验: {}   跳过未变单元: {}",
        "Verify: {}   Skipped unchanged units: {}",
    ),
    ("校验中", "Verifying"),
    ("校验固件中", "Verifying firmware"),
    ("校验失败", "Verify failed"),
    ("校验目标芯片", "Verify destination chip"),
    (
        "校验读回 CRC32: 0x{crc:08X}",
        "Verify readback CRC32: 0x{crc:08X}",
    ),
    ("校验通过", "Verify passed"),
    ("检查", "Check"),
    (
        "检查范围: 0x{:X} - 0x{:X}（{} 字节）。默认取当前选区；没有选区时取自范围输入。",
        "Range: 0x{:X} - 0x{:X} ({} bytes). Defaults to the current selection, or the range inputs if none.",
    ),
    (
        "检查范围默认取当前缓冲区选区；也可在此修改（支持 0x 十六进制、十进制及 KiB / MiB 单位）。",
        "The check range defaults to the current buffer selection; edit it here (supports hex 0x, decimal, and KiB / MiB units).",
    ),
    ("检测 NAND", "Detect NAND"),
    ("检测 NOR", "Detect NOR"),
    (
        "检测 {}: ID {id}，候选 {} 个",
        "Detect {}: ID {id}, {} candidate(s)",
    ),
    ("检测中", "Detecting"),
    (
        "检测候选（{} 个，请选择）",
        "Detected candidates ({}), select one",
    ),
    (
        "检测到 24 EEPROM（无标准 ID，请手动选择型号）",
        "24-series EEPROM detected (no standard ID; select the model manually)",
    ),
    (
        "检测到编程器已拔出，已断开连接",
        "Programmer unplugged; disconnected",
    ),
    (
        "检测到通道 0 与通道 1 均有芯片（双通道）",
        "Chips detected on both channel 0 and channel 1 (dual channel)",
    ),
    ("检测失败", "Detection failed"),
    ("检测提示: {note}", "Detection note: {note}"),
    ("检测通道", "Check Channels"),
    ("模式", "Mode"),
    ("模式：递减", "Mode: Decrement"),
    ("模式：递增", "Mode: Increment"),
    ("模拟器不支持该芯片", "Simulator does not support this chip"),
    ("模拟芯片 {} 已就绪", "Simulated chip {} is ready"),
    ("正在", ""),
    ("正在使用显式选择的 {}", "Using explicitly selected {}"),
    ("正在保存", "Saving"),
    ("正在写入", "Writing"),
    ("正在切换", "Switching"),
    (
        "正在切换 CH347 SPI 模式: {}",
        "Switching CH347 SPI mode: {}",
    ),
    (
        "正在切换 XTW-3 烧录模式: {}",
        "Switching XTW-3 socket mode: {}",
    ),
    (
        "正在切换 XTW-5 SPI 通道: {}",
        "Switching XTW-5 SPI channel: {}",
    ),
    ("正在加载", "Loading"),
    ("正在取消", "Cancelling"),
    ("正在取消…", "Cancelling..."),
    ("正在恢复", "Restoring"),
    (
        "正在恢复 XTW-5 SPI VCC 自动（跟随芯片元数据）",
        "Restoring automatic XTW-5 SPI VCC (follow chip metadata)",
    ),
    ("正在擦除", "Erasing"),
    ("正在查空", "Blank checking"),
    ("正在校验", "Verifying"),
    ("正在检测", "Detecting"),
    ("正在设置", "Setting"),
    (
        "正在设置 XTW-5 SPI VCC 覆盖: {}",
        "Setting XTW-5 SPI VCC override: {}",
    ),
    ("正在读取", "Reading"),
    ("正在读取安全寄存器 {}…", "Reading security register {}..."),
    ("段", "runs"),
    (
        "每个字节随机生成 0x00..0xFE（不会生成 0xFF），用于生成测试图案。",
        "Each byte is random 0x00..0xFE (never 0xFF) for test patterns.",
    ),
    ("每块页数", "Pages per block"),
    (
        "每块页数: {pages_per_block}",
        "Pages/block: {pages_per_block}",
    ),
    ("没有指定熔丝或加密位数据", "No fuse or lock data specified"),
    ("没有检测到 SPI 芯片", "No SPI chip detected"),
    (
        "没有检测到 SPI 芯片（JEDEC ID 全 0 或全 FF）",
        "No SPI chip detected (JEDEC ID all 0 or all FF)",
    ),
    ("测速", "Benchmark"),
    ("测速中", "Benchmarking"),
    ("测速失败", "Benchmark failed"),
    ("测速完成", "Benchmark complete"),
    ("清空剪贴板失败", "Failed to clear clipboard"),
    ("清空双缓冲", "Clear Both Buffers"),
    (
        "点击字节选择 · Shift+点击扩展 · Ctrl+A 全选 · 直接输入十六进制字节覆写",
        "Click to select · Shift+Click to extend · Ctrl+A select all · type hex to overwrite",
    ),
    ("熔丝/加密", "Fuse/Lock"),
    ("熔丝/加密位", "Fuse/Lock"),
    (
        "熔丝/加密位使用原始字节命令（读取 0x03、写熔丝 0x04、写加密位 0x06），含义随芯片而定，请先读取并确认后再写入；数据最多 43 字节。",
        "Fuse/lock use raw byte commands (read 0x03, write fuse 0x04, write lock 0x06); meaning is chip-specific, read and confirm before writing; up to 43 bytes.",
    ),
    (
        "熔丝/加密位步骤仅支持 EZP2025",
        "The fuse/lock step is only supported on EZP2025",
    ),
    ("熔丝数据 (HEX)", "Fuse Data (HEX)"),
    ("熔丝长度", "Fuse Length"),
    ("熔丝长度必须为 1-43 字节", "Fuse length must be 1-43 bytes"),
    ("片上 ECC", "On-die ECC"),
    ("片上 ECC 字节", "ECC OOB bytes"),
    ("片上 ECC 字节: {ecc_bytes}", "ECC bytes: {ecc_bytes}"),
    ("片上 ECC: {}", "On-chip ECC: {}"),
    ("片内复制", "Production copy"),
    (
        "片内复制: 目标芯片已与源芯片内容一致，无需擦写",
        "Production copy: destination already matches source; no erase/write needed",
    ),
    ("片内复制失败", "Production copy failed"),
    ("片内复制完成", "Production copy complete"),
    ("生成操作计划失败", "Failed to build operation plan"),
    ("电压", "Voltage"),
    ("电压: {}", "Voltage: {}"),
    ("目录", "directory"),
    ("目标 RMW 差分写入", "Destination differential RMW write"),
    (
        "目标: {region_label}。范围默认取自当前选区；没有选区时取自范围输入（偏移/长度 或 起点/终点）。",
        "Target: {region_label}. Range defaults to the current selection, or the range inputs (Offset/Length or Start/End).",
    ),
    (
        "目标块内容已经一致，没有擦除或编程",
        "Destination block already matches; no erase or program needed",
    ),
    (
        "目标字已经一致，没有执行写入",
        "Destination word already matches; no write performed",
    ),
    ("瞬时速率", "Rate"),
    ("确认 XTW-3 固件更新", "Confirm XTW-3 Firmware Update"),
    ("确认 XTW-5 固件更新", "Confirm XTW-5 Firmware Update"),
    ("确认写入", "Confirm Write"),
    ("确认差分写入", "Confirm Differential Write"),
    ("确认擦除", "Confirm Erase"),
    ("确认跳空+差分写入", "Confirm Skip Blank + Differential"),
    ("确认跳空写入", "Confirm Skip Blank Write"),
    ("确认跳空擦除", "Confirm Skip Blank Erase"),
    ("空白缓冲区 (0xFF)", "Empty buffer (0xFF)"),
    (
        "第 {} 次 36 MHz 读取失败: {err}",
        "36 MHz read attempt {} failed: {err}",
    ),
    (
        "第 {} 次 36 MHz 读回与 1.125 MHz 基准不一致",
        "36 MHz read attempt {} does not match the 1.125 MHz baseline",
    ),
    (
        "第 {} 次 36 MHz 读回长度 {} 不足 {}",
        "36 MHz read attempt {} returned length {}, shorter than {}",
    ),
    ("第 {} 次读取失败: {err}", "Read attempt {} failed: {err}"),
    (
        "第 {} 次读回与 1.125 MHz 基准不一致",
        "Read attempt {} does not match the 1.125 MHz baseline",
    ),
    (
        "等待 XTW-5 进入 BOOT 模式",
        "Waiting for XTW-5 to enter BOOT mode",
    ),
    (
        "等待 XTW-5 重启进入应用固件",
        "Waiting for XTW-5 to reboot into application firmware",
    ),
    (
        "等待擦除完成超时（WIP 未清零）",
        "Timed out waiting for erase completion (WIP not cleared)",
    ),
    ("等待芯片", "Waiting for chip"),
    (
        "等待芯片写完成超时（WIP 未清零）",
        "Timed out waiting for chip write completion (WIP not cleared)",
    ),
    ("等待设备", "Waiting for device"),
    ("等待设备重启", "Waiting for device reboot"),
    ("类型", "Type"),
    ("类型: {family}", "Type: {family}"),
    (
        "类型: {}   范围: 0x{:X} - 0x{:X} ({})",
        "Type: {}   Range: 0x{:X} - 0x{:X} ({})",
    ),
    ("粘贴", "Paste"),
    ("粘贴失败", "Paste failed"),
    ("系列", "Family"),
    ("系列: {}", "Series: {}"),
    ("终点", "End"),
    ("终点必须大于起点", "End must be greater than start"),
    ("结果", "Result"),
    ("结果 / 详情", "Result / Details"),
    ("结果: 匹配", "Result: matched"),
    ("结果: 跳过（{note}）", "Result: skipped ({note})"),
    ("继续", "Resume"),
    ("缓冲区不可用", "Buffer unavailable"),
    ("缓冲区不可用，无法写入", "Buffer unavailable; cannot write"),
    (
        "缓冲区不可用，无法写入或修改序列号",
        "Buffer unavailable; cannot write or patch the serial number",
    ),
    (
        "缓冲区不可用，无法启动批量烧录",
        "Buffer unavailable; batch burn cannot start",
    ),
    ("缓冲区为空", "Buffer is empty"),
    ("缓冲区校验结果:", "Buffer verify results:"),
    ("缓冲来源", "Buffer source"),
    (
        "编程器会话尚未建立",
        "Programmer session is not established",
    ),
    ("编程器标签页", "Programmer tab"),
    ("编辑", "Edit"),
    ("编辑失败", "Edit failed"),
    ("置顶", "Pin"),
    ("耗时: {:.1} s", "Time: {:.1} s"),
    (
        "耗时: {} ms   有效吞吐: {:.1} KiB/s",
        "Time: {} ms   Effective throughput: {:.1} KiB/s",
    ),
    ("自动", "Auto"),
    (
        "自动写入步骤使用差分写入模式",
        "Auto write step uses Differential mode",
    ),
    (
        "自动写入步骤使用跳空写入：从写入缓冲跳过全 FF 页并直接写入非空页（不读改写）",
        "Auto write step uses Skip Blank: all-FF pages from the write buffer are skipped and remaining pages are programmed directly (no RMW)",
    ),
    (
        "自动写入步骤同时勾选跳空与差分：不会自动查空，直接按跳空写入执行；请确认芯片已为空（可启用自动序列中的查空步骤）",
        "Auto write has Skip Blank and Differential enabled: no automatic blank check runs; confirm the chip is blank (enable Blank Check in the auto sequence)",
    ),
    (
        "自动序列包含擦除：擦除后芯片为全 FF，差分写入会自动跳过目标中的 FF 字节",
        "Auto sequence includes erase: after erase the chip is all FF, so differential write skips FF target bytes",
    ),
    ("自动探测", "Auto Detect"),
    (
        "自动探测 {}: ID {}，候选 {} 个",
        "Auto detect {}: ID {}, {} candidate(s)",
    ),
    ("自动探测 {}: 未找到设备", "Auto Detect {}: no device found"),
    ("自动探测 {}: 跳过（{}）", "Auto Detect {}: skipped ({})"),
    ("自动探测 {}: 连接成功", "Auto Detect {}: connected"),
    (
        "自动探测: {} 个候选，保持未选择，请手动确认",
        "Auto detect: {} candidate(s); keeping unselected, confirm manually",
    ),
    (
        "自动探测: 依次尝试 CH341A WinUSB / libusb / WCH 与 XTW-5 并连接一次",
        "Auto detect: try CH341A WinUSB / libusb / WCH and XTW-5 once",
    ),
    (
        "自动探测: 唯一匹配，自动选择 {}",
        "Auto Detect: unique match, selected {}",
    ),
    (
        "自动探测: 扫描全部编程器接口（CH341A WinUSB / libusb / WCH、XTW-5、XTW100、Minpro-I、EZP2025、CH347、XTW-3）",
        "Auto Detect: scanning all programmer interfaces (CH341A WinUSB / libusb / WCH, XTW-5, XTW100, Minpro-I, EZP2025, CH347, XTW-3)",
    ),
    (
        "自动探测: 无匹配，保持未选择",
        "Auto detect: no match; keeping unselected",
    ),
    (
        "自动探测: 未找到可用实机设备，回退到 Mock 模拟器",
        "Auto detect: no physical device found; falling back to Mock simulator",
    ),
    ("自动探测完成", "Auto detection complete"),
    ("自动探测提示: {note}", "Auto Detect hint: {note}"),
    ("自动操作", "Auto Sequence"),
    ("自动操作完成", "Auto sequence complete"),
    (
        "自动操作完成后把序列号减 1 / 加 1；不改变写入值",
        "Decrement/increment the serial number after a successful auto run; does not change the value being written",
    ),
    ("自动操作已中止", "Auto sequence aborted"),
    (
        "自动操作开始: {sequence}，范围 0x{:X} - 0x{:X}",
        "Auto sequence start: {sequence}, range 0x{:X} - 0x{:X}",
    ),
    (
        "自动操作（顺序：ID 校验 → 擦除 → 查空 → 写入 → 校验）",
        "Auto sequence (ID check → Erase → Blank → Write → Verify)",
    ),
    ("自动检测", "Auto Detect"),
    ("自动烧录", "Auto Burn"),
    ("自动训练", "Auto Train"),
    (
        "自动训练未成功，已退出 Auto train 并恢复原 SPI 速率",
        "Auto Train failed; exited Auto Train and restored the previous SPI speed",
    ),
    ("自动选择", "Auto"),
    (
        "自动顺序：ID 校验 → 序列号 → 擦除 → 查空 → 写入 → 校验 → 熔丝/加密位",
        "Auto order: ID Check → Serial → Erase → Blank → Write → Verify → Fuse/Lock",
    ),
    ("自动（跟随芯片）", "Auto (follow chip)"),
    ("自动：{}", "Auto: {}"),
    (
        "自定义 Pattern 填充：范围 0x{:X}..0x{:X}，{} 字节循环图案",
        "Custom pattern fill: range 0x{:X}..0x{:X}, {} byte repeating pattern",
    ),
    (
        "芯片位于 XTW-5 通道 1（SPI2）",
        "Chip is on XTW-5 channel 1 (SPI2)",
    ),
    ("芯片信息", "Chip Info"),
    ("芯片名称", "Chip Name"),
    ("芯片型号", "Chip Model"),
    (
        "芯片容量为 0，无法测速",
        "Chip capacity is 0; cannot benchmark",
    ),
    (
        "芯片容量小于现有缓冲",
        "Chip Capacity Smaller Than Existing Buffers",
    ),
    ("芯片数据库加载失败", "Failed to load chip database"),
    (
        "芯片数据库缺少期望 ID",
        "Chip database is missing the expected ID",
    ),
    ("芯片检测", "Detect Chip"),
    (
        "芯片检测 {}: ID {}，候选 {} 个",
        "Chip detect {}: ID {}, {} candidate(s)",
    ),
    (
        "芯片检测: {} 个候选，保持未选择，请手动确认",
        "Chip detect: {} candidate(s); keeping unselected, confirm manually",
    ),
    (
        "芯片检测: 使用设备内置芯片检测并判断型号",
        "Chip detect: use the device's built-in detection and match the model",
    ),
    ("芯片检测: 唯一匹配", "Chip detection: unique match"),
    (
        "芯片检测: 唯一匹配，自动选择 {}",
        "Chip detection: unique match, selected {}",
    ),
    (
        "芯片检测: 无匹配，保持未选择",
        "Chip detection: no match; keeping unselected",
    ),
    (
        "芯片检测: 读取 JEDEC ID（0x9F）并判断型号",
        "Chip detect: read JEDEC ID (0x9F) and match the model",
    ),
    ("芯片检测失败", "Chip detection failed"),
    ("芯片检测提示: {note}", "Chip detection hint: {note}"),
    (
        "芯片状态寄存器读取异常（SR1=0xFF，芯片未响应或通道/供电异常）",
        "Abnormal chip status read (SR1=0xFF; chip not responding or channel/power fault)",
    ),
    ("芯片读取 {range_text}", "Chip read {range_text}"),
    (
        "若更新中断或设备未自动恢复，请重新插拔 XTW-3 后再次连接，并确认选择了正确的 .iap 固件包。",
        "If the update was interrupted or the device did not recover automatically, replug the XTW-3, reconnect, and make sure the correct .iap package was selected.",
    ),
    (
        "若设备停在 BOOT 模式（序列号 102000001E），可保持连接并再次点击“XTW固件更新”选择正确的 .iap 固件包恢复。",
        "If the device stays in BOOT mode (serial 102000001E), keep it connected and click XTW-5 Firmware Update again to select the correct .iap package for recovery.",
    ),
    ("范围", "Range"),
    ("范围或图案输入无效", "Invalid range or pattern value"),
    (
        "范围或填充值无效：范围为非空且不越界，填充字为 0000..FFFF 的 1-4 位十六进制。",
        "Invalid range or fill word: range must be at least 2 bytes and in bounds after alignment; word is 1-4 hex digits 0000..FFFF.",
    ),
    (
        "范围或填充值无效：范围为非空且不越界，填充字节为 00..FF 的单个十六进制值。",
        "Invalid range or fill byte: range must be non-empty and in bounds; the byte is a single hex value 00..FF.",
    ),
    (
        "范围或填充字无效：范围至少 2 字节且对齐后不越界，填充字为 0000..FFFF 的 1-4 位十六进制。",
        "Invalid range or fill word: range must be at least 2 bytes and in bounds after alignment; word is 1-4 hex digits 0000..FFFF.",
    ),
    (
        "范围或填充字节无效：范围为非空且不越界，填充字节为 00..FF 的单个十六进制值。",
        "Invalid range or fill byte: range must be non-empty and in bounds; fill byte must be one hex value 00..FF.",
    ),
    ("范围或字节输入无效", "Invalid range or byte value"),
    (
        "范围按 Microwire 字宽扩展；同一字内的其他字节会保留。",
        "Range is widened to Microwire word width; other bytes in the same word are preserved.",
    ),
    (
        "范围数值支持 0x 十六进制、十进制及 KiB / MiB 单位。",
        "Range values support 0x hex, decimal, KiB / MiB units.",
    ),
    ("范围无效", "Invalid range"),
    (
        "范围无效：范围为非空且不越界。",
        "Invalid range: range must be non-empty and in bounds.",
    ),
    (
        "范围未对齐到擦除单元：同一擦除单元内、范围外的数据也会被擦除。",
        "Range is not aligned to an erase unit: data within the same erase unit but outside the range will also be erased.",
    ),
    ("覆盖", "Overwrite"),
    ("覆盖粘贴到", "Paste overwrite at"),
    ("警告", "Warning"),
    ("设备", "Device"),
    ("设备信息: {}", "Device info: {}"),
    ("设备内容已擦除", "Device erased"),
    (
        "设备内容已擦除；写入缓冲保持不变；读出缓冲该范围已失效，可点击读取刷新",
        "Device erased; write buffer unchanged; read buffer invalidated for this range (click Read to refresh)",
    ),
    ("设备固件: {firmware}", "Device firmware: {firmware}"),
    ("设备在线 · {}", "Online · {}"),
    ("设备地址掩码", "Device address mask"),
    (
        "设备地址掩码: 0x{device_address_mask:02X}",
        "Device mask: 0x{device_address_mask:02X}",
    ),
    ("设备已就绪", "Device ready"),
    ("设备已断开", "Device disconnected"),
    (
        "设备离线 · 点击“自动探测”或选择接口/驱动和板型后点击“连接”",
        "Offline · Auto Detect or select interface/profile, then Connect",
    ),
    ("设置 SPI VCC 失败", "Failed to set SPI VCC"),
    ("设置SPI模式失败", "Failed to set SPI mode"),
    ("设置写入翻倍失败", "Failed to set write boost"),
    ("设置编程速度失败", "Failed to set programming speed"),
    ("设置读取翻倍失败", "Failed to set read boost"),
    ("该芯片不提供标准 ID", "This chip has no standard ID"),
    (
        "该芯片类型不提供标准 ID",
        "This chip family has no standard ID",
    ),
    ("详情回到底部", "Scroll details to bottom"),
    ("请先选择芯片", "Select a chip first"),
    (
        "请先选择芯片并准备好写入缓冲",
        "Select a chip and prepare the write buffer first",
    ),
    (
        "请至少选择 ID 校验/序列号/擦除/查空/写入/校验/熔丝加密 中的一项",
        "Select at least one of ID Check/Serial/Erase/Blank/Write/Verify/Fuse-Lock",
    ),
    (
        "请至少选择 ID 校验/擦除/查空/写入/校验 中的一项",
        "Select at least one of ID Check / Erase / Blank / Write / Verify",
    ),
    ("请选择芯片", "Select a chip"),
    ("读ID", "Read ID"),
    ("读写范围", "Range"),
    ("读出", "Read"),
    ("读出 → 写入", "Read → Write"),
    ("读出→写入", "Read→Write"),
    ("读出缓冲", "Read Buffer"),
    ("读出缓冲 · 只读", "Read Buffer · Read-only"),
    (
        "读出缓冲 · 只读（来自芯片）",
        "Read Buffer · Read-only (from chip)",
    ),
    (
        "读出缓冲为只读；请切换到写入缓冲或点击右侧写入缓冲列后再编辑",
        "Read buffer is read-only; switch to the write buffer or click the right write-buffer column to edit",
    ),
    (
        "读出缓冲在该范围已失效（芯片内容已变化）；如需再次差分写入请先重新读取",
        "Read buffer invalidated for this range (chip changed); read again before another differential write",
    ),
    (
        "读出缓冲已更新为芯片读取结果{crc_text}，写入缓冲保持不变",
        "Read buffer updated from chip {crc_text}; write buffer unchanged",
    ),
    ("读取", "Read"),
    (
        "读取 JEDEC ID（0x9F）并自动匹配芯片型号",
        "Read JEDEC ID (0x9F) and match the chip model",
    ),
    ("读取 ONFI", "Read ONFI"),
    ("读取 SFDP", "Read SFDP"),
    (
        "读取 XTW-3 固件文件 {} 失败: {err}",
        "Failed to read XTW-3 firmware file {}: {err}",
    ),
    (
        "读取: {}   写入: {}   擦除: {}",
        "Read: {}   Write: {}   Erase: {}",
    ),
    ("读取中", "Reading"),
    ("读取剪贴板文本失败", "Failed to read clipboard text"),
    ("读取加密位", "Read Lock"),
    ("读取加密位失败", "Read lock failed"),
    ("读取加密位完成", "Read lock complete"),
    (
        "读取固件包 {} 失败: {err}",
        "Failed to read firmware package {}: {err}",
    ),
    ("读取备份中", "Reading backup"),
    ("读取失败", "Read failed"),
    ("读取安全寄存器", "Read Security Register"),
    (
        "读取安全寄存器 {number}",
        "Reading Security Register {number}",
    ),
    ("读取安全寄存器 {}", "Read Security Register {}"),
    ("读取安全寄存器失败", "Security register read failed"),
    ("读取完成", "Read complete"),
    ("读取源芯片", "Read source chip"),
    ("读取熔丝", "Read Fuse"),
    ("读取熔丝失败", "Read fuse failed"),
    ("读取熔丝完成", "Read fuse complete"),
    ("读取目标芯片基线", "Read destination baseline"),
    ("读取缓冲", "Read buffer"),
    ("读取翻倍", "Read Boost"),
    ("读取芯片 ID", "Read Chip ID"),
    ("读取芯片 ID 失败", "Read chip ID failed"),
    ("读取芯片 ID 完成", "Read chip ID complete"),
    ("读取芯片 ID…", "Reading chip ID…"),
    ("读取芯片ID", "Read Chip ID"),
    ("读取速率", "Read rate"),
    ("读回 ID: {actual_text}", "Readback ID: {actual_text}"),
    ("起始", "Start"),
    ("起点", "Start"),
    ("起点 / 终点 ⇄", "Start / End ⇄"),
    ("起点格式无效", "Invalid start format"),
    ("超时", "timeout"),
    ("跳空", "Skip Blank"),
    ("跳空+差分写入", "Skip Blank + Differential Write"),
    (
        "跳空+差分：不会自动查空，直接按写入缓冲执行跳空写入；请先确认芯片为空（可先执行查空/擦除），否则请关闭跳空以使用差分 RMW",
        "Skip Blank + Differential: no automatic blank check; performing Skip Blank from the write buffer. Confirm the chip is blank (Blank/Erase), or turn Skip Blank off to use differential RMW",
    ),
    ("跳空写入", "Skip Blank Write"),
    (
        "跳空写入完成；写入缓冲目标范围全为 0xFF，未修改芯片",
        "Skip-blank write complete; write buffer range is all 0xFF, chip not modified",
    ),
    (
        "跳空写入完成；芯片已修改，读出缓冲在该范围的基线已失效；如需再次差分写入请先重新读取",
        "Skip-blank write complete; chip modified and read baseline invalidated; read again before another differential write",
    ),
    (
        "跳空写入：从写入缓冲判定并跳过全 FF 页，直接写入其余页（不读改写）。与差分写入同时勾选时不会自动查空，仍按跳空写入执行并在日志提示；请先自行确认芯片为空（查空/擦除），否则请关闭跳空以使用差分 RMW。",
        "Skip-blank write: skip all-FF pages from the write buffer and program the rest directly (no RMW). When combined with Differential, no blank check runs automatically; confirm the chip is blank first (Blank/Erase) or turn Skip Blank off for differential RMW.",
    ),
    (
        "跳空写入：目标范围内容全为 0xFF，跳过 {} 个空白页（{}），未编程",
        "Skip-blank write: target range is all 0xFF; skipped {} blank page(s) ({}), nothing programmed",
    ),
    (
        "跳空写入：跳过 {} 个全 FF 页（{}），直接编程 {} 页（{}）",
        "Skip-blank write: skipped {} all-FF page(s) ({}), programmed {} page(s) directly ({})",
    ),
    ("跳空擦除", "Skip Blank Erase"),
    (
        "跳空擦除完成；目标范围均为空白，未修改芯片",
        "Skip-blank erase complete; target range is all blank, chip not modified",
    ),
    (
        "跳空擦除完成；芯片已修改，写入缓冲保持不变；读出缓冲该范围已失效，可点击读取刷新",
        "Skip-blank erase complete; chip modified, write buffer unchanged, read-buffer range invalidated (click Read to refresh)",
    ),
    (
        "跳空擦除跳过: {} 个擦除单元（{}）",
        "Skip-blank erase skipped: {} erase unit(s) ({})",
    ),
    (
        "跳空数据: 写入缓冲全 0xFF 字节 {}，非 0xFF 字节 {}",
        "Skip-blank data: all-FF bytes {}, non-FF bytes {}",
    ),
    ("跳空跳过: {} 页（{}）", "Skip Blank skipped: {} pages ({})"),
    ("跳转失败", "Jump failed"),
    ("跳转视图", "Jump"),
    ("跳过", "Skipped"),
    ("还没有可保存的备份", "No backup available to save yet"),
    ("连接", "Connect"),
    (
        "连接后自动探测: 使用设备内置芯片检测",
        "On-connect auto detect: use device built-in chip detection",
    ),
    (
        "连接后自动探测: 芯片数据库未加载，保持未选择",
        "On-connect auto detect: chip database not loaded; keeping unselected",
    ),
    (
        "连接后自动探测: 读取 0x9F（SPI NOR/NAND）",
        "On-connect auto detect: read 0x9F (SPI NOR/NAND)",
    ),
    (
        "连接后自动探测失败（设备保持连接）: {err}",
        "On-connect auto detect failed (device remains connected): {err}",
    ),
    ("连接编程器失败", "Programmer connect failed"),
    (
        "选区 0x{start:X}..0x{end:X} · {len} 字节{scope}{crc_text}{pending_text}",
        "Selection 0x{start:X}..0x{end:X} · {len} bytes{scope}{crc_text}{pending_text}",
    ),
    (
        "选区位于缓冲区末尾，没有可写入空间",
        "Selection is at the end of the buffer; no space to write",
    ),
    (
        "选区读取结果全为 0xFF（全空）",
        "Selected range is all 0xFF (blank)",
    ),
    (
        "选择 Mode 3（CPOL=1, CPHA=1）后，CH347T 实测可能破坏写入：当写命令或页编程的最后一个 MOSI 字节最低位为 1 时，写入可能被丢弃或出错，导致擦除状态异常、查空失败或校验不通过。\n\n大多数 SPI NOR 芯片同时支持 Mode 0 和 Mode 3；请优先使用默认的 Mode 0。仅在确认目标芯片或接线需要使用 Mode 3 且已备份数据时继续。\n\n点击“接受风险并继续”将立即把当前 CH347 切换为 Mode 3；点击“取消”保持原 SPI 模式。",
        "Mode 3 (CPOL=1, CPHA=1) can corrupt writes on CH347T: when the last MOSI byte of a write command or page program has LSB=1, the write may be dropped or corrupted, causing abnormal erase status, failed blank checks, or failed verification.\n\nMost SPI NOR chips support both Mode 0 and Mode 3; prefer the default Mode 0. Continue only when the target chip or wiring requires Mode 3 and you have backed up the data.\n\nClick 'Accept Risk and Continue' to immediately switch the current CH347 to Mode 3; click 'Cancel' to keep the previous SPI mode.",
    ),
    (
        "选择 XTW-3 固件更新包 (.iap)",
        "Select XTW-3 firmware package (.iap)",
    ),
    (
        "选择 XTW-5 固件更新包 (.iap)",
        "Select XTW-5 firmware package (.iap)",
    ),
    ("选择备份输出文件夹", "Choose backup folder"),
    (
        "选择文件并从“地址”偏移处加载到写入缓冲；支持 BIN/HEX/IHEX/EEP/CAP/SREC/S19/S28/S37/MOT",
        "Choose a file and load it into the write buffer at the Address offset; supports BIN/HEX/IHEX/EEP/CAP/SREC/S19/S28/S37/MOT",
    ),
    (
        "选择缓冲来源、范围和保存方式；默认范围与当前缓冲区选区一致。",
        "Choose buffer source, range and save mode; range defaults to the current buffer selection.",
    ),
    ("选择芯片失败", "Chip selection failed"),
    ("选择芯片（显示 {} / 共 {}）", "Select chip ({} / {})"),
    ("通过", "passed"),
    (
        "通过 0x39 配置覆盖 XTW-5 SPI VCC 电压代码（自动 = 跟随芯片元数据）",
        "Override XTW-5 SPI VCC via 0x39 config (Auto = follow chip metadata)",
    ),
    (
        "通过 EZP2025 0x01 命令读取芯片原始 ID",
        "Read the raw chip ID with EZP2025 command 0x01",
    ),
    ("通道", "Channel"),
    ("通道 0 (SPI1)", "Ch 0 (SPI1)"),
    ("通道 1 (SPI2)", "Ch 1 (SPI2)"),
    ("通道未检测", "Channels not checked"),
    ("速率", "Rate"),
    ("量产复制", "Copy"),
    (
        "量产复制: 目标芯片与源芯片内容完全一致，未执行擦除或编程",
        "Production copy: destination already matches source; no erase or program performed",
    ),
    (
        "量产复制仅支持带显式 SPI 通道选择的 XTW-5 后端（SPI1/SPI2）",
        "Production copy requires an XTW-5 backend with explicit SPI channel selection (SPI1/SPI2)",
    ),
    ("量产复制后{error}", "Production copy: {error}"),
    (
        "量产复制完成但恢复原 SPI 通道选择失败: {err}",
        "Production copy completed, but restoring the previous SPI channel failed: {err}",
    ),
    (
        "量产复制开始: {} [{}] → {} [{}]，整片 0x0 - 0x{:X}（{} 字节），目标使用基线差分 RMW",
        "Production copy start: {} [{}] → {} [{}], whole chip 0x0 - 0x{:X} ({} bytes), destination uses baseline differential RMW",
    ),
    ("量产复制方向", "Copy Direction"),
    (
        "量产复制方向已切换为: {text}",
        "Production copy direction switched to: {text}",
    ),
    (
        "量产复制源通道与目标通道不能相同",
        "Production copy source and destination channels must differ",
    ),
    (
        "量产复制要求 XTW-5 两个通道均检测到芯片（当前 0x31 标志: 通道0={}，通道1={}）",
        "Production copy requires chips on both XTW-5 channels (0x31 flags: ch0={}, ch1={})",
    ),
    (
        "量产复制要求源芯片与目标芯片容量一致：源 {}（{}），目标 {}（{}）",
        "Production copy requires matching capacities: source {} ({}), destination {} ({})",
    ),
    (
        "量产复制读取源芯片返回 {} 字节，期望 {} 字节",
        "Production copy read {} bytes from source, expected {} bytes",
    ),
    (
        "量产复制读取目标芯片返回 {} 字节，期望 {} 字节",
        "Production copy read {} bytes from destination, expected {} bytes",
    ),
    (
        "量产复制通道无效: 源 {source_channel}，目标 {destination_channel}（仅支持 0/1）",
        "Invalid production copy channels: source {source_channel}, destination {destination_channel} (0/1 only)",
    ),
    ("量产片内复制", "Production Copy"),
    ("量产（片内复制）", "Production Copy"),
    (
        "量产（片内复制）: {} [{}] → {} [{}]，整片 0x0 - 0x{:X}（{} 字节），目标采用基线差分 RMW{}",
        "Production copy: {} [{}] → {} [{}], whole chip 0x0 - 0x{:X} ({} bytes), destination uses baseline differential RMW{}",
    ),
    (
        "量产（片内复制）: {} → {}，整片 {}（目标 RMW 差分写入并校验）",
        "Production copy: {} → {}, whole chip {} (destination differential RMW and verify)",
    ),
    (
        "量产（片内复制）方向：点击切换 SPI1→SPI2 / SPI2→SPI1",
        "Production copy direction: click to toggle SPI1→SPI2 / SPI2→SPI1",
    ),
    (
        "量产（片内复制）目前仅支持 SPI NOR 芯片",
        "Production copy currently supports SPI NOR chips only",
    ),
    (
        "量产（片内复制）：按方向按钮所示的 SPI 通道方向整片复制（目标 RMW 差分写入并校验）",
        "Production copy: copy the whole chip in the shown SPI direction (destination uses differential RMW and verify)",
    ),
    ("锁定剪贴板内存失败", "Failed to lock clipboard memory"),
    ("错误", "error"),
    ("错误: {message}", "Error: {message}"),
    ("长度", "Length"),
    ("长度不能为 0", "Length cannot be 0"),
    ("随机（非 FF）", "Random (non-FF)"),
    (
        "需要物理连接 3.3V-1.8V LDO转接器！如果未安装或不知道这是什么，请选择“取消”！！！",
        "A physical 3.3 V-to-1.8 V LDO adapter must be connected! If it is not installed or you do not know what this is, choose Cancel!",
    ),
    ("页", "page"),
    ("页大小", "Page size"),
    ("页大小: {page_size} B", "Page size: {page_size} B"),
    (
        "页大小: {page_size} B + {oob_size} B OOB",
        "Page size: {page_size} B + {oob_size} B OOB",
    ),
    ("页大小: {} B", "Page size: {} B"),
    ("预览计划", "Preview"),
    ("预计时间", "ETA"),
    ("驱动未就绪", "Driver not ready"),
    ("高地址映射", "High address mapping"),
    (
        "高地址映射: {high_address:?}",
        "High addr map: {high_address:?}",
    ),
    ("默认 FF", "Default FF"),
    (
        "（剪贴板 {} 字节，超出末尾部分已截断）",
        " (clipboard {} bytes; trailing overflow truncated)",
    ),
    ("（已通过 0x39 下发）", " (sent via 0x39)"),
    (
        "（选择芯片后首次配置时生效）",
        " (applied on first configuration after selecting a chip)",
    ),
    ("（错误码 {code}）", " (error code {code})"),
];

const TEMPLATES: &[(&str, &str)] = &[
    (
        "CH347 可选 SPI 速率最高 30 MHz；{} 只能通过读取翻倍/写入翻倍启用",
        "CH347 selectable SPI speed is capped at 30 MHz; {} is only available through Read Boost/Write Boost",
    ),
    ("CH347 写入 SPI 翻倍: {}", "CH347 write SPI boost: {}"),
    ("CH347 读取 SPI 翻倍: {}", "CH347 read SPI boost: {}"),
    (
        "已选择 CH347 写入翻倍{}，连接后应用",
        "Selected CH347 Write Boost{}; it will be applied on connect",
    ),
    (
        "已选择 CH347 读取翻倍{}，连接后应用",
        "Selected CH347 Read Boost{}; it will be applied on connect",
    ),
    ("60 MHz（{} + 读取翻倍）", "60 MHz ({} + Read Boost)"),
    ("{} + 读取翻倍（60 MHz）", "{} + Read Boost (60 MHz)"),
    (
        "最高稳定配置: {} + 读取翻倍（60 MHz）（已自动选择）",
        "Highest stable configuration: {} + Read Boost (60 MHz) (auto-selected)",
    ),
    (
        "SPI 训练 60 MHz（30 MHz + 读取翻倍）: 通过（{matched_reads}/{total_reads} 次读回一致）",
        "SPI training 60 MHz (30 MHz + Read Boost): passed ({matched_reads}/{total_reads} matching reads)",
    ),
    (
        "SPI 训练 60 MHz（30 MHz + 读取翻倍）: 失败（{error}），使用 30 MHz 基础挡位",
        "SPI training 60 MHz (30 MHz + Read Boost): failed ({error}); using 30 MHz baseline",
    ),
    (
        "第 {total_reads} 次 60 MHz 读回与 30 MHz 基础读取不一致（偏移 0x{:X}）",
        "60 MHz read attempt {total_reads} differs from the 30 MHz baseline read (offset 0x{:X})",
    ),
    (
        "读取 30 MHz 基础校验范围失败: {err}",
        "Failed to read 30 MHz baseline verification range: {err}",
    ),
    (
        "第 {total_reads} 次 60 MHz 读回与 {} 基准不一致（参考段 0x{:X}）",
        "60 MHz read attempt {total_reads} does not match the {} baseline (reference block 0x{:X})",
    ),
    (
        "第 {total_reads} 次 60 MHz 读取失败: {err}",
        "60 MHz read attempt {total_reads} failed: {err}",
    ),
    (
        "{action_line}\n\nCH347T 在 60 MHz 读取时可能偶发 0→1 采样误码（实测 30 MHz 读取稳定，60 MHz 写入可用）。主机会在读取阶段使用 60 MHz，但不具备 XTW-5 的 1-bit 对齐补偿，是否接受风险？\n\n建议先运行自动训练验证 30 MHz + 读取翻倍阶段；若训练失败请保持 30 MHz 基础速率。",
        "{action_line}\n\nCH347T 60 MHz reads can show sporadic 0->1 sampling errors (30 MHz reads are stable and 60 MHz writes worked in testing). The host will use 60 MHz during reads and has no XTW-5 1-bit alignment compensation. Accept the risk?\n\nRun Auto Train to validate the 30 MHz + Read Boost stage first; if training fails, keep the 30 MHz base speed.",
    ),
    (
        "已按默认 FF 填充 {} 字节熔丝数据",
        "Filled {} fuse bytes with default FF",
    ),
    (
        "将把 0x{:X}..0x{:X}（{} 字节）按 16 位小端重复填充为 0x{value:04X}（每字 {:02X} {:02X}）",
        "Will fill 0x{:X}..0x{:X} ({} bytes) with repeating 16-bit little-endian 0x{value:04X} (bytes {:02X} {:02X})",
    ),
    (
        "将把 0x{:X}..0x{:X}（{} 字节）填充为随机非 0xFF 字节",
        "Will fill 0x{:X}..0x{:X} ({} bytes) with random non-0xFF bytes",
    ),
    ("批量烧录已停止: {}", "Batch burn stopped: {}"),
    (
        "批量烧录: 开始执行自动序列（{}）",
        "Batch burn: starting auto sequence ({})",
    ),
    ("序列号设置无效: {}", "Invalid serial settings: {}"),
    (
        "EZP2025 编程速度已应用: {label}（索引 {index}）",
        "EZP2025 programming speed applied: {label} (index {index})",
    ),
    ("索引 {index} 超出 0..7", "Index {index} is outside 0..7"),
    (
        "已选择 EZP2025 编程速度索引 {index}，连接后应用",
        "EZP2025 programming speed index {index} selected; it will apply after connecting",
    ),
    (
        "已填充写入缓冲：0x{:X}..0x{:X}，{} 字节，{}",
        "Write buffer filled: 0x{:X}..0x{:X}, {} bytes, {}",
    ),
    ("填充值 0x{value:02X}", "fill byte 0x{value:02X}"),
    (
        "字填充值 0x{value:04X}（小端）",
        "fill word 0x{value:04X} (little-endian)",
    ),
    ("随机非 0xFF 填充", "random non-0xFF fill"),
    ("字填充 0x{value:04X}", "Word fill 0x{value:04X}"),
    (
        "{} SPI 模式已设置为 {}（CPOL={}, CPHA={}）: 成功",
        "{} SPI mode set to {} (CPOL={}, CPHA={}): success",
    ),
    (
        "已选择 CH347 SPI 模式 {}，连接后应用",
        "Selected CH347 SPI mode {}; it will be applied on connect",
    ),
    (
        "正在切换 CH347 SPI 模式: {}",
        "Switching CH347 SPI mode: {}",
    ),
    ("随机填充", "Random fill"),
    (
        "序列号地址 0x{:X}..0x{:X} 超出芯片容量 0x{:X}",
        "Serial address 0x{:X}..0x{:X} exceeds chip capacity 0x{:X}",
    ),
    ("序列号地址溢出", "Serial address overflow"),
    (
        "序列号地址超出写入缓冲范围",
        "Serial address exceeds write buffer range",
    ),
    (
        "序列号已写入写入缓冲：地址 0x{:X}，值 {} (0x{:08X})，低位在前",
        "Serial written to write buffer: address 0x{:X}, value {} (0x{:08X}), little-endian",
    ),
    (
        "读取芯片 ID 完成: {} (ID = {})",
        "Read chip ID complete: {} (ID = {})",
    ),
    ("读取芯片 ID 失败: {}", "Read chip ID failed: {}"),
    ("读取熔丝完成: {}", "Read fuse complete: {}"),
    ("读取加密位完成: {}", "Read lock complete: {}"),
    ("读取熔丝失败: {}", "Read fuse failed: {}"),
    ("读取加密位失败: {}", "Read lock failed: {}"),
    ("写入序列号失败: {}", "Write serial failed: {}"),
    ("写入熔丝失败: {}", "Write fuse failed: {}"),
    ("写入加密位失败: {}", "Write lock failed: {}"),
    ("写入熔丝/加密位失败: {}", "Write fuse/lock failed: {}"),
    ("操作: {}", "Operation: {}"),
    ("数据: {}", "Data: {}"),
    ("错误: {}", "Error: {}"),
    ("类型: {}", "Type: {}"),
    ("结果: {}", "Result: {}"),
    ("长度: {} 字节", "Length: {} bytes"),
    ("地址: 0x{:X}", "Address: 0x{:X}"),
    ("熔丝数据: {}（{} 字节）", "Fuse data: {} ({} bytes)"),
    ("加密位数据: {}（{} 字节）", "Lock data: {} ({} bytes)"),
    ("熔丝 {}", "Fuse {}"),
    ("加密位 {}", "Lock {}"),
    ("序列号: {}", "Serial: {}"),
    (
        "目标芯片 {} 的容量 {} (0x{:X}) 小于当前读取/写入缓冲区 {} (0x{:X})。\n\n请选择：\n· 保留前半部分：保留缓冲区前 {} 字节，截去超出新容量的部分。\n· 清空双缓冲：将读取与写入缓冲全部重置为 0xFF。",
        "Target chip {} capacity {} (0x{:X}) is smaller than the current read/write buffers {} (0x{:X}).\n\nChoose:\n· Keep first part: keep the first {} bytes of the buffers and drop the bytes beyond the new capacity.\n· Clear both buffers: reset both read and write buffers to 0xFF.",
    ),
    (
        "芯片容量相同（{}），已保留读取/写入缓冲",
        "Same chip capacity ({}); read/write buffers kept",
    ),
    (
        "芯片容量增大: {} → {}，已在读取/写入缓冲末尾补 0xFF",
        "Chip capacity increased: {} → {}; read/write buffers padded with 0xFF at the end",
    ),
    (
        "芯片容量缩小: {} → {}，空缓冲区已按新容量重置",
        "Chip capacity decreased: {} → {}; empty buffers reset to the new capacity",
    ),
    (
        "芯片容量缩小: {} → {}，等待选择保留前半部分或清空双缓冲",
        "Chip capacity decreased: {} → {}; waiting for Keep First Part or Clear Both Buffers",
    ),
    (
        "已按 {} 容量 {} 保留读取/写入缓冲的前半部分（原 {}）",
        "Kept the first part of the read/write buffers for {} capacity {} (was {})",
    ),
    (
        "已按 {} 容量 {} 清空读取/写入双缓冲（原 {}）",
        "Cleared both read/write buffers for {} capacity {} (was {})",
    ),
    (
        "当前 XTW-5 固件不支持按扇区/块擦除（需要带 .8S/.8R/.8C/.8K/.8P 标记的 v15+ 固件），只能整片擦除 0x0..0x{:X}",
        "Current XTW-5 firmware does not support sector/block erase (requires v15+ firmware marked .8S/.8R/.8C/.8K/.8P); only full-chip erase 0x0..0x{:X} is available",
    ),
    (
        "SPI 训练 36 MHz（18 MHz + 读取翻倍）: 跳过（当前为 XTW-5 {}，SPI2 固定最高 18 MHz，读取翻倍仅作用于通道 0/SPI1）",
        "SPI training 36 MHz (18 MHz + Read Boost): skipped (current XTW-5 {}; SPI2 is limited to 18 MHz, Read Boost applies only to channel 0/SPI1)",
    ),
    (
        "量产复制要求 XTW-5 两个通道均检测到芯片（当前 0x31 标志: 通道0={}，通道1={}）",
        "Production copy requires chips on both XTW-5 channels (0x31 flags: ch0={}, ch1={})",
    ),
    (
        "快速查空失败：MCU 内部检测到非 0xFF 数据（首个非空地址 0x{address:X}）；未执行 USB 慢速读出，如需定位具体字节请使用“读出”手动检查",
        "Fast blank check failed: MCU detected non-0xFF data (first at 0x{address:X}); no slow USB readback was performed—use Read to inspect bytes manually",
    ),
    (
        "双列同步 · 左=读出缓冲(只读) / 右=写入缓冲(可编辑) · {} · {} · 读 CRC32=0x{:08X} · 写 CRC32=0x{:08X} · 主区差异 {} B/{} 段(橙读/绿写) · 行 0x{:X}..0x{:X}/0x{:X}",
        "Dual sync · Left=Read(RO) / Right=Write(RW) · {} · {} · Read CRC32=0x{:08X} · Write CRC32=0x{:08X} · Main diff {} B/{} runs(orange read/green write) · Row 0x{:X}..0x{:X}/0x{:X}",
    ),
    (
        "SPI 训练 36 MHz（18 MHz + 读取翻倍）: 失败（{error}），使用 18 MHz 基础挡位",
        "SPI training 36 MHz (18 MHz + Read Boost): failed ({error}); using 18 MHz baseline",
    ),
    (
        "SPI 训练 36 MHz（18 MHz + 读取翻倍）: 通过（{matched_reads}/{total_reads} 次读回一致，主机补偿有效）",
        "SPI training 36 MHz (18 MHz + Read Boost): passed ({matched_reads}/{total_reads} matching reads, host compensation effective)",
    ),
    (
        ".iap 包中的 iap.bin 范围越界（偏移 0x{offset:X}，长度 0x{len:X}）",
        "iap.bin range out of bounds in .iap package (offset 0x{offset:X}, length 0x{len:X})",
    ),
    (
        "固件更新文件必须使用 .iap 扩展名: {}",
        "Firmware update file must use the .iap extension: {}",
    ),
    (
        "XTW-5 擦除命令只支持整片擦除（请将范围设为 0x0..0x{:X}）",
        "XTW-5 erase command only supports full-chip erase (set range to 0x0..0x{:X})",
    ),
    (
        "XTW-5 sector erase failed at 0x{addr:X}: 芯片状态寄存器读取异常（SR1=0xFF，芯片未响应或通道/供电异常，状态 0x05）",
        "XTW-5 sector erase failed at 0x{addr:X}: abnormal chip status read (SR1=0xFF; chip not responding or channel/power fault, status 0x05)",
    ),
    (
        "XTW-5 sector erase failed at 0x{addr:X}: 擦除前芯片仍处于忙状态（状态 0x03）",
        "XTW-5 sector erase failed at 0x{addr:X}: chip was still busy before erase (status 0x03)",
    ),
    (
        "XTW-5 sector erase failed at 0x{addr:X}: 固件拒绝了擦除请求（状态 0x04）",
        "XTW-5 sector erase failed at 0x{addr:X}: firmware rejected the erase request (status 0x04)",
    ),
    (
        "XTW-5 sector erase failed at 0x{addr:X}: 等待擦除完成超时（状态 0x02）",
        "XTW-5 sector erase failed at 0x{addr:X}: timed out waiting for erase completion (status 0x02)",
    ),
    (
        "XTW-5 准备原始 SPI 命令缓冲区失败（响应类型 0x{:02X}，{} 字节）",
        "XTW-5 failed to prepare raw SPI command buffer (response type 0x{:02X}, {} bytes)",
    ),
    (
        "无法枚举 WCH CH341 设备接口（Win32 错误 {}）。请安装 WCH CH341 驱动（CH341PAR/WDM，64 位系统为 CH341W64.SYS）。",
        "Failed to enumerate WCH CH341 device interface (Win32 error {}). Install the WCH CH341 driver (CH341PAR/WDM; CH341W64.SYS on 64-bit Windows).",
    ),
    (
        "快速图案检查失败：MCU 内部检测到首个不匹配地址 0x{address:X}（期望 {}）；未执行 USB 慢速读出，如需定位具体字节请使用“读出”手动检查",
        "Fast pattern check failed: MCU found first mismatch at 0x{address:X} (expected {}); no slow USB readback was performed—use Read to inspect bytes manually",
    ),
    (
        "慢速校验通过: 读出缓冲与写入缓冲一致（CRC32=0x{rc:08X}）",
        "Slow verify passed: read and write buffers match (CRC32=0x{rc:08X})",
    ),
    (
        "打开 WCH CH341 设备失败（Win32 错误 {}）。请确认已安装 WCH CH341 驱动且设备未被其他程序占用。",
        "Failed to open WCH CH341 device (Win32 error {}). Confirm the WCH CH341 driver is installed and the device is not in use.",
    ),
    (
        "快速校验通过：MCU 内部读取并计算 CRC32=0x{actual_crc:08X}（无 USB 数据回传）",
        "Fast verify passed: MCU read and computed CRC32=0x{actual_crc:08X} internally (no USB data returned)",
    ),
    (
        "快速校验通过：MCU 内部读取并计算 CRC32=0x{chip_crc:08X}（无 USB 数据回传）",
        "Fast verify passed: MCU read and computed CRC32=0x{chip_crc:08X} internally (no USB data returned)",
    ),
    (
        "未找到 libusb0.dll（Win32 错误 {code}）。请安装 libusb-win32 驱动（libusb0.sys，驱动通常把 64 位 libusb0.dll 安装到 System32），或把 64 位 libusb0.dll 放到程序目录/PATH 中。",
        "libusb0.dll not found (Win32 error {code}). Install the libusb-win32 driver (libusb0.sys; 64-bit libusb0.dll is usually installed to System32) or place 64-bit libusb0.dll in the program directory or PATH.",
    ),
    (
        "将通过 XTW-5 BOOT 模式刷写固件包：\n\n{}\n\n刷写期间请勿断电或拔出 USB；完成后设备会自动重启并重新连接。\n若刷写中断或设备停留在 BOOT 模式，可再次点击“XTW固件更新”选择官方 .iap 固件包恢复。",
        "The XTW-5 BOOT flow will flash the firmware package:\n\n{}\n\nDo not cut power or unplug USB during flashing; the device will reboot and reconnect automatically.\nIf flashing is interrupted or the device stays in BOOT mode, click XTW-5 Firmware Update again and select an official .iap package to recover.",
    ),
    (
        "将通过 XTW-3 BOOT 模式刷写固件包：\n\n{}\n\n刷写期间请勿断电或拔出 USB；否则烧录器可能无法恢复。完成后设备会自动重启并重新连接。\n只有点击“开始刷写”才会进入 BOOT 模式并写入；点击“取消”不会发送任何命令或写入设备。",
        "The XTW-3 BOOT flow will flash the firmware package:\n\n{}\n\nDo not cut power or unplug USB during flashing; the programmer may become unrecoverable. The device will reboot and reconnect automatically when finished.\nOnly clicking Flash enters BOOT mode and writes; clicking Cancel sends no command and writes nothing.",
    ),
    ("XTW-3 固件更新: {}", "XTW-3 firmware update: {}"),
    (
        "XTW-3 固件更新失败: {message}",
        "XTW-3 firmware update failed: {message}",
    ),
    (
        "XTW-3 固件更新成功，设备已重启：{}",
        "XTW-3 firmware update succeeded; device rebooted: {}",
    ),
    (
        "读取 XTW-3 固件文件 {} 失败: {err}",
        "Failed to read XTW-3 firmware file {}: {err}",
    ),
    (
        "XTW-5 未响应 SPI 速率命令 0x3A（{}）；当前固件可能不支持 SPI 调速",
        "XTW-5 did not respond to SPI speed command 0x3A ({}); current firmware may not support SPI speed control",
    ),
    (
        "XTW-5 未进入 BOOT 模式（固件响应 {boot_firmware:?}）",
        "XTW-5 did not enter BOOT mode (firmware response {boot_firmware:?})",
    ),
    (
        "量产复制完成但恢复原 SPI 通道选择失败: {err}",
        "Production copy completed, but restoring the previous SPI channel failed: {err}",
    ),
    (
        "正在设置 XTW-5 SPI VCC 覆盖: {}",
        "Setting XTW-5 SPI VCC override: {}",
    ),
    (
        "快速校验 CRC32 不一致（写入缓冲 0x{expected_crc:08X}，芯片 0x{actual_crc:08X}）；校验失败，不执行 USB 慢速回退。请检查连接/接触并重刷，或使用“读出”进行手动慢速校验",
        "Fast verify CRC32 mismatch (write buffer 0x{expected_crc:08X}, chip 0x{actual_crc:08X}); verify failed without slow USB fallback. Check connection/contact and reprogram, or use Read for manual slow verification",
    ),
    (
        "快速校验 CRC32 不一致（写入缓冲 0x{write_crc:08X}，芯片 0x{chip_crc:08X}）；校验失败，不执行 USB 慢速回退。请检查连接/接触并重刷，或使用“读出”进行手动慢速校验",
        "Fast verify CRC32 mismatch (write buffer 0x{write_crc:08X}, chip 0x{chip_crc:08X}); verify failed without slow USB fallback. Check connection/contact and reprogram, or use Read for manual slow verification",
    ),
    (
        "跳空写入：目标范围内容全为 0xFF，跳过 {} 个空白页（{}），未编程",
        "Skip-blank write: target range is all 0xFF; skipped {} blank page(s) ({}), nothing programmed",
    ),
    (
        "跳空擦除：目标范围已经全为 0xFF，跳过 {} 个空白擦除单元（{}），未执行擦除",
        "Skip-blank erase: target range is all 0xFF; skipped {} blank erase unit(s) ({}), nothing erased",
    ),
    (
        "跳空擦除：读取后跳过 {} 个空白擦除单元（{}），擦除 {} 个非空擦除单元（{}）",
        "Skip-blank erase: skipped {} blank erase unit(s) ({}) after reading; erased {} non-blank erase unit(s) ({})",
    ),
    (
        "跳空擦除跳过: {} 个擦除单元（{}）",
        "Skip-blank erase skipped: {} erase unit(s) ({})",
    ),
    (
        "跳空擦除：读取后检测到 {} 个非空擦除单元（{}），当前编程器不支持按擦除单元局部擦除，将执行原范围擦除",
        "Skip-blank erase: detected {} non-blank erase unit(s) ({}) after reading; this programmer does not support per-unit erase, so the original range erase will run",
    ),
    (
        "已选择 XTW-5 SPI VCC 覆盖: {}，连接后应用",
        "Selected XTW-5 SPI VCC override: {}; it will be applied on connect",
    ),
    (
        "XTW-5 固件更新成功，设备已重启：固件 {firmware}",
        "XTW-5 firmware update succeeded; device rebooted: firmware {firmware}",
    ),
    (
        "WCH CH341 驱动 IOCTL 0x{WCH_IOCTL:08X} 失败（Win32 错误 {err}）",
        "WCH CH341 driver IOCTL 0x{WCH_IOCTL:08X} failed (Win32 error {err})",
    ),
    (
        "慢速校验失败: 读出缓冲 CRC32=0x{rc:08X}，写入缓冲 CRC32=0x{wc:08X}",
        "Slow verify failed: read buffer CRC32=0x{rc:08X}, write buffer CRC32=0x{wc:08X}",
    ),
    (
        "量产复制要求源芯片与目标芯片容量一致：源 {}（{}），目标 {}（{}）",
        "Production copy requires matching capacities: source {} ({}), destination {} ({})",
    ),
    (
        "libusb0 IN 包长度不匹配：期望 {expected}，实际 {actual}",
        "libusb0 IN packet length mismatch: expected {expected}, got {actual}",
    ),
    (
        "快速图案检查通过：MCU 内部检测全为 {}（无 USB 数据回传）",
        "Fast pattern check passed: MCU detected all {} (no USB data returned)",
    ),
    (
        "跳空数据: 写入缓冲全 0xFF 字节 {}，非 0xFF 字节 {}",
        "Skip-blank data: all-FF bytes {}, non-FF bytes {}",
    ),
    (
        "XTW-5 固件校验失败（响应类型 0x{:02X}）",
        "XTW-5 firmware verification failed (response type 0x{:02X})",
    ),
    (
        "提示: 当前 XTW-5 活动通道为 {}，SPI2 固定最高 18 MHz，读取翻倍/写入翻倍仅对通道 0（SPI1）有效，已禁用翻倍选项",
        "Note: active XTW-5 channel is {}; SPI2 is limited to 18 MHz and boost is only available on channel 0 (SPI1); boost options disabled",
    ),
    (
        "libusb0.dll 缺少导出函数 {}；请安装/更新 libusb-win32 驱动（libusb0.sys）",
        "libusb0.dll is missing export function {}; install/update the libusb-win32 driver (libusb0.sys)",
    ),
    (
        "SPI 自动训练完成: 最高稳定速率 {}，已自动选择",
        "SPI Auto Train complete: highest stable speed {}, selected automatically",
    ),
    (
        "libusb0 批量传输失败（错误码 {code}）",
        "libusb0 bulk transfer failed (error code {code})",
    ),
    (
        "连接后自动探测失败（设备保持连接）: {err}",
        "On-connect auto detect failed (device remains connected): {err}",
    ),
    (
        "正在切换 XTW-5 SPI 通道: {}",
        "Switching XTW-5 SPI channel: {}",
    ),
    (
        "不一致（CRC32 不同 / 比较 {checked_bytes} B；缓冲 CRC32=0x{expected_crc32:08X}，芯片 CRC32=0x{actual_crc32:08X}）",
        "Mismatch (CRC32 differs / checked {checked_bytes} B; buffer CRC32=0x{expected_crc32:08X}, chip CRC32=0x{actual_crc32:08X})",
    ),
    (
        "全量差分：读出缓冲与写入缓冲在 0x{:x}..0x{:x} 内一致，没有需要写入的差异",
        "Full-range differential: read and write buffers match in 0x{:x}..0x{:x}; no differences to write",
    ),
    (
        "XTW-5 固件写入失败（偏移 0x{offset:X}）: {}",
        "XTW-5 firmware write failed (offset 0x{offset:X}): {}",
    ),
    (
        "XTW-5 SPI VCC 覆盖: {label}{suffix}",
        "XTW-5 SPI VCC override: {label}{suffix}",
    ),
    (
        "XTW-5 读取倍频校准失败：0x{start:X} 处读回数据既不是直通也不是 1-bit 延迟模式",
        "XTW-5 read-boost calibration failed: data read at 0x{start:X} matches neither pass-through nor 1-bit-delay mode",
    ),
    (
        "XTW-5 SPI 通道已切换为 {}（当前活动：{}，检测标志：通道0={}，通道1={}）",
        "XTW-5 SPI channel switched to {} (active: {}, flags: ch0={}, ch1={})",
    ),
    (
        "SPI 自动训练失败：芯片 8 个等分分区内未找到非 FF 参考段",
        "SPI Auto Train failed: no non-FF reference range found in the chip's 8 equal partitions",
    ),
    (
        "已选择 XTW-5 SPI 通道 {}，连接后应用",
        "Selected XTW-5 SPI channel {}; it will be applied on connect",
    ),
    (
        "已选择 {} SPI 速率 {}，连接后应用",
        "Selected {} SPI speed {}; it will be applied on connect",
    ),
    (
        "XTW-5 SPI 速率已设置为 {}: 成功",
        "XTW-5 SPI speed set to {}: success",
    ),
    (
        "总进度 -- · 0x0 / 0x{overall_chip_size:X}",
        "Overall -- · 0x0 / 0x{overall_chip_size:X}",
    ),
    (
        "Mock 模拟器已连接 · 板型 {profile_id}",
        "Mock simulator connected · profile {profile_id}",
    ),
    ("XTW-5 写入 SPI 翻倍: {}", "XTW-5 write SPI boost: {}"),
    ("XTW-5 读取 SPI 翻倍: {}", "XTW-5 read SPI boost: {}"),
    (
        "提示: 0x31 检测标志显示 {} 当前未检测到芯片；仍按显式选择继续",
        "Note: 0x31 flags report no chip on {}; continuing with the explicit selection",
    ),
    (
        "SPI 自动训练: 参考段 0x{:X} - 0x{:X}，CRC32=0x{:08X}",
        "SPI Auto Train: reference range 0x{:X} - 0x{:X}, CRC32=0x{:08X}",
    ),
    (
        "自动探测: 唯一匹配，自动选择 {}",
        "Auto Detect: unique match, selected {}",
    ),
    (
        "芯片检测: 唯一匹配，自动选择 {}",
        "Chip detection: unique match, selected {}",
    ),
    (
        "SPI 训练结果建议: 使用 {suggestion}（已自动选择）",
        "SPI training suggestion: use {suggestion} (auto-selected)",
    ),
    (
        "固件已更新，但自动重连失败: {err}",
        "Firmware updated, but automatic reconnect failed: {err}",
    ),
    (
        "读出缓冲已更新为芯片读取结果{crc_text}，写入缓冲保持不变",
        "Read buffer updated from chip {crc_text}; write buffer unchanged",
    ),
    (
        "已选择 XTW-5 写入翻倍{}，连接后应用",
        "Selected XTW-5 Write Boost{}; it will be applied on connect",
    ),
    (
        "已选择 XTW-5 读取翻倍{}，连接后应用",
        "Selected XTW-5 Read Boost{}; it will be applied on connect",
    ),
    (
        "XTW-5 固件更新失败: {message}",
        "XTW-5 firmware update failed: {message}",
    ),
    (
        "校验读回 CRC32: 0x{crc:08X}",
        "Verify readback CRC32: 0x{crc:08X}",
    ),
    (
        "实时差分：按擦除单元分为 {total_segments} 段，{changed_segments} 段有差异（{diff_bytes} 字节/{diff_runs} 段），{unchanged_segments} 段一致跳过",
        "Realtime differential: {total_segments} erase-unit segments, {changed_segments} differ ({diff_bytes} bytes/{diff_runs} runs), {unchanged_segments} unchanged skipped",
    ),
    (
        "全量差分：主存储区在 0x{:x}..0x{:x} 内一致，仅处理 NAND 备用区修改",
        "Full-range differential: main area matches in 0x{:x}..0x{:x}; only NAND spare edits are processed",
    ),
    (
        "XTW-5 SPI 通道 {channel} 无效（仅支持 0/1）",
        "Invalid XTW-5 SPI channel {channel} (only 0/1 supported)",
    ),
    (
        "量产复制读取目标芯片返回 {} 字节，期望 {} 字节",
        "Production copy read {} bytes from destination, expected {} bytes",
    ),
    (
        "未应用 SFDP 参数: {err}",
        "SFDP parameters not applied: {err}",
    ),
    (
        "WinUSB 打开失败：{e}。请用 Zadig 将接口 0 绑定 WinUSB；若已安装 WCH 或 libusb 驱动，可改选对应的驱动后端。",
        "WinUSB open failed: {e}. Bind interface 0 to WinUSB with Zadig, or select the matching driver backend if WCH/libusb is installed.",
    ),
    (
        "WinUSB 打开失败：{e}。请确认 XTW-5 接口 0 已由 WinUSB 驱动接管，且未被其他程序占用。",
        "WinUSB open failed: {e}. Confirm XTW-5 interface 0 is bound to WinUSB and not in use by another program.",
    ),
    (
        "SPI 自动训练失败: {err}；恢复原 SPI 速率 {} 也失败: {restore_err}",
        "SPI Auto Train failed: {err}; restoring previous SPI speed {} also failed: {restore_err}",
    ),
    (
        "已捕获备份: main {} B, spare {} B（{} 块）",
        "Backup captured: main {} B, spare {} B ({} block(s))",
    ),
    (
        "量产复制通道无效: 源 {source_channel}，目标 {destination_channel}（仅支持 0/1）",
        "Invalid production copy channels: source {source_channel}, destination {destination_channel} (0/1 only)",
    ),
    (
        "JEDEC ID 对应 {} 个候选，请确认具体型号",
        "JEDEC ID matches {} candidate(s); confirm the exact model",
    ),
    (
        "量产复制读取源芯片返回 {} 字节，期望 {} 字节",
        "Production copy read {} bytes from source, expected {} bytes",
    ),
    (
        "XTW-5 不支持擦除 {} 字节的擦除单元",
        "XTW-5 does not support erasing {}-byte erase units",
    ),
    (
        "XTW-5 擦除不支持 {unit_len} 字节擦除单元",
        "XTW-5 erase does not support {unit_len}-byte erase units",
    ),
    (
        "量产复制方向已切换为: {text}",
        "Production copy direction switched to: {text}",
    ),
    ("XTW-5 固件更新: {}", "XTW-5 firmware update: {}"),
    (
        "libusb0 提交 {direction} 异步传输失败（错误码 {code}）",
        "libusb0 failed to submit {direction} async transfer (error code {code})",
    ),
    (
        "原始记录电压不一致: {}（保留 {}）",
        "Raw record voltage mismatch: {} (keeping {})",
    ),
    ("片上 ECC 字节: {ecc_bytes}", "ECC bytes: {ecc_bytes}"),
    ("ECC 已纠正页数: {}", "ECC corrected pages: {}"),
    ("发现 I2C 地址: {}", "Found I2C address: {}"),
    (
        "当前为 XTW-5 {}，SPI2 最高固定 18 MHz，不支持写入翻倍（仅通道 0/SPI1 支持）",
        "Current XTW-5 {}: SPI2 is limited to 18 MHz and does not support Write Boost (channel 0/SPI1 only)",
    ),
    (
        "当前为 XTW-5 {}，SPI2 最高固定 18 MHz，不支持读取翻倍（仅通道 0/SPI1 支持）",
        "Current XTW-5 {}: SPI2 is limited to 18 MHz and does not support Read Boost (channel 0/SPI1 only)",
    ),
    (
        "量产（片内复制）: {} [{}] → {} [{}]，整片 0x0 - 0x{:X}（{} 字节），目标采用基线差分 RMW{}",
        "Production copy: {} [{}] → {} [{}], whole chip 0x0 - 0x{:X} ({} bytes), destination uses baseline differential RMW{}",
    ),
    (
        "当前为 XTW-5 {}，SPI2 固定最高 18 MHz，不支持{action}（仅通道 0/SPI1 支持）",
        "XTW-5 {}: SPI2 is limited to 18 MHz and does not support {action} (channel 0/SPI1 only)",
    ),
    (
        "量产（片内复制）: {} → {}，整片 {}（目标 RMW 差分写入并校验）",
        "Production copy: {} → {}, whole chip {} (destination differential RMW and verify)",
    ),
    (
        "已填充写入缓冲：0x{:X}..0x{:X}，{} 字节，填充值 0x{value:02X}",
        "Filled write buffer: 0x{:X}..0x{:X}, {} bytes, value 0x{value:02X}",
    ),
    (
        "尚未读取安全寄存器 {}：点击上方“读取”",
        "Security Register {} not read yet: click Read above",
    ),
    (" · RMW段 0x{:X} - 0x{:X}", " · RMW segment 0x{:X} - 0x{:X}"),
    ("图案检查通过（全为 {}）", "Pattern check passed (all {})"),
    ("正在读取安全寄存器 {}…", "Reading security register {}..."),
    (
        "设备地址掩码: 0x{device_address_mask:02X}",
        "Device mask: 0x{device_address_mask:02X}",
    ),
    ("SPI 训练失败: {message}", "SPI training failed: {message}"),
    (
        "开启读取翻倍失败: {err}",
        "Failed to enable Read Boost: {err}",
    ),
    (
        "恢复写入翻倍失败: {err}",
        "Failed to restore write boost: {err}",
    ),
    (
        "恢复读取翻倍失败: {err}",
        "Failed to restore read boost: {err}",
    ),
    ("正在使用显式选择的 {}", "Using explicitly selected {}"),
    (
        "无法占用接口 0：{e}。请关闭其他占用设备的程序，并确认接口已绑定 WinUSB。",
        "Failed to claim interface 0: {e}. Close other programs using the device and confirm interface 0 is bound to WinUSB.",
    ),
    (
        "无法占用接口 0：{e}。请关闭其他占用 XTW-5 的程序后重试。",
        "Failed to claim interface 0: {e}. Close other programs using XTW-5 and retry.",
    ),
    (
        "ID 校验通过: {family} ID {actual_text}",
        "ID check passed: {family} ID {actual_text}",
    ),
    (
        "ID 校验跳过: {family}，{note}",
        "ID check skipped: {family}, {note}",
    ),
    ("SFDP 版本: {}.{}", "SFDP version: {}.{}"),
    ("ID 校验失败: {message}", "ID check failed: {message}"),
    ("WCH 驱动 · {path}", "WCH driver · {path}"),
    ("数据库中没有索引 {id}", "No database index {id}"),
    (" · 安全寄存器 {}", " · Security Register {}"),
    ("同 ID 别名: {}", "Same-ID alias: {}"),
    (
        "量产复制开始: {} [{}] → {} [{}]，整片 0x0 - 0x{:X}（{} 字节），目标使用基线差分 RMW",
        "Production copy start: {} [{}] → {} [{}], whole chip 0x0 - 0x{:X} ({} bytes), destination uses baseline differential RMW",
    ),
    (
        "检查范围: 0x{:X} - 0x{:X}（{} 字节）。默认取当前选区；没有选区时取自范围输入。",
        "Range: 0x{:X} - 0x{:X} ({} bytes). Defaults to the current selection, or the range inputs if none.",
    ),
    (
        "USB 传输: {} 次   OUT {} B   IN {} B   延时 {} ms",
        "USB transfers: {}   OUT {} B   IN {} B   delay {} ms",
    ),
    (
        "最高稳定配置: {} + 读取翻倍（36 MHz）（已自动选择）",
        "Highest stable configuration: {} + Read Boost (36 MHz) (auto-selected)",
    ),
    (
        "跳空写入：跳过 {} 个全 FF 页（{}），直接编程 {} 页（{}）",
        "Skip-blank write: skipped {} all-FF page(s) ({}), programmed {} page(s) directly ({})",
    ),
    (
        "已复制选区 0x{:X}..0x{:X}（{} 字节）到剪贴板",
        "Copied selection 0x{:X}..0x{:X} ({} bytes) to clipboard",
    ),
    (
        "已跳过坏块中的 {skipped} 字节（读为 0xFF）",
        "Skipped {skipped} bytes in bad blocks (read as 0xFF)",
    ),
    (
        "自动操作开始: {sequence}，范围 0x{:X} - 0x{:X}",
        "Auto sequence start: {sequence}, range 0x{:X} - 0x{:X}",
    ),
    (
        "最高稳定速率: {}（已自动选择）",
        "Highest stable speed: {} (auto-selected)",
    ),
    ("选择芯片（共 {}）", "Select chip ({})"),
    ("选择芯片（显示 {} / 共 {}）", "Select chip ({} / {})"),
    (
        "安全寄存器索引 {index} 超出范围",
        "Security register index {index} out of range",
    ),
    (" · 高半字节 {high:X}_", " · high nibble {high:X}_"),
    ("不支持的几何: {reason}", "Unsupported geometry: {reason}"),
    (
        "读取安全寄存器 {number}",
        "Reading Security Register {number}",
    ),
    ("自动探测提示: {note}", "Auto Detect hint: {note}"),
    ("芯片检测提示: {note}", "Chip detection hint: {note}"),
    ("切换速率失败: {err}", "Failed to switch speed: {err}"),
    ("当前范围无效: {err}", "Invalid current range: {err}"),
    ("  写入缓冲: {}", "  Write buffer: {}"),
    ("  读出缓冲: {}", "  Read buffer: {}"),
    ("写入安全寄存器 {}", "Write Security Register {}"),
    ("擦除安全寄存器 {}", "Erase Security Register {}"),
    ("支持整片擦除: {}", "Chip erase: {}"),
    ("片上 ECC: {}", "On-chip ECC: {}"),
    ("读取安全寄存器 {}", "Read Security Register {}"),
    (
        "参考段: 0x{:X} - 0x{:X}，CRC32=0x{:08X}",
        "Reference range: 0x{:X} - 0x{:X}, CRC32=0x{:08X}",
    ),
    (
        "受影响单元: {}   写回: {}   校验: {}",
        "Affected units: {}   Writeback: {}   Verify: {}",
    ),
    (
        "SPI 训练 {}: 通过（{matched_reads}/{total_reads} 次读回一致）",
        "SPI training {}: passed ({matched_reads}/{total_reads} matching reads)",
    ),
    (
        "SPI 训练 {}: 失败（{error}），继续测试下一档",
        "SPI training {}: failed ({error}); continuing to the next step",
    ),
    (
        "受影响单元: {} 个，共 {}（0x{:X}）",
        "Affected units: {}, total {} (0x{:X})",
    ),
    ("36 MHz（{} + 读取翻倍）", "36 MHz ({} + Read Boost)"),
    ("安全寄存器: {} 个 × {} B", "Security regs: {} × {} B"),
    ("安全寄存器: {} 个（{} B）", "Security regs: {} ({} B)"),
    (
        "已保存备份到 {}（{} 个文件）",
        "Saved backup to {} ({} file(s))",
    ),
    ("块大小: 0x{block:X} ({})", "Block size: 0x{block:X} ({})"),
    ("结果: 跳过（{note}）", "Result: skipped ({note})"),
    (
        "高地址映射: {high_address:?}",
        "High addr map: {high_address:?}",
    ),
    (
        "字地址字节: {address_bytes}",
        "Word addr bytes: {address_bytes}",
    ),
    ("期望 ID: {expected_text}", "Expected ID: {expected_text}"),
    ("读回 ID: {actual_text}", "Readback ID: {actual_text}"),
    (" · 序列号 {serial}", " · Serial {serial}"),
    ("扇区映射表: {}", "Sector map: {}"),
    ("设备在线 · {}", "Online · {}"),
    (
        "安全寄存器 {} · 地址 0x{:04X} · {} B · CRC32=0x{:08X} · 耗时 {} ms{} · 窗口行 0x{:X}..0x{:X} / 0x{:X}",
        "Security Register {} · Address 0x{:04X} · {} B · CRC32=0x{:08X} · {} ms{} · Rows 0x{:X}..0x{:X} / 0x{:X}",
    ),
    (
        "地址: 0x{address:04X}\n大小: {} B\n耗时: {elapsed_ms} ms\n安全寄存器 {number} {action}，数据已显示在 HEX 预览的“安全寄存器 {number}”页签。",
        "Address: 0x{address:04X}\nSize: {} B\nTime: {elapsed_ms} ms\nSecurity Register {number} {action}; data is shown in the Security Register {number} tab.",
    ),
    (
        "将检查 0x{:X}..0x{:X}（{} 字节）内每 4 字节是否都为小端 DWORD 0x{value:08X}（内存字节 {:02X} {:02X} {:02X} {:02X}）。",
        "Check that every 4 bytes in 0x{:X}..0x{:X} ({} bytes) equal little-endian DWORD 0x{value:08X} (bytes {:02X} {:02X} {:02X} {:02X}).",
    ),
    (
        "安全寄存器 {} 写入完成: 地址 0x{:04X}, {} B, CRC32=0x{:08X}, {} ms",
        "Security Register {} write complete: address 0x{:04X}, {} B, CRC32=0x{:08X}, {} ms",
    ),
    (
        "安全寄存器 {} 读取完成: 地址 0x{:04X}, {} B, CRC32=0x{:08X}, {} ms",
        "Security Register {} read complete: address 0x{:04X}, {} B, CRC32=0x{:08X}, {} ms",
    ),
    (
        "XTW-5 {description}（固件错误码 0x{:02X}，最后状态寄存器 SR1=0x{:02X}）",
        "XTW-5 {description} (firmware error 0x{:02X}, last status register SR1=0x{:02X})",
    ),
    (
        "将检查 0x{:X}..0x{:X}（{} 字节）内每个字节是否都为 0x{value:02X}。",
        "Check that every byte in 0x{:X}..0x{:X} ({} bytes) equals 0x{value:02X}.",
    ),
    (
        "XTW-5 {} 未检测到芯片（请检查显式通道选择与接线）",
        "XTW-5 {}: no chip detected (check explicit channel selection and wiring)",
    ),
    (
        "安全寄存器 {} · 地址 0x{:04X} · {} B · 尚未读取",
        "Security Register {} · Address 0x{:04X} · {} B · Not read yet",
    ),
    (
        "安全寄存器 {} 数据长度 {} 与寄存器大小 {} 不一致",
        "Security Register {} data length {} does not match register size {}",
    ),
    (
        "安全寄存器 {} 擦除完成: 地址 0x{:04X}, {} ms",
        "Security Register {} erase complete: address 0x{:04X}, {} ms",
    ),
    (
        "自动探测: {} 个候选，保持未选择，请手动确认",
        "Auto detect: {} candidate(s); keeping unselected, confirm manually",
    ),
    (
        "芯片检测: {} 个候选，保持未选择，请手动确认",
        "Chip detect: {} candidate(s); keeping unselected, confirm manually",
    ),
    (
        "手册校正: {field} {current} -> {replacement}（{note}; {source}）",
        "Datasheet correction: {field} {current} -> {replacement} ({note}; {source})",
    ),
    (
        "读取固件包 {} 失败: {err}",
        "Failed to read firmware package {}: {err}",
    ),
    ("跳空跳过: {} 页（{}）", "Skip Blank skipped: {} pages ({})"),
    (
        "一致（比较 {checked_bytes} B）",
        "Match (checked {checked_bytes} B)",
    ),
    ("容量: 0x{:X} ({})", "Capacity: 0x{:X} ({})"),
    (
        "安全寄存器 {number} {action}",
        "Security Register {number} {action}",
    ),
    ("4 字节 ({:?})", "4 bytes ({:?})"),
    (
        "每块页数: {pages_per_block}",
        "Pages/block: {pages_per_block}",
    ),
    ("地址位数: {address_bits}", "Address bits: {address_bits}"),
    ("设备固件: {firmware}", "Device firmware: {firmware}"),
    (" · 型号 {model}", " · Model {model}"),
    ("擦除映射: {bands}", "Erase map: {bands}"),
    ("数值溢出: {text}", "Numeric overflow: {text}"),
    ("无效数值: {text}", "Invalid number: {text}"),
    ("检测提示: {note}", "Detection note: {note}"),
    ("擦除指令: {ops}", "Erase ops: {ops}"),
    ("固件文件: {}", "Firmware file: {}"),
    ("地址宽度: {}", "Address width: {}"),
    ("地址模式: {}", "Addr mode: {}"),
    ("安全寄存器 {}", "Security Register {}"),
    ("差分模式: {}", "Differential mode: {}"),
    ("擦除指令: {}", "Erase ops: {}"),
    ("擦除语义: {}", "Erase semantics: {}"),
    (
        "写入后校验{status}: 读回范围 0x{:X} - 0x{:X}, 读回长度 0x{:X}, CRC32=0x{crc:08X}",
        "Post-write verify {status}: readback range 0x{:X} - 0x{:X}, length 0x{:X}, CRC32=0x{crc:08X}",
    ),
    (
        "复制后校验{status}: 读回范围 0x{:X} - 0x{:X}, 读回长度 0x{:X}, CRC32=0x{crc:08X}",
        "Post-copy verify {status}: readback range 0x{:X} - 0x{:X}, length 0x{:X}, CRC32=0x{crc:08X}",
    ),
    (
        "全量差分：{} 字节不同（{} 段），仅处理受影响的最小单元",
        "Full-range differential: {} bytes differ ({} runs); only the smallest affected units are processed",
    ),
    (
        "SFDP {}.{}: 密度 {}，页 {} B，擦除指令 {} 条",
        "SFDP {}.{}: density {}, page {} B, {} erase command(s)",
    ),
    (
        "将把 0x{:X}..0x{:X}（{} 字节）填充为 0x{value:02X}",
        "Fill 0x{:X}..0x{:X} ({} bytes) with 0x{value:02X}",
    ),
    (
        "（剪贴板 {} 字节，超出末尾部分已截断）",
        " (clipboard {} bytes; trailing overflow truncated)",
    ),
    (
        "页大小: {page_size} B + {oob_size} B OOB",
        "Page size: {page_size} B + {oob_size} B OOB",
    ),
    (
        "偏移 0x{offset:X} 超出{}缓冲区长度 0x{len:X}",
        "Offset 0x{offset:X} exceeds {} buffer length 0x{len:X}",
    ),
    (
        "偏移 0x{offset:X} 超出缓冲区长度 0x{len:X}",
        "Offset 0x{offset:X} exceeds buffer length 0x{len:X}",
    ),
    (
        "自动探测 {}: ID {}，候选 {} 个",
        "Auto detect {}: ID {}, {} candidate(s)",
    ),
    (
        "芯片检测 {}: ID {}，候选 {} 个",
        "Chip detect {}: ID {}, {} candidate(s)",
    ),
    (
        "选区 0x{start:X}..0x{end:X} · {len} 字节{scope}{crc_text}{pending_text}",
        "Selection 0x{start:X}..0x{end:X} · {len} bytes{scope}{crc_text}{pending_text}",
    ),
    (
        "检测候选（{} 个，请选择）",
        "Detected candidates ({}), select one",
    ),
    ("自动探测 {}: 未找到设备", "Auto Detect {}: no device found"),
    ("自动探测 {}: 跳过（{}）", "Auto Detect {}: skipped ({})"),
    ("自动探测 {}: 连接成功", "Auto Detect {}: connected"),
    ("参数头: {} 个 [{}]", "Parameter headers: {} [{}]"),
    ("模拟芯片 {} 已就绪", "Simulated chip {} is ready"),
    ("页大小: {page_size} B", "Page size: {page_size} B"),
    ("字组织: {org_bits} 位", "Word org: {org_bits} bit"),
    ("页大小: {} B", "Page size: {} B"),
    ("（错误码 {code}）", " (error code {code})"),
    ("芯片读取 {range_text}", "Chip read {range_text}"),
    ("填充 0x{value:02X}", "Fill 0x{value:02X}"),
    ("量产复制后{error}", "Production copy: {error}"),
    ("\n块号: {}", "\nBlock: {}"),
    (
        "目标: {region_label}。范围默认取自当前选区；没有选区时取自范围输入（偏移/长度 或 起点/终点）。",
        "Target: {region_label}. Range defaults to the current selection, or the range inputs (Offset/Length or Start/End).",
    ),
    (
        "不一致（{mismatch_bytes} B 不同 / 比较 {checked_bytes} B；首个差异 0x{:X}: 缓冲 0x{:02X}，芯片 0x{:02X}）",
        "Mismatch ({mismatch_bytes} B differ / checked {checked_bytes} B; first at 0x{:X}: buffer 0x{:02X}, chip 0x{:02X})",
    ),
    (
        "已加载 {} 到写入缓冲：{}，{} 字节，{} 段，写入缓冲 CRC32=0x{:08X}",
        "Loaded {} into write buffer: {}, {} bytes, {} segment(s), write CRC32=0x{:08X}",
    ),
    (
        "操作: {mode}   目标范围: 0x{:X} - 0x{:X} ({})",
        "Operation: {mode}   Target range: 0x{:X} - 0x{:X} ({})",
    ),
    (
        "耗时: {} ms   有效吞吐: {:.1} KiB/s",
        "Time: {} ms   Effective throughput: {:.1} KiB/s",
    ),
    (
        "类型: {}   范围: 0x{:X} - 0x{:X} ({})",
        "Type: {}   Range: 0x{:X} - 0x{:X} ({})",
    ),
    (
        "已选择 {} · 容量 {} · 双缓冲区 {}",
        "Selected {} · capacity {} · dual buffers {}",
    ),
    (
        "读取: {}   写入: {}   擦除: {}",
        "Read: {}   Write: {}   Erase: {}",
    ),
    (
        "分段: {} 段（范围 0x{:X}..0x{:X}）",
        "Segments: {} (range 0x{:X}..0x{:X})",
    ),
    (
        "总进度 {overall_pct:.1}% · 0x{overall_offset:X} / 0x{overall_chip_size:X}",
        "Overall {overall_pct:.1}% · 0x{overall_offset:X} / 0x{overall_chip_size:X}",
    ),
    (
        "校验: {}   跳过未变单元: {}",
        "Verify: {}   Skipped unchanged units: {}",
    ),
    (
        "差分: {} 字节不同 / {} 段",
        "Diff: {} bytes differ / {} runs",
    ),
    (
        "已加载 {name} (+0x{offset:X})",
        "Loaded {name} (+0x{offset:X})",
    ),
    ("坏块: {} 个 [{}]", "Bad blocks: {} [{}]"),
    ("耗时: {:.1} s", "Time: {:.1} s"),
    ("字宽: {} B", "Word width: {} B"),
    ("当前: {} ⇄", "Current: {} ⇄"),
    ("型号: {} {}", "Model: {} {}"),
    ("已连接 {summary}", "Connected: {summary}"),
    ("错误: {message}", "Error: {message}"),
    ("类型: {family}", "Type: {family}"),
    ("提示: {note}", "Hint: {note}"),
    ("计划: {line}", "Plan: {line}"),
    ("可写: {}", "Writable: {}"),
    ("密度: {}", "Density: {}"),
    ("来源: {}", "Source: {}"),
    ("电压: {}", "Voltage: {}"),
    ("系列: {}", "Series: {}"),
    (
        "已保存{label} 0x{:X} - 0x{:X} ({}) 到 {}{}",
        "Saved {label} 0x{:X} - 0x{:X} ({}) to {}{}",
    ),
    (
        "检测 {}: ID {id}，候选 {} 个",
        "Detect {}: ID {id}, {} candidate(s)",
    ),
    (
        "创建 {direction} 异步传输失败",
        "Failed to create {direction} async transfer",
    ),
    ("发现 {} 个坏块: {}", "Found {} bad block(s): {}"),
    ("发现 {found} 台设备", "Found {found} device(s)"),
    ("自动：{}", "Auto: {}"),
    (
        "第 {total_reads} 次 36 MHz 读回与 {} 基准不一致（参考段 0x{:X}）",
        "36 MHz read attempt {total_reads} does not match the {} baseline (reference block 0x{:X})",
    ),
    (
        "第 {total_reads} 次读回与 {} 基准不一致（参考段 0x{:X}）",
        "Read attempt {total_reads} does not match the {} baseline (reference block 0x{:X})",
    ),
    (
        "第 {} 次 36 MHz 读回与 1.125 MHz 基准不一致",
        "36 MHz read attempt {} does not match the 1.125 MHz baseline",
    ),
    (
        "第 {} 次读回与 1.125 MHz 基准不一致",
        "Read attempt {} does not match the 1.125 MHz baseline",
    ),
    (
        "第 {} 次 36 MHz 读回长度 {} 不足 {}",
        "36 MHz read attempt {} returned length {}, shorter than {}",
    ),
    (
        "第 {} 次 36 MHz 读取失败: {err}",
        "36 MHz read attempt {} failed: {err}",
    ),
    ("第 {} 次读取失败: {err}", "Read attempt {} failed: {err}"),
    ("填充{second_label}", "Fill {second_label}"),
    ("填充{first_label}", "Fill {first_label}"),
    (
        "{action_line}\n\n接近硬件时序极限，实测需要通过固件校正补偿，是否接受风险？\n\n确认后主机会在读取时自动探测 36 MHz 数据采样；若检测到 1-bit 延迟，则按每 8192 B 原始数据解码 8191 B 进行对齐补偿，末尾不足部分回退到未升档读取。补偿依赖板卡与芯片时序，仍可能失败。",
        "{action_line}\n\nNear the hardware timing limit; firmware compensation is required in practice. Accept the risk?\n\nAfter confirming, the host calibrates 36 MHz read sampling; if a 1-bit delay is detected, every 8192 raw bytes are decoded as 8191 bytes for alignment, with the tail falling back to unboosted reads. Compensation depends on board and chip timing and may still fail.",
    ),
    (
        "{} · {} · {} · {} · CRC32=0x{:08X} · 段 {} · 差异 {} B/{} 段 · spare {} B · 行 0x{:X}..0x{:X}/0x{:X}",
        "{} · {} · {} · {} · CRC32=0x{:08X} · Runs {} · Diff {} B/{} runs · Spare {} B · Row 0x{:X}..0x{:X}/0x{:X}",
    ),
    (
        "{}: 量产复制目标芯片目前仅支持 SPI NOR 芯片（目标采用 RMW 差分擦写）",
        "{}: Production copy destination currently supports SPI NOR chips only (destination uses differential RMW)",
    ),
    (
        "{} 固定最高 18 MHz，不支持读取翻倍/写入翻倍（仅通道 0/SPI1 支持）",
        "{} is limited to 18 MHz; read/write boost are only available on channel 0 (SPI1)",
    ),
    (
        "{title}: {action}范围 0x{:X} - 0x{:X}, {action}长度 0x{:X}, {} ms, 读 {} / 写 {} / 擦 {}",
        "{title}: {action} range 0x{:X} - 0x{:X}, {action} length 0x{:X}, {} ms, read {} / written {} / erased {}",
    ),
    (
        "{err}（XTW-5 旧版 1.1.1 固件未实现 0x3A SPI 速率命令）",
        "{err} (XTW-5 1.1.1 firmware does not implement the 0x3A SPI speed command)",
    ),
    (
        "{}: XTW-5 兼容层暂不支持 Microwire 93 系列",
        "{}: XTW-5 compatibility layer does not support Microwire 93 series yet",
    ),
    (
        "{} 尚未选择芯片（请先切换到该通道检测或选择芯片型号）",
        "{}: no chip selected (switch to this channel and detect or select a chip first)",
    ),
    (
        "{pct:.0}% · 已用时间 {} · 预计时间 {} · 瞬时速率 {}",
        "{pct:.0}% · Elapsed {} · ETA {} · Rate {}",
    ),
    (
        "{}: 量产复制源芯片目前仅支持 SPI NOR 芯片",
        "{}: Production copy source currently supports SPI NOR chips only",
    ),
    (
        "{} 已加载芯片配置: {}（独立芯片型号与读写缓冲区）",
        "{} loaded chip configuration: {} (independent chip and buffers)",
    ),
    (
        "{}: SPI 自动训练仅支持 SPI NOR 芯片",
        "{}: SPI Auto Train supports SPI NOR chips only",
    ),
    (
        "{}: XTW-5 兼容层暂不支持 SPI NAND",
        "{}: XTW-5 compatibility layer does not support SPI NAND yet",
    ),
    (
        "{}: 芯片容量为 0，无法建立训练参考段",
        "{}: chip capacity is 0; cannot build a training reference range",
    ),
    (
        "{} 当前尚未选择芯片（可独立检测或手动选择型号）",
        "{}: no chip selected yet (detect or select a chip manually)",
    ),
    (
        "{}: 固件内图案检查仅支持 SPI NOR 芯片",
        "{}: on-chip pattern check supports SPI NOR chips only",
    ),
    (
        "{}: 固件内快速校验仅支持 SPI NOR 芯片",
        "{}: on-chip fast verify supports SPI NOR chips only",
    ),
    (
        "{}: 跳空写入目前仅支持 SPI NOR 芯片",
        "{}: Skip Blank currently supports SPI NOR chips only",
    ),
    (
        "{}: 跳空擦除目前仅支持 SPI NOR 芯片",
        "{}: Skip Blank Erase currently supports SPI NOR chips only",
    ),
    (
        "{}: XTW-5 无法确定 PageSize",
        "{}: XTW-5 cannot determine PageSize",
    ),
    (
        "{}: 固件内查空仅支持 SPI NOR 芯片",
        "{}: on-chip blank check supports SPI NOR chips only",
    ),
    (
        "{}: XTW-5 擦除暂不支持该芯片家族 {}",
        "{}: XTW-5 erase does not support chip family {} yet",
    ),
    (
        "{} 为只读/未实现协议，模拟器不创建会话",
        "{} is read-only/unimplemented; simulator does not create a session",
    ),
    (
        "{} via WinUSB · 固件 {firmware}",
        "{} via WinUSB · firmware {firmware}",
    ),
    (
        "{}写入缓冲：0x{:X}..0x{:X}，{} 字节{clipped}",
        "{} write buffer: 0x{:X}..0x{:X}, {} bytes{clipped}",
    ),
    ("{} + 读取翻倍（36 MHz）", "{} + Read Boost (36 MHz)"),
    ("{}: 不是 SPI NOR 芯片", "{}: not a SPI NOR chip"),
    (
        "{}: XTW-5 不支持电压 {}",
        "{}: XTW-5 does not support voltage {}",
    ),
    (
        "{}: 量产复制目标芯片不可写",
        "{}: Production copy destination is not writable",
    ),
    (
        "{family} ID {id}：{} 个候选 · {}",
        "{family} ID {id}: {} candidate(s) · {}",
    ),
    ("{} 等{}款 · {} · {} · {}", "{} +{} · {} · {} · {}"),
    (
        "{label}: {status}（{}/{} 次一致{detail}）",
        "{label}: {status} ({}/{} consistent{detail})",
    ),
    (
        "{family} ID {id}：{} 个候选",
        "{family} ID {id}: {} candidate(s)",
    ),
    ("{} 分 {:.1} s", "{} min {:.1} s"),
    ("{}/{} 块", "{}/{} blocks"),
    ("{b} 字节", "{b} bytes"),
    ("{action}失败", "{action} failed"),
    (
        "XTW100 SPI 速率已设置为 {}: 成功",
        "XTW100 SPI speed set to {}: success",
    ),
    (
        "CH347 SPI 速率已设置为 {}: 成功",
        "CH347 SPI speed set to {}: success",
    ),
    (
        "自动探测 {}: 发现设备 #{} {} — {}",
        "Auto Detect {}: found device #{} {} — {}",
    ),
    (
        "自动探测 {}: 无法打开设备 #{} {}（{}）",
        "Auto Detect {}: cannot open device #{} {} ({})",
    ),
    (
        "自动探测 {}: 连接成功（设备 #{} {}）",
        "Auto Detect {}: connected (device #{} {})",
    ),
    (
        "自动探测: 共识别到 {total_devices} 台编程器设备（{} 个接口），逐一尝试连接",
        "Auto Detect: found {total_devices} programmer device(s) across {} interface(s); trying to connect",
    ),
    (
        "自动探测: 已发现 {total_devices} 台编程器设备，但均无法打开，回退到 Mock 模拟器",
        "Auto Detect: found {total_devices} programmer device(s), but none could be opened; falling back to Mock simulator",
    ),
    (
        "自动探测: 依次尝试 CH341A WinUSB / libusb / WCH、XTW-5、XTW100 与 CH347 并连接一次",
        "Auto Detect: scanning all programmer interfaces (CH341A WinUSB / libusb / WCH, XTW-5, XTW100, CH347, XTW-3)",
    ),
    (
        "依次探测 CH341A WinUSB / libusb / WCH、XTW-5、XTW100 与 CH347 并连接一次；无实机时回退到 Mock 模拟器",
        "Scan and identify all connected programmer devices and connect the first available one; fall back to Mock when none is found",
    ),
    (
        "XTW-3 擦除命令阶段 0x{phase:02X} 失败（响应类型 0x{:02X}，状态 0x{:02X}，数据 {}）",
        "XTW-3 erase command phase 0x{phase:02X} failed (response type 0x{:02X}, status 0x{:02X}, data {})",
    ),
    (
        "XTW-3 页对齐写入结束于 0x{aligned_end:X}，超出芯片容量 0x{:X}",
        "XTW-3 page-aligned write ends at 0x{aligned_end:X}, beyond chip capacity 0x{:X}",
    ),
    (
        "XTW-3 写入块大小 {chunk_size} 超出 65535",
        "XTW-3 write chunk size {chunk_size} exceeds 65535",
    ),
    (
        "XTW-3 读取 0x{addr:X} 时 Read.Temp 只返回 {} / {block_len} 字节",
        "XTW-3 read at 0x{addr:X}: Read.Temp returned only {} / {block_len} bytes",
    ),
    (
        "检测到 24 系列 EEPROM（XTW-3 返回 0x{id:08X}）；24 系列无标准 ID，请手动选择型号",
        "24-series EEPROM detected (XTW-3 returned 0x{id:08X}); 24-series has no standard ID, select the model manually",
    ),
    (
        "未检测到芯片（XTW-3 0x31 原始结果 ID=0x{id:08X}, flags=0x{flag1:02X}/0x{flag2:02X}）",
        "No chip detected (XTW-3 0x31 raw result ID=0x{id:08X}, flags=0x{flag1:02X}/0x{flag2:02X})",
    ),
    (
        "XTW-3 芯片检测返回状态 0x{:02X}",
        "XTW-3 chip detection returned status 0x{:02X}",
    ),
    (
        "XTW-3 芯片参数配置被拒绝（状态 0x{last_status:02X}）",
        "XTW-3 chip configuration was rejected (status 0x{last_status:02X})",
    ),
    (
        "XTW-3 信息命令 0x{cmd:02X} 返回状态 0x{:02X}",
        "XTW-3 info command 0x{cmd:02X} returned status 0x{:02X}",
    ),
    (
        "XTW-3 命令 0x{cmd:02X} 无有效响应（Read.Temp 前 12 字节: {}）",
        "XTW-3 command 0x{cmd:02X} had no valid response (first 12 bytes of Read.Temp: {})",
    ),
    (
        "XTW-3 邮箱读取 {rounded} 字节超出 4 KiB",
        "XTW-3 mailbox read of {rounded} bytes exceeds 4 KiB",
    ),
    (
        "XTW-3 邮箱写入 {rounded} 字节超出 4 KiB",
        "XTW-3 mailbox write of {rounded} bytes exceeds 4 KiB",
    ),
    (
        "XTW-3 会话已失效（{reason}）；请重新插拔设备后重新连接",
        "XTW-3 session is no longer valid ({reason}); replug the device and reconnect",
    ),
    (
        "{}: XTW-3 容量超出 32 位地址空间",
        "{}: XTW-3 capacity exceeds the 32-bit address space",
    ),
    (
        "{}: XTW-3 无法确定页大小",
        "{}: XTW-3 cannot determine the page size",
    ),
    (
        "{}: XTW-3 页大小 {page_size} 超出 65535",
        "{}: XTW-3 page size {page_size} exceeds 65535",
    ),
    (
        "{}: XTW-3 不支持电压 {}",
        "{}: XTW-3 does not support voltage {}",
    ),
    (
        "{}: XTW-3 不支持 SPI NAND",
        "{}: XTW-3 does not support SPI NAND",
    ),
    (
        "{}: XTW-3 暂不支持 Microwire 93/45 系列",
        "{}: XTW-3 does not yet support Microwire 93/45 series",
    ),
    (
        "无法以无缓冲模式打开 XTW-3 {label} ({path})：Win32 错误 {err}。请关闭占用该盘符的官方上位机并重新插拔。",
        "Cannot open XTW-3 {label} ({path}) in unbuffered mode: Win32 error {err}. Close the vendor app using the drive and replug the device.",
    ),
    (
        "无法打开 XTW-3 邮箱文件 {path}：{err}。请确认 XTW-3 已作为可移动磁盘出现，关闭占用该盘符的官方上位机，必要时重新插拔。",
        "Cannot open XTW-3 mailbox file {path}: {err}. Confirm XTW-3 appears as a removable disk, close the vendor app using the drive, and replug the device if needed.",
    ),
    (
        "XTW-3 {action} {} 失败（Win32 错误 {code}）；请关闭占用该盘符的程序并确认设备仍连接",
        "XTW-3 {action} {} failed (Win32 error {code}); close programs using the drive and confirm the device is still connected",
    ),
    (
        "XTW-3 无法分配 {len} 字节对齐缓冲区",
        "XTW-3 failed to allocate an aligned buffer of {len} bytes",
    ),
    (
        "USB 大容量存储 · {root} · 硬件 {hardware} · 固件 {firmware} · 序列号 {serial}",
        "USB mass storage · {root} · Hardware {hardware} · firmware {firmware} · serial {serial}",
    ),
    (
        "USB 大容量存储 · {root} · 硬件 {hardware} · 固件 {firmware}",
        "USB mass storage · {root} · Hardware {hardware} · firmware {firmware}",
    ),
    (
        "USB 大容量存储 · {root} · 硬件 {hardware} · 序列号 {serial}",
        "USB mass storage · {root} · Hardware {hardware} · serial {serial}",
    ),
    (
        "USB 大容量存储 · {root} · 硬件 {hardware}",
        "USB mass storage · {root} · Hardware {hardware}",
    ),
    (
        "USB 大容量存储 · {root} · 固件 {firmware} · 序列号 {serial}",
        "USB mass storage · {root} · firmware {firmware} · serial {serial}",
    ),
    (
        "USB 大容量存储 · {root} · 固件 {firmware}",
        "USB mass storage · {root} · firmware {firmware}",
    ),
    (
        "USB 大容量存储 · {root} · 序列号 {serial}",
        "USB mass storage · {root} · serial {serial}",
    ),
    (
        "USB 大容量存储 · {root} · BOOT",
        "USB mass storage · {root} · BOOT",
    ),
    ("USB 大容量存储 · {} ({})", "USB mass storage · {} ({})"),
    ("USB 大容量存储 · {}", "USB mass storage · {}"),
    (
        "自动探测: 共识别到 {total_devices} 台编程器设备（{} 个接口），按顺序分配到标签页",
        "Auto Detect: found {total_devices} programmer device(s) across {} interface(s); assigning in order to tabs",
    ),
    (
        "自动探测: 正在连接 {}（标签页 {}）",
        "Auto Detect: connecting {} (tab {})",
    ),
    (
        "自动探测完成: 已连接 {} 台编程器并分配到标签页 1-{}",
        "Auto Detect complete: connected {} programmer(s) and assigned to tabs 1-{}",
    ),
    (
        "自动探测: 已占用全部 {} 个标签页，其余 {} 台设备未分配",
        "Auto Detect: all {} tabs are in use; {} remaining device(s) were not assigned",
    ),
    (
        "自动探测: 标签页 {} 检测到更小芯片 {} ({})，保留缓冲区前半部分",
        "Auto Detect: tab {} detected smaller chip {} ({}); keeping the leading buffer prefix",
    ),
    ("标签页 {}: {}", "Tab {}: {}"),
    (
        "SPI 自动训练: 基准 {}，在芯片 8 个等分分区查找 {} 字节非 FF 参考段",
        "SPI Auto Train: {} baseline, scanning the chip's 8 equal partitions for a {} byte non-FF reference range",
    ),
    (
        "SPI 自动训练失败：{} 基准重复读取不一致",
        "SPI Auto Train failed: {} baseline repeated reads are inconsistent",
    ),
    (
        "SPI 自动训练失败：地址 0x{offset:X} 读回长度 {actual}，期望 {expected}",
        "SPI Auto Train failed: read at 0x{offset:X} returned {actual} bytes, expected {expected}",
    ),
    (
        "{} Auto train 仅支持 SPI NOR 芯片",
        "{} Auto Train supports SPI NOR chips only",
    ),
    (
        "{} Auto train 仅支持 SPI NOR 芯片，已退出 Auto train",
        "{} Auto Train supports SPI NOR chips only; exited Auto Train",
    ),
    (
        "{} Auto train 需要先选择 SPI NOR 芯片",
        "Select an SPI NOR chip before {} Auto Train",
    ),
    (
        "已切换到 {} Auto train，连接并选择 SPI NOR 芯片后自动开始训练",
        "Switched to {} Auto Train; connect and select an SPI NOR chip to start training",
    ),
    (
        "文件: {} · 数据 {} 字节（0x{:X}）",
        "File: {} · data {} bytes (0x{:X})",
    ),
    (
        " · HEX/S-record {} 段，地址跨度 0x{:X} 字节（从 0 归一化到指定偏移）",
        " · HEX/S-record {} segment(s), span 0x{:X} bytes (normalized from 0 to the requested offset)",
    ),
    (
        " · 放置长度 0x{:X} 字节",
        " · placement length 0x{:X} bytes",
    ),
    (
        "插入会改变写入缓冲数据长度：从 0x{offset:X} 起插入 0x{inserted:X} 字节，偏移后的数据整体右移；写入缓冲固定总长 0x{buffer_len:X}，末尾 0x{inserted:X} 字节将被截断。",
        "Insert changes write-buffer data length: from 0x{} insert 0x{} bytes; data after the offset shifts right. Fixed buffer length is 0x{}, so the last 0x{} bytes are truncated.",
    ),
    (
        " 可用空间仅 0x{available:X} 字节，文件超出部分 0x{file_dropped:X} 字节将不写入。",
        " Only 0x{} bytes of space are available; 0x{} bytes of the file beyond that will not be written.",
    ),
    (
        "覆盖写入：从 0x{offset:X} 到 0x{:X}，共 0x{:X} 字节；不改变写入缓冲长度。",
        "Overwrite: from 0x{} to 0x{}, 0x{} bytes; write buffer length is unchanged.",
    ),
    ("无法打开：{err}", "Cannot open: {err}"),
    ("无法保存：{err}", "Cannot save: {err}"),
    (
        "偏移 0x{offset:X} 超出写入缓冲长度 0x{buffer_len:X}",
        "Offset 0x{} exceeds write buffer length 0x{}",
    ),
    (
        "文件范围 0x{offset:X}..0x{end:X} 超出写入缓冲长度 0x{buffer_len:X}",
        "File range 0x{}..0x{} exceeds write buffer length 0x{}",
    ),
    (
        "完整长度模式：从{}保存 0x0..0x{buffer_len:X}（0x{buffer_len:X} 字节），其中 0x{:X}..0x{end:X}（0x{:X} 字节）保留原数据，其他字节替换为 0xFF。",
        "Full-length mode: from {} save 0x0..0x{} (0x{} bytes), keep 0x{}..0x{} (0x{} bytes), fill all other bytes with 0xFF.",
    ),
    (
        "仅保存选定段：从{}保存 0x{:X}..0x{end:X}（0x{:X} 字节）。",
        "Save selected range only: from {} save 0x{}..0x{} (0x{} bytes).",
    ),
    (
        "已插入 {} 到写入缓冲：偏移 0x{:X}，插入长度 0x{:X}，数据 {} 字节（{} 段）{}，写入缓冲 CRC32=0x{:08X}",
        "Inserted {} into write buffer: offset 0x{}, insert length 0x{}, data {} bytes ({} range(s)){}, write buffer CRC32=0x{:08X}",
    ),
    (
        "已加载 {} 到写入缓冲：偏移 0x{:X}，{} 字节，{} 段，写入缓冲 CRC32=0x{:08X}",
        "Loaded {} into write buffer: offset 0x{}, {} bytes, {} range(s), write buffer CRC32=0x{:08X}",
    ),
    (
        "（完整长度 0x{:X}，范围外填充 FF）",
        " (full length 0x{}, FF outside range)",
    ),
    ("刷写完成 · {}", "Flashing complete · {}"),
    ("刷写失败 · {}", "Flashing failed · {}"),
    (
        "芯片: {} · {}\n镜像: {}\nCRC32={}\n{}\n总耗时: {}",
        "Chip: {} · {}\nImage: {}\nCRC32={}\n{}\nTotal time: {}",
    ),
    ("Pattern (HEX)", "Pattern (HEX)"),
    ("Pattern 填充", "Pattern Fill"),
    ("Pattern 填充 ({})", "Pattern fill ({})"),
    ("Pattern 填充失败", "Pattern fill failed"),
    (
        "Pattern 填充完成；读/写缓冲保持不变；读出缓冲该范围已失效，可点击读取刷新",
        "Pattern fill completed; read/write buffers are unchanged; the read-buffer range is now stale—click Read to refresh",
    ),
    (
        "Pattern 填充范围不能为空",
        "Pattern fill range cannot be empty",
    ),
    (
        "Pattern 输入无效：请输入 1-64 字节十六进制，例如 FF、AA55 或 AA 55 55 AA。",
        "Invalid pattern: enter 1-64 bytes in hex, e.g. FF, AA55, or AA 55 55 AA.",
    ),
    (
        "Pattern 字节必须为 1-2 位十六进制: {token}",
        "Pattern bytes must be 1-2 hex digits each: {token}",
    ),
    ("Pattern 不能为空", "Pattern cannot be empty"),
    (
        "Pattern 长度必须为 1-64 字节",
        "Pattern length must be 1-64 bytes",
    ),
    (
        "1-64 字节循环写入，例如 FF、AA55 或 AA 55 55 AA（0x 前缀可选）",
        "1-64 bytes repeated in a loop, e.g. FF, AA55, or AA 55 55 AA (0x prefix optional)",
    ),
    ("写入完成（Pattern 填充）", "Write complete (Pattern fill)"),
    ("已取消 Pattern 填充", "Pattern fill cancelled"),
    (
        "左键执行擦除；右键打开跳空擦除 / Pattern 填充",
        "Left-click to erase; right-click opens Skip Blank Erase / Pattern Fill",
    ),
    (
        "填充范围默认取当前缓冲区选区；也可在此修改。Pattern 从起点开始循环写入，范围外数据自动保留。",
        "The fill range defaults to the current buffer selection; edit it here. The pattern repeats from the start and bytes outside the range are preserved automatically.",
    ),
    (
        "检查范围默认取当前缓冲区选区；也可在此修改（支持 0x 十六进制、十进制及 KiB / MiB 单位）。",
        "The check range defaults to the current buffer selection; edit it here (supports hex 0x, decimal, and KiB / MiB units).",
    ),
    (
        "无效的 Pattern 字节: {token}",
        "Invalid pattern byte: {token}",
    ),
    ("无法填充：{err}", "Cannot fill: {err}"),
    ("无法检查：{err}", "Cannot check: {err}"),
    (
        "自定义 Pattern 填充：范围 0x{:X}..0x{:X}，{} 字节循环图案",
        "Custom pattern fill: range 0x{:X}..0x{:X}, {} byte repeating pattern",
    ),
    (
        "将写入 0x{:X}..0x{:X}（{} 字节）：循环填充 {}（{} 字节图案），差分 RMW 保留范围外数据。",
        "Will write 0x{:X}..0x{:X} ({} bytes): repeating pattern {} ({} byte pattern); differential RMW preserves data outside the range.",
    ),
];

const PHRASES: &[(&str, &str)] = &[
    ("USB 大容量存储", "USB mass storage"),
    (" · 硬件 ", " · Hardware "),
    (" · 固件 ", " · firmware "),
    (" · 序列号 ", " · serial "),
    (
        "跳空写入：从写入缓冲判定并跳过全 FF 页，直接写入其余页（不读改写）。与差分写入同时勾选时不会自动查空，仍按跳空写入执行并在日志提示；请先自行确认芯片为空（查空/擦除），否则请关闭跳空以使用差分 RMW。",
        "Skip-blank write: skip all-FF pages from the write buffer and program the rest directly (no RMW). When combined with Differential, no blank check runs automatically; confirm the chip is blank first (Blank/Erase) or turn Skip Blank off for differential RMW.",
    ),
    (
        "XTW-5 双 SPI 通道：自动按 0x31 检测标志选择；通道 0 (SPI1) 最高 36 MHz 并支持读写翻倍；通道 1 (SPI2) 固定最高 18 MHz，不支持翻倍",
        "XTW-5 dual SPI channels: selected from 0x31 flags; channel 0 (SPI1) supports up to 36 MHz with boost, channel 1 (SPI2) is limited to 18 MHz",
    ),
    (
        "当前 XTW-5 固件不支持原始 SPI 操作（读取/写入安全寄存器需要带 .8X/.8N 标记的 v20+ 固件，SPI NAND 需要 .8N 固件）",
        "Current XTW-5 firmware does not support raw SPI operations (security-register read/write requires v20+ firmware marked .8X/.8N; SPI NAND requires .8N firmware)",
    ),
    (
        "未找到 WCH 驱动下的 CH341A 设备接口。请安装 WCH CH341 驱动（CH341PAR/WDM），或改用 WinUSB/libusb 后端。",
        "No CH341A device interface found under the WCH driver. Install the WCH CH341 driver (CH341PAR/WDM) or use the WinUSB/libusb backend.",
    ),
    (
        "当前按 起点 / 终点 输入（左框=起点，右框=终点）；终点为不包含的结束地址，长度 = 终点 - 起点；点击切换为 偏移 / 长度",
        "Start / End input (left = start, right = exclusive end; length = end - start); click to switch to Offset / Length",
    ),
    (
        "若设备停在 BOOT 模式（序列号 102000001E），可保持连接并再次点击“XTW固件更新”选择正确的 .iap 固件包恢复。",
        "If the device stays in BOOT mode (serial 102000001E), keep it connected and click XTW-5 Firmware Update again to select the correct .iap package for recovery.",
    ),
    (
        "依次探测 CH341A WinUSB / libusb / WCH、XTW-5、XTW100 与 CH347 并连接一次；无实机时回退到 Mock 模拟器",
        "Probe CH341A WinUSB / libusb / WCH, XTW-5, XTW100 and CH347 once; fall back to Mock when no device is found",
    ),
    (
        "跳空+差分：不会自动查空，直接按写入缓冲执行跳空写入；请先确认芯片为空（可先执行查空/擦除），否则请关闭跳空以使用差分 RMW",
        "Skip Blank + Differential: no automatic blank check; performing Skip Blank from the write buffer. Confirm the chip is blank (Blank/Erase), or turn Skip Blank off to use differential RMW",
    ),
    (
        "XTW-5 当前处于 BOOT 固件升级模式（指示灯熄灭）。请重新上电/拔插 USB，或刷回官方 IAP 固件后再连接。",
        "XTW-5 is in BOOT firmware-update mode (LED off). Power-cycle or replug USB, or flash the official IAP firmware before connecting.",
    ),
    (
        "XTW-5 旧固件只对通道 0（SPI1）支持固件内快速校验；通道 1（SPI2）需要带 .8P 标记的 v19+ 固件",
        "Old XTW-5 firmware only supports fast on-chip verify on channel 0 (SPI1); channel 1 (SPI2) requires v19+ firmware marked .8P",
    ),
    (
        "提示: 通道 1（SPI2）固定最高 18 MHz，读取翻倍/写入翻倍仅对通道 0（SPI1）有效，已关闭并禁用翻倍选项",
        "Note: channel 1 (SPI2) is limited to 18 MHz and boost is only available on channel 0 (SPI1); boost disabled",
    ),
    (
        "XTW-5 旧固件只对通道 0（SPI1）支持扇区/块擦除；通道 1（SPI2）需要带 .8P 标记的 v19+ 固件",
        "Old XTW-5 firmware only supports sector/block erase on channel 0 (SPI1); channel 1 (SPI2) requires v19+ firmware marked .8P",
    ),
    (
        "当前 XTW-5 固件不支持写入翻倍（需要带 .8B/.8S/.8R/.8C/.8K/.8P 标记的 v14+ 固件）",
        "Current XTW-5 firmware does not support Write Boost (requires v14+ with .8B/.8S/.8R/.8C/.8K/.8P)",
    ),
    (
        "XTW-5 旧固件只对通道 0（SPI1）支持固件内查空；通道 1（SPI2）需要带 .8P 标记的 v19+ 固件",
        "Old XTW-5 firmware only supports fast on-chip blank check on channel 0 (SPI1); channel 1 (SPI2) requires v19+ firmware marked .8P",
    ),
    (
        "当前 XTW-5 固件不支持按扇区/块擦除（需要带 .8S/.8R/.8C/.8K/.8P 标记的 v15+ 固件）",
        "Current XTW-5 firmware does not support sector/block erase (requires v15+ firmware marked .8S/.8R/.8C/.8K/.8P)",
    ),
    (
        "提示: 不会自动查空，请先自行确认芯片为空（可先执行查空/擦除）；如芯片可能非空，请关闭“跳空”以执行差分 RMW。",
        "Note: no automatic blank check; confirm the chip is blank first (Blank/Erase), or turn off Skip Blank for differential RMW.",
    ),
    (
        "自动写入步骤同时勾选跳空与差分：不会自动查空，直接按跳空写入执行；请确认芯片已为空（可启用自动序列中的查空步骤）",
        "Auto write has Skip Blank and Differential enabled: no automatic blank check runs; confirm the chip is blank (enable Blank Check in the auto sequence)",
    ),
    (
        "。请确认 CH341A 已绑定 libusb-win32 驱动（libusb0.sys），且未被其他程序占用。",
        ". Confirm CH341A is bound to the libusb-win32 driver (libusb0.sys) and not in use by another program.",
    ),
    (
        "写入模式: 跳空写入（同时勾选了差分写入，但不会自动查空；跳空路径直接编程非全 FF 页，不执行差分 RMW）",
        "Write mode: Skip Blank (Differential is also checked, but no automatic blank check runs; non-FF pages are programmed directly without differential RMW)",
    ),
    (
        "将 SPI1 写入数据阶段时钟升一档（仅通道 0/SPI1 支持；通道 1/SPI2 固定最高 18 MHz）",
        "Double the SPI1 write-data clock (channel 0/SPI1 only; channel 1/SPI2 max 18 MHz)",
    ),
    (
        "当前为 XTW-5 通道 1（SPI2），固定最高 18 MHz，不支持写入翻倍（仅通道 0/SPI1 支持）",
        "XTW-5 channel 1 (SPI2) is limited to 18 MHz; Write Boost is only available on channel 0 (SPI1)",
    ),
    (
        "当前为 XTW-5 通道 1（SPI2），固定最高 18 MHz，不支持读取翻倍（仅通道 0/SPI1 支持）",
        "XTW-5 channel 1 (SPI2) is limited to 18 MHz; Read Boost is only available on channel 0 (SPI1)",
    ),
    (
        "当前编程器/固件不支持固件内快速校验（需要 XTW-5 .8C/.8K/.8P 固件与 SPI NOR 芯片）",
        "Current programmer/firmware does not support on-device fast verify (requires XTW-5 .8C/.8K/.8P firmware and SPI NOR)",
    ),
    (
        "自动探测: 依次尝试 CH341A WinUSB / libusb / WCH、XTW-5、XTW100 与 CH347 并连接一次",
        "Auto detect: try CH341A WinUSB / libusb / WCH, XTW-5, XTW100 and CH347 once",
    ),
    (
        "写操作未对齐到擦除单元：如果出现 0→1 位变化，需要擦除并回写整个受影响单元，范围外数据会自动保留。",
        "Write is not aligned to an erase unit: any 0→1 bit change requires erasing and rewriting the whole affected unit; data outside the range is preserved.",
    ),
    (
        "当前 XTW-5 固件不支持读取翻倍（需要带 .8R/.8C/.8K/.8P 标记的 v16+ 固件）",
        "Current XTW-5 firmware does not support Read Boost (requires v16+ with .8R/.8C/.8K/.8P)",
    ),
    (
        "将 SPI1 读取数据阶段时钟升一档（18 MHz 时数据阶段 36 MHz，接近硬件采样时序极限）",
        "Double the SPI1 read-data clock (36 MHz data phase at 18 MHz, near the sampling limit)",
    ),
    (
        "当前 XTW-5 固件不支持固件内快速校验（需要带 .8C/.8K/.8P 标记的 v17+ 固件）",
        "Current XTW-5 firmware does not support on-chip fast verify (requires v17+ firmware marked .8C/.8K/.8P)",
    ),
    (
        "当前为通道 1 (SPI2)，固定最高 18 MHz，不支持写入翻倍（仅通道 0/SPI1 支持）",
        "Channel 1 (SPI2) is limited to 18 MHz; Write Boost is only available on channel 0 (SPI1)",
    ),
    (
        "当前为通道 1 (SPI2)，固定最高 18 MHz，不支持读取翻倍（仅通道 0/SPI1 支持）",
        "Channel 1 (SPI2) is limited to 18 MHz; Read Boost is only available on channel 0 (SPI1)",
    ),
    (
        "SPI 训练 36 MHz（18 MHz + 读取翻倍）: 跳过（18 MHz 基础挡位未通过）",
        "SPI training 36 MHz (18 MHz + Read Boost): skipped (18 MHz baseline failed)",
    ),
    (
        "SPI 训练 36 MHz（18 MHz + 读取翻倍）: 跳过（参考段末尾没有额外 1 字节）",
        "SPI training 36 MHz (18 MHz + Read Boost): skipped (no extra byte at end of reference range)",
    ),
    (
        "XTW-5 固件更新：选择 .iap 固件包并通过 BOOT 协议刷写（仅 XTW-5 可用）",
        "XTW-5 firmware update: select an .iap package and flash via BOOT (XTW-5 only)",
    ),
    (
        "即将切换到 SPI 速率 18 MHz；当前已勾选“读取翻倍” → 读数据阶段 36 MHz。",
        "Switching to 18 MHz; Read Boost is enabled → 36 MHz read-data phase.",
    ),
    (
        "即将开启“读取翻倍”：SPI 速率 18 MHz + 读取翻倍 → 读数据阶段 36 MHz。",
        "Enabling Read Boost: 18 MHz SPI + Read Boost → 36 MHz read-data phase.",
    ),
    (
        "SPI 自动训练完成: 最高稳定配置 18 MHz + 读取翻倍（36 MHz），已自动选择",
        "SPI Auto Train complete: highest stable mode 18 MHz + Read Boost (36 MHz), selected automatically",
    ),
    (
        "XTW-5 Auto train 仅支持 SPI NOR 芯片，已退出 Auto train",
        "XTW-5 Auto Train supports SPI NOR chips only; exited Auto Train",
    ),
    (
        "点击字节选择 · Shift+点击扩展 · Ctrl+A 全选 · 直接输入十六进制字节覆写",
        "Click to select · Shift+Click to extend · Ctrl+A select all · type hex to overwrite",
    ),
    (
        "量产（片内复制）：按方向按钮所示的 SPI 通道方向整片复制（目标 RMW 差分写入并校验）",
        "Production copy: copy the whole chip in the shown SPI direction (destination uses differential RMW and verify)",
    ),
    (
        "SPI 训练 36 MHz（18 MHz + 读取翻倍）: 跳过（当前固件不支持读取翻倍）",
        "SPI training 36 MHz (18 MHz + Read Boost): skipped (current firmware does not support Read Boost)",
    ),
    (
        "已切换到 XTW-5 Auto train，连接并选择 SPI NOR 芯片后自动开始训练",
        "Switched to XTW-5 Auto Train; connect and select an SPI NOR chip to start training",
    ),
    (
        "通过 0x39 配置覆盖 XTW-5 SPI VCC 电压代码（自动 = 跟随芯片元数据）",
        "Override XTW-5 SPI VCC via 0x39 config (Auto = follow chip metadata)",
    ),
    (
        "图案值无效：字节模式输入 1-2 位十六进制，DWORD 模式输入 1-8 位十六进制。",
        "Invalid pattern: use 1-2 hex digits for byte mode or 1-8 hex digits for DWORD mode.",
    ),
    (
        "当前 XTW-5 固件不支持固件内查空（需要带 .8K/.8P 标记的 v18+ 固件）",
        "Current XTW-5 firmware does not support on-chip blank check (requires v18+ firmware marked .8K/.8P)",
    ),
    (
        "未检测到 SPI NOR 或 SPI NAND 芯片（0x9F 返回全 0 或全 FF）",
        "No SPI NOR or SPI NAND detected (0x9F returned all 0 or all FF)",
    ),
    (
        "SPI NAND 以块为擦除单位；局部写入需要读改写整块，并保持 spare/ECC。",
        "SPI NAND erases in blocks; partial writes require read-modify-write of whole blocks while preserving spare/ECC.",
    ),
    (
        "SPI 自动训练: 基准 {}，在芯片 8 个等分分区查找 {} 字节非 FF 参考段",
        "SPI Auto Train: {} baseline, scanning the chip's 8 equal partitions for a {} byte non-FF reference range",
    ),
    (
        "全量差分完成；芯片已修改，读出缓冲在该范围的基线已失效；如需再次差分写入请先重新读取",
        "Full-range differential complete; chip modified and read baseline invalidated; read again before another differential write",
    ),
    (
        "当前 XTW-5 固件不支持固件内图案检查（需要带 .8P 标记的 v19+ 固件）",
        "Current XTW-5 firmware does not support on-chip pattern check (requires v19+ firmware marked .8P)",
    ),
    (
        "范围或填充字节无效：范围为非空且不越界，填充字节为 00..FF 的单个十六进制值。",
        "Invalid range or fill byte: range must be non-empty and in bounds; fill byte must be one hex value 00..FF.",
    ),
    (
        "跳空写入完成；芯片已修改，读出缓冲在该范围的基线已失效；如需再次差分写入请先重新读取",
        "Skip-blank write complete; chip modified and read baseline invalidated; read again before another differential write",
    ),
    (
        "SPI NAND ID 不在数据库中；NAND 还需要明确的几何参数，不能自动写入",
        "SPI NAND ID is not in the database; NAND also requires explicit geometry and cannot be written automatically",
    ),
    (
        "preserve_outside=false（同擦除单元内的范围外数据也会被擦除）",
        "preserve_outside=false (data outside the range in the same erase unit is also erased)",
    ),
    (
        "当前按 偏移 / 长度 输入（左框=偏移，右框=长度）；点击切换为 起点 / 终点",
        "Offset / Length input (left = offset, right = length); click to switch to Start / End",
    ),
    (
        "提示: 跳空模式假设芯片在跳过区域已为空白；如不确定请先执行查空，或改为差分写入。",
        "Note: Skip Blank assumes skipped areas are blank; run Blank check first if unsure, or use Differential write.",
    ),
    (
        "提示: 未加载/编辑的写入缓冲字节自动采用读出基线，保留已加载/编辑的目标数据。",
        "Note: untouched write-buffer bytes use the read baseline; loaded/edited target data is preserved.",
    ),
    (
        "自动写入步骤使用跳空写入：从写入缓冲跳过全 FF 页并直接写入非空页（不读改写）",
        "Auto write step uses Skip Blank: all-FF pages from the write buffer are skipped and remaining pages are programmed directly (no RMW)",
    ),
    (
        "量产复制仅支持带显式 SPI 通道选择的 XTW-5 后端（SPI1/SPI2）",
        "Production copy requires an XTW-5 backend with explicit SPI channel selection (SPI1/SPI2)",
    ),
    (
        "1-8 位十六进制，例如 12345678（内存字节 78 56 34 12）",
        "1-8 hex digits, e.g. 12345678 (bytes 78 56 34 12)",
    ),
    (
        "写入模式: 跳空写入（从写入缓冲判定并跳过全 0xFF 页，不读改写、不擦除）",
        "Write mode: Skip Blank (skip all-0xFF pages from the write buffer, program directly without RMW or erase)",
    ),
    (
        "已接受 36 MHz 读取风险；主机会在读取时自动校准并补偿 1-bit 对齐",
        "Accepted 36 MHz read risk; the host will calibrate and compensate 1-bit alignment on reads",
    ),
    (
        "提示: 逐段读取芯片补齐基线，保留写入缓冲已加载/编辑的字节，仅修改差异单元。",
        "Note: reads chip segments to fill the baseline, keeps loaded/edited write bytes, and modifies only differing units.",
    ),
    (
        "自动序列包含擦除：擦除后芯片为全 FF，差分写入会自动跳过目标中的 FF 字节",
        "Auto sequence includes erase: after erase the chip is all FF, so differential write skips FF target bytes",
    ),
    (
        "当前连接不支持 XTW-5 SPI VCC 覆盖（仅 XTW-5 后端可用）",
        "The current connection does not support XTW-5 SPI VCC override (XTW-5 backend only)",
    ),
    (
        "快速查空通过：MCU 内部读取并直接检测全 0xFF（无 USB 数据回传）",
        "Fast blank check passed: MCU scanned directly and detected all 0xFF (no USB data returned)",
    ),
    (
        "NAND ID 不在数据库中；NAND 还需要明确的几何参数，不能自动写入",
        "NAND ID is not in the database; NAND also requires explicit geometry and cannot be written automatically",
    ),
    (
        "实时差分按擦除单元分段完成；已修改段的读出缓冲基线已失效，未变化段保持有效",
        "Realtime differential complete; modified segment read baselines invalidated; unchanged segments remain valid",
    ),
    (
        "量产（片内复制）方向：点击切换 SPI1→SPI2 / SPI2→SPI1",
        "Production copy direction: click to toggle SPI1→SPI2 / SPI2→SPI1",
    ),
    (
        "XTW-5 SPI 速率（通道 1/SPI2 固定最高 18 MHz）",
        "XTW-5 SPI speed (channel 1/SPI2 max 18 MHz)",
    ),
    (
        "写入模式: 全量差分写入（复用完整读出基线，整段比较后仅修改差异单元）",
        "Write mode: full-range differential (reuse the complete read baseline, compare once, modify only differing units)",
    ),
    (
        "已选择 XTW-5 SPI VCC 自动（跟随芯片元数据），连接后应用",
        "Selected automatic XTW-5 SPI VCC (follow chip metadata); it will be applied on connect",
    ),
    (
        "芯片状态寄存器读取异常（SR1=0xFF，芯片未响应或通道/供电异常）",
        "Abnormal chip status read (SR1=0xFF; chip not responding or channel/power fault)",
    ),
    (
        "设备内容已擦除；写入缓冲保持不变；读出缓冲该范围已失效，可点击读取刷新",
        "Device erased; write buffer unchanged; read buffer invalidated for this range (click Read to refresh)",
    ),
    (
        "读出缓冲在该范围已失效（芯片内容已变化）；如需再次差分写入请先重新读取",
        "Read buffer invalidated for this range (chip changed); read again before another differential write",
    ),
    (
        "写入模式: 实时差分写入（按擦除单元分段：逐段读取→比较→差分写入）",
        "Write mode: realtime differential (per erase unit: read → compare → differential write)",
    ),
    (
        "图案值必须为 1-8 位十六进制 DWORD（如 12345678）",
        "Pattern must be 1-8 hex digits for DWORD mode (e.g. 12345678)",
    ),
    (
        "实时差分按擦除单元分段完成；各段均无差异，未修改芯片；读出缓冲已更新",
        "Realtime differential complete; no differences in any segment, chip not modified; read buffer updated",
    ),
    (
        "暂无输出：执行 SFDP、坏块扫描或读写操作后在此显示详情。",
        "No output yet. Run SFDP, Bad Blocks, or a read/write operation to see details here.",
    ),
    (
        "自动操作（顺序：ID 校验 → 擦除 → 查空 → 写入 → 校验）",
        "Auto sequence (ID check → Erase → Blank → Write → Verify)",
    ),
    (
        "自动训练未成功，已退出 Auto train 并恢复原 SPI 速率",
        "Auto Train failed; exited Auto Train and restored the previous SPI speed",
    ),
    (
        "XTW-5 Auto train 需要先选择 SPI NOR 芯片",
        "Select an SPI NOR chip before XTW-5 Auto Train",
    ),
    (
        "设备离线 · 点击“自动探测”或选择接口/驱动和板型后点击“连接”",
        "Offline · Auto Detect or select interface/profile, then Connect",
    ),
    (
        "尚无缓冲区：连接并选择芯片后点击“读出”，或加载文件到写入缓冲。",
        "No buffer yet: connect and select a chip, then click Read or load a file into the write buffer.",
    ),
    (
        "当前连接的编程器不是 XTW-5，无法执行 XTW-5 固件更新",
        "Connected programmer is not an XTW-5; XTW-5 firmware update is unavailable",
    ),
    (
        "没有检测到 SPI 芯片（JEDEC ID 全 0 或全 FF）",
        "No SPI chip detected (JEDEC ID all 0 or all FF)",
    ),
    (
        "范围按 Microwire 字宽扩展；同一字内的其他字节会保留。",
        "Range is widened to Microwire word width; other bytes in the same word are preserved.",
    ),
    (
        "XTW-5 Auto train 仅支持 SPI NOR 芯片",
        "XTW-5 Auto Train supports SPI NOR chips only",
    ),
    (
        "范围未对齐到擦除单元：同一擦除单元内、范围外的数据也会被擦除。",
        "Range is not aligned to an erase unit: data within the same erase unit but outside the range will also be erased.",
    ),
    (
        "SPI 自动训练失败：1.125 MHz 基准重复读取不一致",
        "SPI Auto Train failed: 1.125 MHz baseline repeated reads are inconsistent",
    ),
    (
        "preserve_outside=true（保留范围外数据）",
        "preserve_outside=true (preserve data outside the range)",
    ),
    (
        "写入后校验失败: 写入操作未完成，分段校验未覆盖全部写入范围",
        "Post-write verify failed: write did not complete; segmented verify did not cover the full range",
    ),
    (
        "复制后校验失败: 复制操作未完成，分段校验未覆盖全部写入范围",
        "Post-copy verify failed: copy did not complete; segmented verify did not cover the full range",
    ),
    (
        "正在恢复 XTW-5 SPI VCC 自动（跟随芯片元数据）",
        "Restoring automatic XTW-5 SPI VCC (follow chip metadata)",
    ),
    (
        "读出缓冲为只读；请切换到写入缓冲或点击右侧写入缓冲列后再编辑",
        "Read buffer is read-only; switch to the write buffer or click the right write-buffer column to edit",
    ),
    (
        "连接后自动探测: 读取 0x9F（SPI NOR/NAND）",
        "On-connect auto detect: read 0x9F (SPI NOR/NAND)",
    ),
    (
        "SPI NOR ID 不在数据库中，请手动选择或更新数据库",
        "SPI NOR ID is not in the database; select manually or update the database",
    ),
    (
        "SPI NOR 与 SPI NAND 均未匹配到数据库芯片",
        "Neither SPI NOR nor SPI NAND matched a database chip",
    ),
    (
        ".iap 固件包中未找到 iap.bin 条目",
        "iap.bin entry not found in .iap package",
    ),
    (
        "XTW-5 DWORD 图案检查范围长度必须是 4 的倍数",
        "XTW-5 DWORD pattern-check range length must be a multiple of 4",
    ),
    (
        "XTW-5 固件拒绝了原始 SPI 请求（通道或长度无效）",
        "XTW-5 firmware rejected the raw SPI request (invalid channel or length)",
    ),
    (
        "写入后校验通过: 分段校验完成，未计算整段读回 CRC32",
        "Post-write verify passed: segmented verify complete; whole-range readback CRC32 not computed",
    ),
    (
        "写后校验失败: 写入操作未完成，分段校验未覆盖全部写入范围",
        "Post-write verify failed: write did not complete; segmented verify did not cover the full range",
    ),
    (
        "图案值必须为 1-2 位十六进制字节（如 FF 或 AA）",
        "Pattern must be 1-2 hex digits for byte mode (e.g. FF or AA)",
    ),
    (
        "复制后校验通过: 分段校验完成，未计算整段读回 CRC32",
        "Post-copy verify passed: segmented verify complete; whole-range readback CRC32 not computed",
    ),
    (
        "检测到 24 EEPROM（无标准 ID，请手动选择型号）",
        "24-series EEPROM detected (no standard ID; select the model manually)",
    ),
    (
        "量产复制: 目标芯片与源芯片内容完全一致，未执行擦除或编程",
        "Production copy: destination already matches source; no erase or program performed",
    ),
    (
        "bundled IMSProg.Dat + 公开芯片资料",
        "bundled IMSProg.Dat + public chip data",
    ),
    (
        "写后校验通过: 分段校验完成，未计算整段读回 CRC32",
        "Post-write verify passed: segmented verify complete; whole-range readback CRC32 not computed",
    ),
    (
        "当前连接的编程器不是支持 SPI 自动训练的 XTW-5",
        "Connected programmer is not an XTW-5 with SPI Auto Train",
    ),
    (
        "自动探测: 未找到可用实机设备，回退到 Mock 模拟器",
        "Auto detect: no physical device found; falling back to Mock simulator",
    ),
    (
        "芯片检测: 读取 JEDEC ID（0x9F）并判断型号",
        "Chip detect: read JEDEC ID (0x9F) and match the model",
    ),
    (
        "请至少选择 ID 校验/擦除/查空/写入/校验 中的一项",
        "Select at least one of ID Check / Erase / Blank / Write / Verify",
    ),
    (
        "跳空写入完成；写入缓冲目标范围全为 0xFF，未修改芯片",
        "Skip-blank write complete; write buffer range is all 0xFF, chip not modified",
    ),
    (
        "JEDEC ID 不在数据库中，请手动选择或更新数据库",
        "JEDEC ID is not in the database; select manually or update the database",
    ),
    (
        ".iap 包中的 iap.bin 范围溢出",
        "iap.bin range overflow in .iap package",
    ),
    (
        "不是有效的 .iap 固件包（头部长度无效）",
        "Not a valid .iap firmware package (invalid header length)",
    ),
    (
        "不是有效的 .iap 固件包（文件头无效）",
        "Not a valid .iap firmware package (invalid header)",
    ),
    (
        "填充字节必须为单个十六进制字节（如 FF 或 0A）",
        "Fill byte must be a single hex byte (e.g. FF or 0A)",
    ),
    (
        "未发现 0x50..0x57 范围内的 I2C 器件",
        "No I2C device found in range 0x50..0x57",
    ),
    (
        "未发现设备（请确认驱动已绑定且与所选接口/驱动匹配）",
        "No device found (check that the driver is bound and matches the selected interface/driver)",
    ),
    (
        "读取 JEDEC ID（0x9F）并自动匹配芯片型号",
        "Read JEDEC ID (0x9F) and match the chip model",
    ),
    (
        "已取消切换到 18 MHz（保持原 SPI 速率）",
        "Switch to 18 MHz cancelled (keeping current SPI speed)",
    ),
    (
        "当前 XTW-5 连接不支持显式 SPI 通道选择",
        "The connected XTW-5 does not support explicit SPI channel selection",
    ),
    (
        "XTW-5 固件更新进行中，不能取消；请等待完成",
        "XTW-5 firmware update in progress; cannot cancel, please wait",
    ),
    (
        "已取消开启 XTW-5 读取翻倍：当前状态已变化",
        "XTW-5 Read Boost enable cancelled: state changed",
    ),
    (
        "已将读出缓冲完整复制到写入缓冲；读出缓冲保持不变",
        "Copied read buffer to write buffer; read buffer unchanged",
    ),
    (
        "未找到 XTW-5 (1a86:1001) 设备",
        "XTW-5 (1a86:1001) device not found",
    ),
    (
        "片内复制: 目标芯片已与源芯片内容一致，无需擦写",
        "Production copy: destination already matches source; no erase/write needed",
    ),
    (
        "量产（片内复制）目前仅支持 SPI NOR 芯片",
        "Production copy currently supports SPI NOR chips only",
    ),
    (
        "SPI1（通道 0） → SPI2（通道 1）",
        "SPI1 (channel 0) → SPI2 (channel 1)",
    ),
    (
        "SPI2（通道 1） → SPI1（通道 0）",
        "SPI2 (channel 1) → SPI1 (channel 0)",
    ),
    (
        "XTW-5 SPI 通道无效（仅支持 0/1）",
        "Invalid XTW-5 SPI channel (0/1 only)",
    ),
    (
        "检测到通道 0 与通道 1 均有芯片（双通道）",
        "Chips detected on both channel 0 and channel 1 (dual channel)",
    ),
    (
        "连接后自动探测: 芯片数据库未加载，保持未选择",
        "On-connect auto detect: chip database not loaded; keeping unselected",
    ),
    (
        "DWORD 检查要求范围长度为 4 的倍数。",
        "DWORD check requires a length divisible by 4.",
    ),
    (
        "当前编程器/固件不支持显式 SPI 通道选择",
        "Current programmer/firmware does not support explicit SPI channel selection",
    ),
    (
        "当前芯片为只读/不支持的协议，禁止擦除或写入",
        "Chip is read-only/unsupported; erase and write are disabled",
    ),
    (
        "DWORD 图案值不能超过 8 位十六进制",
        "DWORD pattern must be at most 8 hex digits",
    ),
    (
        "对 XTW-5 执行 SPI 速率自动训练",
        "Run XTW-5 SPI speed auto-training",
    ),
    (
        "提示: 没有新增差异，执行时不会修改芯片。",
        "Note: no new differences; the chip will not be modified.",
    ),
    (
        "数据库中没有可模拟的 SPI NOR 芯片",
        "No simulated SPI NOR chip in the database",
    ),
    (
        "无法获取 XTW-5 SPI 通道检测状态",
        "Cannot get XTW-5 SPI channel detection state",
    ),
    (
        "未覆盖（该范围尚未从芯片读取，未参与比对）",
        "Not covered (range not read from chip; not compared)",
    ),
    (
        "芯片位于 XTW-5 通道 1（SPI2）",
        "Chip is on XTW-5 channel 1 (SPI2)",
    ),
    (
        "芯片检测: 使用设备内置芯片检测并判断型号",
        "Chip detect: use the device's built-in detection and match the model",
    ),
    (
        "选择 XTW-5 固件更新包 (.iap)",
        "Select XTW-5 firmware package (.iap)",
    ),
    (
        "1-2 位十六进制，例如 FF / AA",
        "1-2 hex digits, e.g. FF / AA",
    ),
    (
        "已将 SFDP 参数应用到当前芯片描述。",
        "Applied SFDP parameters to the current chip description.",
    ),
    (
        "OmniProg-rs · 通用编程器",
        "OmniProg-rs · Universal Programmer",
    ),
    (
        "尚未连接编程器：连接后点击上方“读取”",
        "Not connected: connect and click Read above",
    ),
    (
        "当前编程器不支持 SPI VCC 覆盖",
        "Current programmer does not support SPI VCC override",
    ),
    (
        "当前芯片的安全寄存器配置不支持擦除命令",
        "This chip's security-register profile does not support erase",
    ),
    (
        "无法获取 XTW-5 SPI 通道状态",
        "Cannot get XTW-5 SPI channel state",
    ),
    (
        "等待 XTW-5 进入 BOOT 模式",
        "Waiting for XTW-5 to enter BOOT mode",
    ),
    (
        "连接后自动探测: 使用设备内置芯片检测",
        "On-connect auto detect: use device built-in chip detection",
    ),
    ("写入缓冲 · spare / OOB", "Write Buffer · Spare / OOB"),
    (
        "字节图案值必须为 1-2 位十六进制",
        "Byte pattern must be 1-2 hex digits",
    ),
    (
        "当前连接的编程器已不在线，已断开连接",
        "Programmer is no longer online; disconnected",
    ),
    (
        "等待芯片写完成超时（WIP 未清零）",
        "Timed out waiting for chip write completion (WIP not cleared)",
    ),
    (
        "后台操作进行中，暂时无法编辑缓冲区",
        "Operation in progress; buffer editing is temporarily disabled",
    ),
    (
        "当前编程器不支持 SPI 通道选择",
        "Current programmer does not support SPI channel selection",
    ),
    (
        "当前编程器不支持修改 SPI 速率",
        "Current programmer does not support SPI speed changes",
    ),
    (
        "当前芯片没有受支持的安全寄存器配置",
        "No supported security-register profile for this chip",
    ),
    (
        "按 DWORD（32 位小端）检查",
        "Check as little-endian DWORD (32-bit)",
    ),
    (
        "目标块内容已经一致，没有擦除或编程",
        "Destination block already matches; no erase or program needed",
    ),
    (
        "等待 XTW-5 重启进入应用固件",
        "Waiting for XTW-5 to reboot into application firmware",
    ),
    (
        "等待擦除完成超时（WIP 未清零）",
        "Timed out waiting for erase completion (WIP not cleared)",
    ),
    (
        "选区位于缓冲区末尾，没有可写入空间",
        "Selection is at the end of the buffer; no space to write",
    ),
    (
        "选区读取结果全为 0xFF（全空）",
        "Selected range is all 0xFF (blank)",
    ),
    (
        "XTW-5 固件更新后已重新连接",
        "XTW-5 reconnected after firmware update",
    ),
    (
        "全量差分完成；无差异，未修改芯片",
        "Full-range differential complete; no differences, chip not modified",
    ),
    (
        "单个字节，默认 FF，例如 0A",
        "Single byte, default FF, e.g. 0A",
    ),
    (
        "对芯片执行只读吞吐测试并显示速率",
        "Run a read-only throughput benchmark",
    ),
    (
        "已取消开启 XTW-5 读取翻倍",
        "XTW-5 Read Boost enable cancelled",
    ),
    ("已尝试 SPI NAND，无匹配", "Tried SPI NAND; no match"),
    (
        "当前连接的编程器不是 XTW-5",
        "Connected programmer is not an XTW-5",
    ),
    (
        "未检测到芯片（0x31 返回空）",
        "No chip detected (0x31 returned empty)",
    ),
    (
        "量产复制源通道与目标通道不能相同",
        "Production copy source and destination channels must differ",
    ),
    ("CH341A (WCH 驱动)", "CH341A (WCH)"),
    ("CH341A 1.8V 适配器", "CH341A 1.8V Adapter"),
    (
        "写入缓冲 · 可编辑（待写入）",
        "Write Buffer · Editable (pending)",
    ),
    (
        "切换XTW-5 SPI通道失败",
        "Failed to switch XTW-5 SPI channel",
    ),
    (
        "实时差分（按擦除单元分段读取）",
        "Realtime differential (read per erase unit)",
    ),
    (
        "已取消选择 XTW-5 固件包",
        "XTW-5 firmware selection cancelled",
    ),
    ("未检测到 SPI NOR 芯片", "No SPI NOR chip detected"),
    (
        "检测到编程器已拔出，已断开连接",
        "Programmer unplugged; disconnected",
    ),
    (
        "自动探测: 无匹配，保持未选择",
        "Auto detect: no match; keeping unselected",
    ),
    (
        "芯片检测: 无匹配，保持未选择",
        "Chip detection: no match; keeping unselected",
    ),
    (
        "读出缓冲 · 只读（来自芯片）",
        "Read Buffer · Read-only (from chip)",
    ),
    ("CH341A 3.3V 配置", "CH341A 3.3V Profile"),
    (
        "全量差分（复用完整读出基线）",
        "Full-range differential (reuse complete read baseline)",
    ),
    (
        "复制失败: 当前视图没有数据",
        "Copy failed: no data in current view",
    ),
    (
        "复制源通道与目标通道不能相同",
        "Source and destination channels must differ",
    ),
    (
        "安全寄存器尚未读取，无法编辑",
        "Read the security register before editing",
    ),
    ("已取消 XTW-5 固件更新", "XTW-5 firmware update cancelled"),
    ("快速校验 CRC32 不一致", "Fast verify CRC32 mismatch"),
    (
        "目标字已经一致，没有执行写入",
        "Destination word already matches; no write performed",
    ),
    (
        "自动写入步骤使用差分写入模式",
        "Auto write step uses Differential mode",
    ),
    (
        "（选择芯片后首次配置时生效）",
        " (applied on first configuration after selecting a chip)",
    ),
    ("查空通过（全为 0xFF）", "Blank check passed (all 0xFF)"),
    ("确认 XTW-5 固件更新", "Confirm XTW-5 Firmware Update"),
    ("设置 SPI VCC 失败", "Failed to set SPI VCC"),
    (
        "该芯片类型不提供标准 ID",
        "This chip family has no standard ID",
    ),
    ("（已通过 0x39 下发）", " (sent via 0x39)"),
    ("CH341A 5V 配置", "CH341A 5V Profile"),
    ("XTW-5 固件更新失败", "XTW-5 firmware update failed"),
    ("XTW-5 固件更新成功", "XTW-5 firmware update succeeded"),
    (
        "▸ 来源详情（点击展开）",
        "▸ Source details (click to expand)",
    ),
    (
        "▾ 来源详情（点击收起）",
        "▾ Source details (click to collapse)",
    ),
    ("型号 / 厂商 / 系列", "Model / Vendor / Series"),
    ("复制失败: 当前没有选区", "Copy failed: no selection"),
    (
        "安全寄存器没有可写入空间",
        "No writable space in security register",
    ),
    ("打开 CH341A 失败", "Failed to open CH341A"),
    ("没有检测到 SPI 芯片", "No SPI chip detected"),
    ("空白缓冲区 (0xFF)", "Empty buffer (0xFF)"),
    (
        "芯片容量为 0，无法测速",
        "Chip capacity is 0; cannot benchmark",
    ),
    (
        "芯片数据库缺少期望 ID",
        "Chip database is missing the expected ID",
    ),
    (" · 已修改（未写入）", " · Modified (not written)"),
    ("DWORD 图案值无效", "Invalid DWORD pattern"),
    ("SPI NOR 无响应", "SPI NOR is not responding"),
    ("写入前芯片仍处于忙状态", "Chip is still busy before write"),
    ("写入缓冲 · 主存储区", "Write Buffer · Main"),
    ("同 ID 别名补充: ", "Same-ID alias supplement: "),
    (
        "存在（当前版本未解析）",
        "Present (not parsed in this version)",
    ),
    (
        "安全寄存器当前不可编辑",
        "Security register is not editable",
    ),
    (
        "按芯片标称擦除时间估算",
        "Estimated from nominal chip erase time",
    ),
    ("擦除前芯片仍处于忙状态", "Chip is still busy before erase"),
    ("枚举 USB 总线失败", "Failed to enumerate USB buses"),
    ("枚举 USB 设备失败", "Failed to enumerate USB devices"),
    ("目标 RMW 差分写入", "Destination differential RMW write"),
    ("缓冲区不可用，无法写入", "Buffer unavailable; cannot write"),
    ("该芯片不提供标准 ID", "This chip has no standard ID"),
    ("通道 0 (SPI1)", "Ch 0 (SPI1)"),
    ("通道 1 (SPI2)", "Ch 1 (SPI2)"),
    ("XTW-5 固件更新", "XTW-5 Firmware Update"),
    ("写入缓冲 · 可编辑", "Write Buffer · Editable"),
    ("剪贴板中没有文本内容", "Clipboard contains no text"),
    ("固件报告芯片写入错误", "Firmware reported chip write error"),
    (
        "图案检查范围不能为空",
        "Pattern check range cannot be empty",
    ),
    ("填充字节 (HEX)", "Fill Byte (HEX)"),
    ("复制失败: 选区为空", "Copy failed: empty selection"),
    ("已取消选择备份文件夹", "Backup folder selection cancelled"),
    ("未发现 CH341A", "No CH341A found"),
    ("芯片检测: 唯一匹配", "Chip detection: unique match"),
    ("SFDP 读取失败", "SFDP read failed"),
    ("XTW-5 固件包", "XTW-5 Firmware"),
    ("修改SPI速率失败", "Failed to change SPI speed"),
    ("偏移 + 长度溢出", "Offset + length overflow"),
    ("偏移 / 长度 ⇄", "Offset / Length ⇄"),
    ("偏移超出缓冲区范围", "Offset out of buffer range"),
    ("写入安全寄存器失败", "Write security register failed"),
    ("分配剪贴板内存失败", "Failed to allocate clipboard memory"),
    ("加载文件到写入缓冲", "Load file into write buffer"),
    ("占用接口 0 失败", "Failed to claim interface 0"),
    ("同 ID 别名: ", "Same-ID alias: "),
    ("否（只读/不支持）", "No (read-only/unsupported)"),
    ("固件拒绝了擦除请求", "Firmware rejected the erase request"),
    ("图案值 (HEX)", "Pattern (HEX)"),
    ("填充长度不能为 0", "Fill length cannot be 0"),
    ("安全寄存器尚未读取", "Security register has not been read"),
    ("当前缓冲区不可编辑", "Current buffer is not editable"),
    ("执行跳空+差分写入", "Run Skip Blank + Differential"),
    ("操作: ID 校验", "Operation: ID Check"),
    ("擦除安全寄存器失败", "Erase security register failed"),
    ("无匹配，保持未选择", "No match; keeping unselected"),
    ("无法打开系统剪贴板", "Failed to open system clipboard"),
    ("模拟器不支持该芯片", "Simulator does not support this chip"),
    ("片上 ECC 字节", "ECC OOB bytes"),
    ("确认跳空+差分写入", "Confirm Skip Blank + Differential"),
    (
        "编程器会话尚未建立",
        "Programmer session is not established",
    ),
    ("芯片数据库加载失败", "Failed to load chip database"),
    ("范围或图案输入无效", "Invalid range or pattern value"),
    ("范围或字节输入无效", "Invalid range or byte value"),
    ("读出缓冲 · 只读", "Read Buffer · Read-only"),
    ("读取剪贴板文本失败", "Failed to read clipboard text"),
    ("读取安全寄存器失败", "Security register read failed"),
    ("起点 / 终点 ⇄", "Start / End ⇄"),
    ("还没有可保存的备份", "No backup available to save yet"),
    ("选择备份输出文件夹", "Choose backup folder"),
    ("锁定剪贴板内存失败", "Failed to lock clipboard memory"),
    ("I2C 探测失败", "I2C probe failed"),
    ("Mock 模拟器", "Mock Simulator"),
    ("USB 访问受阻", "USB access blocked"),
    ("XTWSPI训练", "XTW5 SPI Train"),
    ("XTWSPI通道", "XTW SPI Channel"),
    ("切换填充范围模式", "Toggle fill range mode"),
    ("固件报告擦除失败", "Firmware reported erase failure"),
    ("填充范围不能为空", "Fill range cannot be empty"),
    ("复制读出缓冲失败", "Failed to copy read buffer"),
    ("安全寄存器: 无", "Security registers: none"),
    ("接近硬件时序极限", "Near hardware timing limit"),
    ("文件夹对话框失败", "Folder dialog failed"),
    ("生成操作计划失败", "Failed to build operation plan"),
    ("终点必须大于起点", "End must be greater than start"),
    ("缓冲区校验结果:", "Buffer verify results:"),
    ("自动（跟随芯片）", "Auto (follow chip)"),
    ("设置写入翻倍失败", "Failed to set write boost"),
    ("设置读取翻倍失败", "Failed to set read boost"),
    ("读取目标芯片基线", "Read destination baseline"),
    ("量产（片内复制）", "Production Copy"),
    ("ID 校验失败", "ID Check Failed"),
    ("ID 校验跳过", "ID Check Skipped"),
    ("ID 校验通过", "ID Check Passed"),
    ("SFDP 参数", "SFDP Parameters"),
    ("SFDP 版本", "SFDP version"),
    ("SPI自动训练", "SPI Auto Train"),
    ("SPI训练失败", "SPI training failed"),
    ("SPI训练完成", "SPI training complete"),
    ("XTW固件更新", "XTW Firmware Update"),
    ("spare 区", "Spare"),
    ("二进制 BIN", "Binary BIN"),
    ("从读出缓冲复制", "Copy Read to Write"),
    ("保存选区到文件", "Save range to file"),
    ("写入剪贴板失败", "Failed to write clipboard"),
    ("写入后校验失败", "Post-write verify failed"),
    ("写入后校验通过", "Post-write verify passed"),
    ("写入安全寄存器", "Write Security Register"),
    ("创建缓冲区失败", "Failed to create buffer"),
    ("剪贴板内容为空", "Clipboard is empty"),
    ("剪贴板文本过大", "Clipboard text is too large"),
    ("厂商 / 型号", "Vendor / Model"),
    ("固件 / 镜像", "Firmware / Image"),
    ("复制后校验失败", "Post-copy verify failed"),
    ("复制后校验通过", "Post-copy verify passed"),
    ("字节图案值无效", "Invalid byte pattern"),
    ("安全寄存器为空", "Security register is empty"),
    ("尚未连接编程器", "Not connected to programmer"),
    ("已取消保存文件", "Save cancelled"),
    ("已取消图案检查", "Pattern check cancelled"),
    ("已取消选择文件", "File selection cancelled"),
    ("当前芯片不可写", "Chip is not writable"),
    ("接受风险并继续", "Accept Risk and Continue"),
    ("擦除安全寄存器", "Erase Security Register"),
    ("文件对话框失败", "File dialog failed"),
    ("检测 NAND", "Detect NAND"),
    ("清空剪贴板失败", "Failed to clear clipboard"),
    ("结果 / 详情", "Result / Details"),
    ("自动操作已中止", "Auto sequence aborted"),
    ("设备内容已擦除", "Device erased"),
    ("读取 ONFI", "Read ONFI"),
    ("读取 SFDP", "Read SFDP"),
    ("读取安全寄存器", "Read Security Register"),
    ("跳空+差分写入", "Skip Blank + Differential Write"),
    ("连接编程器失败", "Programmer connect failed"),
    ("长度不能为 0", "Length cannot be 0"),
    ("I2C 探测", "I2C Probe"),
    ("WCH 驱动", "WCH driver"),
    ("保存备份失败", "Backup save failed"),
    ("保存文件失败", "Save file failed"),
    ("偏移格式无效", "Invalid offset format"),
    ("公开芯片资料", "public chip data"),
    ("切换范围模式", "Toggle range mode"),
    ("加载文件失败", "Load file failed"),
    ("图案检查失败", "Pattern check failed"),
    ("坏块扫描失败", "Bad block scan failed"),
    ("填充写入缓冲", "Fill Write Buffer"),
    ("填充字节为空", "Fill byte is empty"),
    ("填充字节无效", "Invalid fill byte"),
    ("尚未选择芯片", "No chip selected"),
    ("已断开编程器", "Disconnected from programmer"),
    ("快速校验通过", "Fast verify passed"),
    ("总进度 --", "Overall --"),
    ("执行差分写入", "Run Differential Write"),
    ("执行跳空写入", "Run Skip Blank Write"),
    ("探测 I2C", "Probe I2C"),
    ("支持整片擦除", "Chip erase"),
    ("日志回到底部", "Scroll logs to bottom"),
    ("未校验/失败", "Not verified/failed"),
    ("枚举设备失败", "Device enumeration failed"),
    ("校验目标芯片", "Verify destination chip"),
    ("检测 NOR", "Detect NOR"),
    ("片上 ECC", "On-die ECC"),
    ("片内复制失败", "Production copy failed"),
    ("片内复制完成", "Production copy complete"),
    ("确认差分写入", "Confirm Differential Write"),
    ("确认跳空写入", "Confirm Skip Blank Write"),
    ("等待设备重启", "Waiting for device reboot"),
    ("结果: 匹配", "Result: matched"),
    ("缓冲区不可用", "Buffer unavailable"),
    ("自动探测完成", "Auto detection complete"),
    ("自动操作完成", "Auto sequence complete"),
    ("芯片检测失败", "Chip detection failed"),
    ("设备地址掩码", "Device address mask"),
    ("详情回到底部", "Scroll details to bottom"),
    ("请先选择芯片", "Select a chip first"),
    ("起点格式无效", "Invalid start format"),
    ("选择芯片失败", "Chip selection failed"),
    ("量产复制方向", "Copy Direction"),
    ("量产片内复制", "Production Copy"),
    ("ID 校验", "ID Check"),
    ("写入后校验", "Post-write verify"),
    ("写入固件中", "Flashing firmware"),
    ("切换到中文", "Switch to Chinese"),
    ("切换到英文", "Switch to English"),
    ("切换缓冲区", "Switch buffer"),
    ("图案检查值", "Pattern value"),
    ("填充...", "Fill..."),
    ("字地址字节", "Address bytes"),
    ("安全寄存器", "Security Register"),
    ("已取消填充", "Fill cancelled"),
    ("已取消操作", "Operation cancelled"),
    ("总进度信息", "Overall progress"),
    ("扇区映射表", "Sector map"),
    ("插入粘贴到", "Paste insert at"),
    ("未发现坏块", "No bad blocks found"),
    ("未发现设备", "No device found"),
    ("未找到设备", "No device found"),
    ("校验固件中", "Verifying firmware"),
    ("正在取消…", "Cancelling..."),
    ("缓冲区为空", "Buffer is empty"),
    ("覆盖粘贴到", "Paste overwrite at"),
    ("设备已就绪", "Device ready"),
    ("设备已断开", "Device disconnected"),
    ("请选择芯片", "Select a chip"),
    ("读出→写入", "Read→Write"),
    ("读取备份中", "Reading backup"),
    ("读取源芯片", "Read source chip"),
    ("驱动未就绪", "Driver not ready"),
    ("高地址映射", "High address mapping"),
    ("3 字节", "3 bytes"),
    ("RMW段", "RMW segment"),
    ("↓ 最新", "↓ Latest"),
    ("主存储区", "Main"),
    ("保存选区", "Save"),
    ("全部类型", "All Types"),
    ("写入失败", "Write failed"),
    ("写入完成", "Write complete"),
    ("写入缓冲", "Write Buffer"),
    ("写入翻倍", "Write Boost"),
    ("写后校验", "Verify"),
    ("加载文件", "Load"),
    ("发现设备", "Devices found"),
    ("唯一匹配", "Unique match"),
    ("固件更新", "Firmware"),
    ("图案检查", "Pattern"),
    ("地址位数", "Address bits"),
    ("地址宽度", "Address width"),
    ("坏块扫描", "Bad Block Scan"),
    ("填充失败", "Fill failed"),
    ("填充字节", "Fill Byte"),
    ("填充范围", "Fill Range"),
    ("复制失败", "Copy failed"),
    ("导出备份", "Backup"),
    ("差分写入", "Differential"),
    ("开始刷写", "Flash"),
    ("开始自动", "Start Auto"),
    ("快速图案", "Fast pattern"),
    ("快速查空", "Fast blank"),
    ("快速校验", "Fast verify"),
    ("手动编辑", "Manual edit"),
    ("执行写入", "Run Write"),
    ("执行擦除", "Run Erase"),
    ("扫描坏块", "Scan Bad Blocks"),
    ("探测跳过", "Probe skipped"),
    ("插入粘贴", "Paste Insert"),
    ("操作日志", "Log"),
    ("操作选项", "Options"),
    ("擦除失败", "Erase failed"),
    ("擦除完成", "Erase complete"),
    ("擦除指令", "Erase commands"),
    ("擦除映射", "Erase map"),
    ("擦除语义", "Erase semantics"),
    ("数值为空", "Value is empty"),
    ("暂无日志", "No logs"),
    ("未知板型", "Unknown profile"),
    ("未知通道", "Unknown channel"),
    ("来源详情", "Source Details"),
    ("查空失败", "Blank check failed"),
    ("查空通过", "Blank check passed"),
    ("校验失败", "Verify failed"),
    ("校验通过", "Verify passed"),
    ("检测失败", "Detection failed"),
    ("正在保存", "Saving"),
    ("正在写入", "Writing"),
    ("正在切换", "Switching"),
    ("正在加载", "Loading"),
    ("正在取消", "Cancelling"),
    ("正在恢复", "Restoring"),
    ("正在擦除", "Erasing"),
    ("正在查空", "Blank checking"),
    ("正在校验", "Verifying"),
    ("正在检测", "Detecting"),
    ("正在设置", "Setting"),
    ("正在读取", "Reading"),
    ("每块页数", "Pages per block"),
    ("测速失败", "Benchmark failed"),
    ("测速完成", "Benchmark complete"),
    ("片内复制", "Production copy"),
    ("确认写入", "Confirm Write"),
    ("确认擦除", "Confirm Erase"),
    ("等待芯片", "Waiting for chip"),
    ("等待设备", "Waiting for device"),
    ("粘贴失败", "Paste failed"),
    ("编辑失败", "Edit failed"),
    ("自动探测", "Auto Detect"),
    ("自动操作", "Auto Sequence"),
    ("自动训练", "Auto Train"),
    ("自动选择", "Auto"),
    ("芯片信息", "Chip Info"),
    ("芯片名称", "Chip Name"),
    ("芯片型号", "Chip Model"),
    ("芯片检测", "Detect Chip"),
    ("范围无效", "Invalid range"),
    ("读写范围", "Range"),
    ("读出缓冲", "Read Buffer"),
    ("读取失败", "Read failed"),
    ("读取完成", "Read complete"),
    ("读取翻倍", "Read Boost"),
    ("跳空写入", "Skip Blank Write"),
    ("跳转失败", "Jump failed"),
    ("跳转视图", "Jump"),
    ("量产复制", "Copy"),
    ("预览计划", "Preview"),
    ("1 条", "1 entry"),
    ("不匹配", "mismatch"),
    ("不可用", "unavailable"),
    ("不存在", "None"),
    ("不支持", "Unsupported"),
    ("写入中", "Writing"),
    ("分进度", "Operation progress"),
    ("参数头", "Parameter headers"),
    ("块大小", "Block size"),
    ("复制中", "Copying"),
    ("字组织", "Word organization"),
    ("已保存", "Saved"),
    ("已写入", "Written"),
    ("已取消", "cancelled"),
    ("已擦除", "Erased"),
    ("已读取", "Read"),
    ("已连接", "Connected"),
    ("并校验", "and verify"),
    ("总进度", "Overall"),
    ("擦除中", "Erasing"),
    ("有芯片", "Chip detected"),
    ("未发现", "Not found"),
    ("未连接", "Disconnected"),
    ("查空中", "Blank checking"),
    ("校验中", "Verifying"),
    ("检测中", "Detecting"),
    ("读取中", "Reading"),
    ("页大小", "Page size"),
    ("中止", "aborted"),
    ("保存", "Save"),
    ("偏移", "Offset"),
    ("停止", "Stop"),
    ("全选", "Select All"),
    ("关闭", "Off"),
    ("写入", "Write"),
    ("刷新", "Refresh"),
    ("匹配", "Match"),
    ("厂商", "Vendor"),
    ("发现", "Found"),
    ("取消", "Cancel"),
    ("可写", "Writable"),
    ("地址", "Address"),
    ("坏块", "Blocks"),
    ("型号", "Model"),
    ("填充", "Fill"),
    ("复制", "Copy"),
    ("失败", "failed"),
    ("字宽", "Word width"),
    ("字节", "bytes"),
    ("完成", "complete"),
    ("容量", "Capacity"),
    ("密度", "Density"),
    ("尚未", "not yet"),
    ("就绪", "Ready"),
    ("开启", "On"),
    ("成功", "success"),
    ("打开", "Open"),
    ("拒绝", "refused"),
    ("接口", "Interface"),
    ("提示", "Note"),
    ("操作", "Operation"),
    ("擦除", "Erase"),
    ("支持", "Supported"),
    ("数据", "Data"),
    ("整片", "Full"),
    ("文件", "file"),
    ("断开", "Disconnect"),
    ("无效", "invalid"),
    ("无法", "cannot"),
    ("未知", "Unknown"),
    ("来源", "Sources"),
    ("板型", "Profile"),
    ("查找", "Search"),
    ("查空", "Blank"),
    ("校验", "Verify"),
    ("检查", "Check"),
    ("正在", ""),
    ("测速", "Benchmark"),
    ("电压", "Voltage"),
    ("目录", "directory"),
    ("类型", "Type"),
    ("粘贴", "Paste"),
    ("系列", "Family"),
    ("终点", "End"),
    ("结果", "Result"),
    ("编辑", "Edit"),
    ("置顶", "Pin"),
    ("自动", "Auto"),
    ("范围", "Range"),
    ("覆盖", "Overwrite"),
    ("警告", "Warning"),
    ("设备", "Device"),
    ("读出", "Read"),
    ("读取", "Read"),
    ("起始", "Start"),
    ("起点", "Start"),
    ("超时", "timeout"),
    ("跳空", "Skip Blank"),
    ("跳过", "Skipped"),
    ("连接", "Connect"),
    ("通过", "passed"),
    ("通道", "Channel"),
    ("速率", "Rate"),
    ("错误", "error"),
    ("长度", "Length"),
    ("否", "No"),
    ("块", "block"),
    ("无", "None"),
    ("是", "Yes"),
    ("段", "runs"),
    ("页", "page"),
    ("Pattern (HEX)", "Pattern (HEX)"),
    ("Pattern 填充", "Pattern Fill"),
    ("Pattern 填充 ({})", "Pattern fill ({})"),
    ("Pattern 填充失败", "Pattern fill failed"),
    (
        "Pattern 填充完成；读/写缓冲保持不变；读出缓冲该范围已失效，可点击读取刷新",
        "Pattern fill completed; read/write buffers are unchanged; the read-buffer range is now stale—click Read to refresh",
    ),
    (
        "Pattern 填充范围不能为空",
        "Pattern fill range cannot be empty",
    ),
    (
        "Pattern 输入无效：请输入 1-64 字节十六进制，例如 FF、AA55 或 AA 55 55 AA。",
        "Invalid pattern: enter 1-64 bytes in hex, e.g. FF, AA55, or AA 55 55 AA.",
    ),
    (
        "Pattern 字节必须为 1-2 位十六进制: {token}",
        "Pattern bytes must be 1-2 hex digits each: {token}",
    ),
    ("Pattern 不能为空", "Pattern cannot be empty"),
    (
        "Pattern 长度必须为 1-64 字节",
        "Pattern length must be 1-64 bytes",
    ),
    (
        "1-64 字节循环写入，例如 FF、AA55 或 AA 55 55 AA（0x 前缀可选）",
        "1-64 bytes repeated in a loop, e.g. FF, AA55, or AA 55 55 AA (0x prefix optional)",
    ),
    ("写入完成（Pattern 填充）", "Write complete (Pattern fill)"),
    ("已取消 Pattern 填充", "Pattern fill cancelled"),
    (
        "左键执行擦除；右键打开跳空擦除 / Pattern 填充",
        "Left-click to erase; right-click opens Skip Blank Erase / Pattern Fill",
    ),
    (
        "填充范围默认取当前缓冲区选区；也可在此修改。Pattern 从起点开始循环写入，范围外数据自动保留。",
        "The fill range defaults to the current buffer selection; edit it here. The pattern repeats from the start and bytes outside the range are preserved automatically.",
    ),
    (
        "检查范围默认取当前缓冲区选区；也可在此修改（支持 0x 十六进制、十进制及 KiB / MiB 单位）。",
        "The check range defaults to the current buffer selection; edit it here (supports hex 0x, decimal, and KiB / MiB units).",
    ),
    (
        "无效的 Pattern 字节: {token}",
        "Invalid pattern byte: {token}",
    ),
    ("无法填充：{err}", "Cannot fill: {err}"),
    ("无法检查：{err}", "Cannot check: {err}"),
    (
        "自定义 Pattern 填充：范围 0x{:X}..0x{:X}，{} 字节循环图案",
        "Custom pattern fill: range 0x{:X}..0x{:X}, {} byte repeating pattern",
    ),
    (
        "将写入 0x{:X}..0x{:X}（{} 字节）：循环填充 {}（{} 字节图案），差分 RMW 保留范围外数据。",
        "Will write 0x{:X}..0x{:X} ({} bytes): repeating pattern {} ({} byte pattern); differential RMW preserves data outside the range.",
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_ui_labels_translate() {
        assert_eq!(tr_in(Language::Zh, "接口"), "接口");
        assert_eq!(tr_in(Language::En, "接口"), "Interface");
        assert_eq!(tr_in(Language::En, "自动探测"), "Auto Detect");
        assert_eq!(tr_in(Language::En, "跳空"), "Skip Blank");
        assert_eq!(
            tr_in(Language::En, "芯片容量小于现有缓冲"),
            "Chip Capacity Smaller Than Existing Buffers"
        );
        assert_eq!(tr_in(Language::En, "保留前半部分"), "Keep First Part");
        assert_eq!(tr_in(Language::En, "清空双缓冲"), "Clear Both Buffers");
        assert_eq!(
            text_in(
                Language::En,
                "芯片容量增大: 4 KiB → 8 KiB，已在读取/写入缓冲末尾补 0xFF"
            ),
            "Chip capacity increased: 4 KiB → 8 KiB; read/write buffers padded with 0xFF at the end"
        );
    }

    #[test]
    fn formatted_logs_translate_through_templates() {
        let line = "安全寄存器 1 读取完成: 地址 0x001000, 256 B, CRC32=0x12345678, 12 ms";
        assert_eq!(
            text_in(Language::En, line),
            "Security Register 1 read complete: address 0x001000, 256 B, CRC32=0x12345678, 12 ms"
        );
        let line = "读取: 18 MHz   写入: 18 MHz   擦除: 18 MHz";
        assert_eq!(
            text_in(Language::En, line),
            "Read: 18 MHz   Write: 18 MHz   Erase: 18 MHz"
        );
    }

    #[test]
    fn multiline_security_register_log_translates() {
        let line = "地址: 0x001000\n大小: 256 B\n耗时: 12 ms\n安全寄存器 1 已读取，数据已显示在 HEX 预览的“安全寄存器 1”页签。";
        let translated = text_in(Language::En, line);
        assert!(translated.contains("Address: 0x001000\nSize: 256 B\nTime: 12 ms"));
        assert!(translated.contains("Security Register 1 Read"));
    }

    #[test]
    fn composite_hints_fall_back_through_phrases() {
        let line = "读取失败: 数值为空";
        let translated = text_in(Language::En, line);
        assert_eq!(translated, "Read failed: Value is empty");
    }

    #[test]
    fn multiline_report_block_translates_every_line() {
        let block = "类型: 读取   范围: 0x0 - 0x800000 (8.00 MiB)\n耗时: 2 ms   有效吞吐: 4096000.0 KiB/s\n读取: 8.00 MiB   写入: 0 B   擦除: 0 B\nUSB 传输: 0 次   OUT 512 B   IN 8388608 B   延时 0 ms\n校验: 未校验/失败   跳过未变单元: 0\n读出缓冲已更新为芯片读取结果（CRC32=0x149FAB57），写入缓冲保持不变";
        let translated = translated_block_in(Language::En, block);
        assert!(translated.contains("Type: Read"));
        assert!(translated.contains("Time: 2 ms   Effective throughput: 4096000.0 KiB/s"));
        assert!(translated.contains("USB transfers: 0   OUT 512 B   IN 8388608 B   delay 0 ms"));
        assert!(translated.contains("Verify: Not verified/failed   Skipped unchanged units: 0"));
        assert!(
            translated.contains(
                "Read buffer updated from chip (CRC32=0x149FAB57); write buffer unchanged"
            )
        );
        assert!(!needs_translation(&translated), "{translated}");
    }

    #[test]
    fn chinese_and_plain_ascii_stay_borrowed() {
        assert!(matches!(
            text_in(Language::Zh, "读取完成"),
            Cow::Borrowed(_)
        ));
        assert!(matches!(
            text_in(Language::En, "EF 40 17"),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn xtw3_details_and_detection_notes_translate() {
        assert_eq!(
            text_in(
                Language::En,
                "USB 大容量存储 · F:\\ · 固件 XTW-0.1.2.3 · 序列号 100-006-841-481"
            ),
            "USB mass storage · F:\\ · firmware XTW-0.1.2.3 · serial 100-006-841-481"
        );
        assert_eq!(
            text_in(Language::En, "USB 大容量存储 · F:\\ (YGSDTR)"),
            "USB mass storage · F:\\ (YGSDTR)"
        );
        assert_eq!(
            text_in(Language::En, "未检测到芯片（XTW-3 0x31 返回空检测结果）"),
            "No chip detected (XTW-3 0x31 returned an empty detection result)"
        );
        assert_eq!(
            text_in(
                Language::En,
                "未检测到芯片（XTW-3 0x31 原始结果 ID=0x00000000, flags=0x00/0x00）"
            ),
            "No chip detected (XTW-3 0x31 raw result ID=0x00000000, flags=0x00/0x00)"
        );
        assert_eq!(
            text_in(
                Language::En,
                "自动探测 XTW-3 (U盘模式): 发现设备 #0 XTW-3 — USB 大容量存储 · F:\\ (YGSDTR)"
            ),
            "Auto Detect XTW-3 (USB Drive): found device #0 XTW-3 — USB mass storage · F:\\ (YGSDTR)"
        );
    }

    #[test]
    fn xtw3_hardware_detail_translates() {
        assert_eq!(
            text_in(
                Language::En,
                "USB 大容量存储 · F:\\ · 硬件 XV-010 · 固件 XTW-0.1.2.3 · 序列号 100-006-841-481"
            ),
            "USB mass storage · F:\\ · Hardware XV-010 · firmware XTW-0.1.2.3 · serial 100-006-841-481"
        );
    }

    #[test]
    fn xtw3_firmware_update_ui_strings_translate() {
        assert_eq!(
            text_in(Language::En, "选择 XTW-3 固件更新包 (.iap)"),
            "Select XTW-3 firmware package (.iap)"
        );
        assert_eq!(
            text_in(
                Language::En,
                "固件更新文件必须使用 .iap 扩展名: C:\\fw\\iap.bin"
            ),
            "Firmware update file must use the .iap extension: C:\\fw\\iap.bin"
        );
        assert_eq!(
            text_in(Language::En, "XTW-3 固件更新失败: boom"),
            "XTW-3 firmware update failed: boom"
        );
        let dialog = "将通过 XTW-3 BOOT 模式刷写固件包：\n\nC:\\fw\\iap.bin\n\n刷写期间请勿断电或拔出 USB；否则烧录器可能无法恢复。完成后设备会自动重启并重新连接。\n只有点击“开始刷写”才会进入 BOOT 模式并写入；点击“取消”不会发送任何命令或写入设备。";
        let translated = text_in(Language::En, dialog);
        assert!(translated.contains("The XTW-3 BOOT flow will flash the firmware package:"));
        assert!(translated.contains("Only clicking Flash enters BOOT mode and writes"));
        let log = "读取 XTW-3 固件文件 C:\\fw\\iap.bin 失败: access denied";
        let translated = text_in(Language::En, log);
        assert_eq!(
            translated,
            "Failed to read XTW-3 firmware file C:\\fw\\iap.bin: access denied"
        );
    }

    #[test]
    fn ezp2025_host_extension_strings_translate() {
        assert_eq!(text_in(Language::En, "单字节"), "Byte");
        assert_eq!(text_in(Language::En, "熔丝数据 (HEX)"), "Fuse Data (HEX)");
        assert_eq!(text_in(Language::En, "自动烧录"), "Auto Burn");
        assert_eq!(text_in(Language::En, "EZP2025 参数"), "EZP2025 Parameters");
        assert_eq!(text_in(Language::En, "关闭窗口"), "Close");
        assert_eq!(
            text_in(
                Language::En,
                "自动顺序：ID 校验 → 序列号 → 擦除 → 查空 → 写入 → 校验 → 熔丝/加密位"
            ),
            "Auto order: ID Check → Serial → Erase → Blank → Write → Verify → Fuse/Lock"
        );
    }

    #[test]
    fn background_write_notification_translates() {
        assert_eq!(
            text_in(Language::En, "刷写完成 · W25Q256FV"),
            "Flashing complete · W25Q256FV"
        );
        assert_eq!(
            text_in(Language::En, "刷写失败 · W25Q256FV"),
            "Flashing failed · W25Q256FV"
        );
        let body = "芯片: W25Q256FV · 32.00 MiB\n镜像: firmware.bin\nCRC32=0x12345678\n校验通过\n总耗时: 1.2 s";
        assert_eq!(
            text_in(Language::En, body),
            "Chip: W25Q256FV · 32.00 MiB\nImage: firmware.bin\nCRC32=0x12345678\nVerify passed\nTotal time: 1.2 s"
        );
        assert_eq!(text_in(Language::En, "未校验"), "Not verified");
    }

    #[test]
    fn pattern_fill_strings_translate() {
        assert_eq!(text_in(Language::En, "Pattern 填充"), "Pattern Fill");
        assert_eq!(
            text_in(
                Language::En,
                "将写入 0x10..0x30（32 字节）：循环填充 AA 55（2 字节图案），差分 RMW 保留范围外数据。"
            ),
            "Will write 0x10..0x30 (32 bytes): repeating pattern AA 55 (2 byte pattern); differential RMW preserves data outside the range."
        );
        assert_eq!(
            text_in(
                Language::En,
                "自定义 Pattern 填充：范围 0x10..0x30，2 字节循环图案"
            ),
            "Custom pattern fill: range 0x10..0x30, 2 byte repeating pattern"
        );
    }

    #[test]
    fn spi_mode_strings_translate() {
        assert_eq!(
            text_in(
                Language::En,
                "CH347 SPI 模式已设置为 Mode 3（CPOL=1, CPHA=1）: 成功"
            ),
            "CH347 SPI mode set to Mode 3 (CPOL=1, CPHA=1): success"
        );
        assert_eq!(
            text_in(Language::En, "正在切换 CH347 SPI 模式: Mode 1"),
            "Switching CH347 SPI mode: Mode 1"
        );
        assert_eq!(
            text_in(Language::En, "已选择 CH347 SPI 模式 Mode 2，连接后应用"),
            "Selected CH347 SPI mode Mode 2; it will be applied on connect"
        );
        assert_eq!(
            text_in(Language::En, "CH347 SPI 模式 3 警告"),
            "CH347 SPI Mode 3 Warning"
        );
        assert_eq!(
            text_in(
                Language::En,
                "选择 Mode 3（CPOL=1, CPHA=1）后，CH347T 实测可能破坏写入：当写命令或页编程的最后一个 MOSI 字节最低位为 1 时，写入可能被丢弃或出错，导致擦除状态异常、查空失败或校验不通过。\n\n大多数 SPI NOR 芯片同时支持 Mode 0 和 Mode 3；请优先使用默认的 Mode 0。仅在确认目标芯片或接线需要使用 Mode 3 且已备份数据时继续。\n\n点击“接受风险并继续”将立即把当前 CH347 切换为 Mode 3；点击“取消”保持原 SPI 模式。"
            ),
            "Mode 3 (CPOL=1, CPHA=1) can corrupt writes on CH347T: when the last MOSI byte of a write command or page program has LSB=1, the write may be dropped or corrupted, causing abnormal erase status, failed blank checks, or failed verification.\n\nMost SPI NOR chips support both Mode 0 and Mode 3; prefer the default Mode 0. Continue only when the target chip or wiring requires Mode 3 and you have backed up the data.\n\nClick 'Accept Risk and Continue' to immediately switch the current CH347 to Mode 3; click 'Cancel' to keep the previous SPI mode."
        );
        assert_eq!(
            text_in(Language::En, "设置SPI模式失败"),
            "Failed to set SPI mode"
        );
        assert_eq!(text_in(Language::En, "SPI模式"), "SPI Mode");
        assert_eq!(
            text_in(
                Language::En,
                "SPI 模式由 CPOL（时钟空闲电平）和 CPHA（采样边沿）决定：Mode 0 = CPOL 0 / CPHA 0（默认，最通用）；Mode 1 = CPOL 0 / CPHA 1；Mode 2 = CPOL 1 / CPHA 0；Mode 3 = CPOL 1 / CPHA 1（CH347T 上部分写操作可能异常）。SPI NOR 通常兼容 Mode 0 和 Mode 3。"
            ),
            "SPI mode is set by CPOL (clock idle level) and CPHA (sampling edge): Mode 0 = CPOL 0 / CPHA 0 (default, most compatible); Mode 1 = CPOL 0 / CPHA 1; Mode 2 = CPOL 1 / CPHA 0; Mode 3 = CPOL 1 / CPHA 1 (some CH347T writes can fail). SPI NOR normally supports Mode 0 and Mode 3."
        );
    }

    #[test]
    fn skip_blank_erase_strings_translate() {
        assert_eq!(tr_in(Language::En, "跳空擦除"), "Skip Blank Erase");
        assert_eq!(
            text_in(Language::En, "W25Q256FV: 跳空擦除目前仅支持 SPI NOR 芯片"),
            "W25Q256FV: Skip Blank Erase currently supports SPI NOR chips only"
        );
        assert_eq!(
            text_in(
                Language::En,
                "跳空擦除：读取后跳过 3 个空白擦除单元（12.00 KiB），擦除 1 个非空擦除单元（4.00 KiB）"
            ),
            "Skip-blank erase: skipped 3 blank erase unit(s) (12.00 KiB) after reading; erased 1 non-blank erase unit(s) (4.00 KiB)"
        );
        assert_eq!(
            text_in(
                Language::En,
                "跳空擦除：读取后检测到 1 个非空擦除单元（4.00 KiB），当前编程器不支持按擦除单元局部擦除，将执行原范围擦除"
            ),
            "Skip-blank erase: detected 1 non-blank erase unit(s) (4.00 KiB) after reading; this programmer does not support per-unit erase, so the original range erase will run"
        );
        assert_eq!(
            text_in(Language::En, "跳空擦除跳过: 1 个擦除单元（4.00 KiB）"),
            "Skip-blank erase skipped: 1 erase unit(s) (4.00 KiB)"
        );
        assert_eq!(
            text_in(Language::En, "确认跳空擦除"),
            "Confirm Skip Blank Erase"
        );
        assert_eq!(
            tr_in(
                Language::En,
                "左键执行擦除；右键打开跳空擦除 / Pattern 填充"
            ),
            "Left-click to erase; right-click opens Skip Blank Erase / Pattern Fill"
        );
    }

    #[test]
    fn spi_training_logs_translate() {
        assert_eq!(
            text_in(
                Language::En,
                "SPI 自动训练: 基准 1.875 MHz，在芯片 8 个等分分区查找 4096 字节非 FF 参考段"
            ),
            "SPI Auto Train: 1.875 MHz baseline, scanning the chip's 8 equal partitions for a 4096 byte non-FF reference range"
        );
        assert_eq!(
            text_in(
                Language::En,
                "SPI 自动训练失败：芯片 8 个等分分区内未找到非 FF 参考段"
            ),
            "SPI Auto Train failed: no non-FF reference range found in the chip's 8 equal partitions"
        );
        assert_eq!(
            text_in(Language::En, "W25Q256FV: 芯片容量为 0，无法建立训练参考段"),
            "W25Q256FV: chip capacity is 0; cannot build a training reference range"
        );
        assert_eq!(
            text_in(Language::En, "SPI 训练 30 MHz: 通过（48/48 次读回一致）"),
            "SPI training 30 MHz: passed (48/48 matching reads)"
        );
        assert_eq!(
            text_in(
                Language::En,
                "SPI 训练 60 MHz: 失败（第 12 次读回与 1.875 MHz 基准不一致（参考段 0x404000）），继续测试下一档"
            ),
            "SPI training 60 MHz: failed (Read attempt 12 does not match the 1.875 MHz baseline (reference block 0x404000)); continuing to the next step"
        );
        assert_eq!(
            text_in(
                Language::En,
                "第 7 次 36 MHz 读回与 1.125 MHz 基准不一致（参考段 0x8000）"
            ),
            "36 MHz read attempt 7 does not match the 1.125 MHz baseline (reference block 0x8000)"
        );
    }

    #[test]
    fn ch347_boost_strings_translate() {
        assert_eq!(
            text_in(Language::En, "CH347 写入 SPI 翻倍: 开启"),
            "CH347 write SPI boost: On"
        );
        assert_eq!(
            text_in(Language::En, "CH347 读取 SPI 翻倍: 关闭"),
            "CH347 read SPI boost: Off"
        );
        assert_eq!(
            text_in(
                Language::En,
                "SPI 训练 60 MHz（30 MHz + 读取翻倍）: 通过（44/44 次读回一致）"
            ),
            "SPI training 60 MHz (30 MHz + Read Boost): passed (44/44 matching reads)"
        );
        assert_eq!(
            text_in(
                Language::En,
                "SPI 训练 60 MHz（30 MHz + 读取翻倍）: 失败（第 1 次 60 MHz 读回与 1.875 MHz 基准不一致（参考段 0x3000）），使用 30 MHz 基础挡位"
            ),
            "SPI training 60 MHz (30 MHz + Read Boost): failed (60 MHz read attempt 1 does not match the 1.875 MHz baseline (reference block 0x3000)); using 30 MHz baseline"
        );
        assert_eq!(
            text_in(
                Language::En,
                "SPI 训练 60 MHz（30 MHz + 读取翻倍）: 失败（第 1 次 60 MHz 读回与 30 MHz 基础读取不一致（偏移 0xCA002）），使用 30 MHz 基础挡位"
            ),
            "SPI training 60 MHz (30 MHz + Read Boost): failed (60 MHz read attempt 1 differs from the 30 MHz baseline read (offset 0xCA002)); using 30 MHz baseline"
        );
        assert_eq!(
            text_in(
                Language::En,
                "SPI 自动训练完成: 最高稳定配置 30 MHz + 读取翻倍（60 MHz），已自动选择"
            ),
            "SPI Auto Train complete: highest stable mode 30 MHz + Read Boost (60 MHz), selected automatically"
        );
        assert_eq!(
            tr_in(
                Language::En,
                "在数据读取阶段将 SPI 时钟升一档（2×，例如 30 MHz → 60 MHz）；CH347T 在 60 MHz 读取时可能偶发采样误码，建议先运行自动训练验证"
            ),
            "Step the SPI clock up one step (2x, e.g. 30 MHz -> 60 MHz) during data reads; CH347T 60 MHz reads can show sporadic sampling errors, so run Auto Train first"
        );
    }

    #[test]
    fn entries_table_is_sorted_for_binary_search() {
        assert!(
            ENTRIES.windows(2).all(|pair| pair[0].0 < pair[1].0),
            "ENTRIES must remain sorted by Chinese key"
        );
    }
}
