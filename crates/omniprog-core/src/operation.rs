// SPDX-License-Identifier: GPL-3.0-or-later
//! Operations engine: range validation, backup capture, planning, execution,
//! verification and structured reports. All hardware access goes through the
//! transaction-level `Programmer` trait.

use crate::buffer::{DualBuffer, ReadBuffer};
use crate::bus::{
    BusStats, MemoryPattern, Programmer, ProgrammerInfo, SocketMode, SocketState,
    SpiChannelSetting, SpiChannelState, SpiMode, SpiSpeed, SpiTrainingResult, SpiVcc,
    spi_channel_label,
};
use crate::control::{CancelToken, Phase, Progress};
use crate::database::ChipDatabase;
use crate::error::{Error, Result};
use crate::model::{ChipFamily, ChipGeometry, ChipSpec};
use crate::plan::{PlanMode, PlanPreview};
use crate::protocols::i2c_eeprom::I2cEeprom;
use crate::protocols::microwire::Microwire;
use crate::protocols::spi_nand::{NandPage, SpiNand};
use crate::protocols::spi_nor::{PageProgram, SpiNor};
use crate::range::ByteRange;
use crate::sfdp::Sfdp;
use serde::{Deserialize, Serialize};
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OperationKind {
    Read,
    Write,
    Erase,
    Verify,
    BlankCheck,
    PatternCheck,
    Copy,
}

impl OperationKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Erase => "erase",
            Self::Verify => "verify",
            Self::BlankCheck => "blank check",
            Self::PatternCheck => "pattern check",
            Self::Copy => "copy",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum WriteMode {
    /// Write every byte in the requested range using the write buffer.
    #[default]
    Full,
    /// Compare the write buffer with the read-buffer snapshot and only touch
    /// erase units/pages/words/blocks that contain differences.
    Differential,
}

/// Strategy automatically selected for a differential write.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DifferentialMode {
    /// The read buffer already covers the whole target range: reuse that
    /// baseline, fill untouched write bytes from it, diff the whole range once
    /// and touch only the changed hardware clusters (全量差分).
    FullRange,
    /// The read buffer does not cover the whole target range: split on
    /// erase-unit boundaries and per segment read -> fill untouched write
    /// bytes -> diff -> modify changed clusters (实时差分).
    Realtime,
}

impl DifferentialMode {
    /// Automatic strategy decision: full-range differential requires an
    /// existing chip-read baseline covering the entire target range; otherwise
    /// the operation must stream fresh reads per erase unit.
    pub fn select(buffers: &DualBuffer, range: ByteRange) -> Self {
        if buffers.read_buffer().covers(range) {
            Self::FullRange
        } else {
            Self::Realtime
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OperationOptions {
    /// Read back and compare after modification.
    pub verify: bool,
    /// When verifying on a programmer that supports it (XTW-5 `.8C`/`.8K`/`.8P` over
    /// SPI NOR), have the MCU compute CRC-32 internally instead of streaming
    /// the whole readback over USB.
    pub fast_verify: bool,
    /// For erase: restore bytes outside the range inside affected erase units.
    pub preserve_outside: bool,
    /// Full write or differential write against the read buffer.
    pub write_mode: WriteMode,
    /// Skip blank (all-0xFF) pages/areas.
    ///
    /// For write: non-blank pages are programmed directly without erase,
    /// read-modify-write or an automatic blank check; skipped blank areas are
    /// assumed to already be erased on the chip. This direct path takes
    /// precedence when combined with `WriteMode::Differential` (a log note
    /// reminds the user that no blank check ran); the user decides whether to
    /// confirm blankness first.
    ///
    /// For erase (SPI NOR): read the affected erase units first and erase only
    /// units containing non-0xFF target data. Blank units are skipped; partial
    /// ranges still restore bytes outside the target when `preserve_outside`
    /// is set.
    pub skip_blank: bool,
}

impl Default for OperationOptions {
    fn default() -> Self {
        Self {
            verify: true,
            fast_verify: false,
            preserve_outside: true,
            write_mode: WriteMode::Full,
            skip_blank: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct BackupBlock {
    pub offset: u64,
    pub len: u64,
    pub main: Vec<u8>,
    /// Set for NAND blocks.
    pub spare: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Default)]
pub struct Backup {
    pub blocks: Vec<BackupBlock>,
}

impl Backup {
    pub fn main_bytes(&self) -> u64 {
        self.blocks.iter().map(|b| b.main.len() as u64).sum()
    }

    pub fn spare_bytes(&self) -> u64 {
        self.blocks
            .iter()
            .map(|b| b.spare.as_ref().map_or(0, |s| s.len() as u64))
            .sum()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyMismatchInfo {
    pub offset: u64,
    pub expected: u8,
    pub actual: u8,
}

/// Explicit result of comparing one buffer against a single chip readback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BufferVerifyStatus {
    /// The read buffer has no chip-read coverage for this range, so it was
    /// not compared. (Write buffers are always fully populated.)
    NotCovered,
    Match {
        checked_bytes: u64,
    },
    Mismatch {
        checked_bytes: u64,
        mismatch_bytes: u64,
        first_mismatch: VerifyMismatchInfo,
    },
    /// Fast CRC32 verification found a mismatch without reading the chip back
    /// over USB, so only the whole-range CRC32 values are known.
    CrcMismatch {
        checked_bytes: u64,
        expected_crc32: u32,
        actual_crc32: u32,
    },
}

impl BufferVerifyStatus {
    pub fn is_match(self) -> bool {
        matches!(self, Self::Match { .. })
    }

    pub fn checked_bytes(self) -> u64 {
        match self {
            Self::NotCovered => 0,
            Self::Match { checked_bytes }
            | Self::Mismatch { checked_bytes, .. }
            | Self::CrcMismatch { checked_bytes, .. } => checked_bytes,
        }
    }

    pub fn mismatch_bytes(self) -> u64 {
        match self {
            Self::Mismatch { mismatch_bytes, .. } => mismatch_bytes,
            _ => 0,
        }
    }

    pub fn first_mismatch(self) -> Option<VerifyMismatchInfo> {
        match self {
            Self::Mismatch { first_mismatch, .. } => Some(first_mismatch),
            _ => None,
        }
    }
}

/// Verification result comparing one chip readback against both buffers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyResult {
    pub range: ByteRange,
    pub read_buffer: BufferVerifyStatus,
    pub write_buffer: BufferVerifyStatus,
}

impl VerifyResult {
    pub fn read_matches(&self) -> bool {
        self.read_buffer.is_match()
    }

    pub fn write_matches(&self) -> bool {
        self.write_buffer.is_match()
    }

    /// Overall verification follows the pending write target; read-buffer
    /// status is reported explicitly alongside it.
    pub fn passed(&self) -> bool {
        self.write_matches()
    }
}

#[derive(Debug, Clone)]
pub struct OperationReport {
    pub kind: OperationKind,
    pub target: ByteRange,
    pub bytes_read: u64,
    pub bytes_written: u64,
    pub bytes_erased: u64,
    pub skipped_units: u64,
    /// All-0xFF pages skipped by a direct skip-blank write.
    pub skipped_blank_pages: u64,
    /// Page bytes skipped by a direct skip-blank write.
    pub skipped_blank_bytes: u64,
    /// Already-blank erase units skipped by skip-blank erase.
    pub skipped_blank_erase_units: u64,
    /// Bytes in already-blank erase units skipped by skip-blank erase.
    pub skipped_blank_erase_bytes: u64,
    pub backup: Option<Backup>,
    pub bad_blocks: Vec<u64>,
    pub ecc_corrected_pages: u64,
    pub verified: bool,
    /// CRC-32 of the chip readback captured by a post-write verify (or an
    /// explicit verify operation), when that readback completed.
    pub verify_crc32: Option<u32>,
    /// Present for verify operations: explicit per-buffer comparison result.
    pub verify_result: Option<VerifyResult>,
    /// Present for differential writes: automatically selected strategy.
    pub differential_mode: Option<DifferentialMode>,
    pub partial: bool,
    pub stats: BusStats,
    pub elapsed_ms: u64,
    pub notes: Vec<String>,
}

impl OperationReport {
    fn new(kind: OperationKind, target: ByteRange) -> Self {
        Self {
            kind,
            target,
            bytes_read: 0,
            bytes_written: 0,
            bytes_erased: 0,
            skipped_units: 0,
            skipped_blank_pages: 0,
            skipped_blank_bytes: 0,
            skipped_blank_erase_units: 0,
            skipped_blank_erase_bytes: 0,
            backup: None,
            bad_blocks: Vec::new(),
            ecc_corrected_pages: 0,
            verified: false,
            verify_crc32: None,
            verify_result: None,
            differential_mode: None,
            partial: false,
            stats: BusStats::default(),
            elapsed_ms: 0,
            notes: Vec::new(),
        }
    }

    pub fn throughput_bytes_per_sec(&self, bytes: u64) -> f64 {
        if self.elapsed_ms == 0 {
            0.0
        } else {
            bytes as f64 * 1000.0 / self.elapsed_ms as f64
        }
    }
}

/// Record the readback CRC only when the verified slice covers the whole
/// operation target, so segmented verification never reports a partial CRC.
fn record_verify_crc(report: &mut OperationReport, range: ByteRange, bytes: &[u8]) {
    if range == report.target && report.verify_crc32.is_none() {
        report.verify_crc32 = Some(crate::crc32::crc32(bytes));
    }
}

fn record_verify_crc_value(report: &mut OperationReport, range: ByteRange, crc: u32) {
    if range == report.target && report.verify_crc32.is_none() {
        report.verify_crc32 = Some(crc);
    }
}

fn crc_verify_status(expected_crc: u32, actual_crc: u32, checked_bytes: u64) -> BufferVerifyStatus {
    if expected_crc == actual_crc {
        BufferVerifyStatus::Match { checked_bytes }
    } else {
        BufferVerifyStatus::CrcMismatch {
            checked_bytes,
            expected_crc32: expected_crc,
            actual_crc32: actual_crc,
        }
    }
}

fn push_note_once(report: &mut OperationReport, prefix: &str, note: String) {
    if !report.notes.iter().any(|existing| existing == &note)
        && !report
            .notes
            .iter()
            .any(|existing| existing.starts_with(prefix))
    {
        report.notes.push(note);
    }
}

fn ensure_fast_verify_supported(
    prog: &dyn Programmer,
    chip: &ChipSpec,
    options: &OperationOptions,
) -> Result<()> {
    if options.verify && options.fast_verify && !prog.supports_fast_verify_chip(chip) {
        return Err(Error::Unsupported(
            "当前编程器/固件不支持固件内快速校验（需要 XTW-5 .8C/.8K/.8P 固件与 SPI NOR 芯片）"
                .into(),
        ));
    }
    Ok(())
}

fn ensure_skip_blank_supported(chip: &ChipSpec, options: &OperationOptions) -> Result<()> {
    if options.skip_blank && !matches!(chip.geometry, ChipGeometry::SpiNor { .. }) {
        return Err(Error::Unsupported(format!(
            "{}: 跳空写入目前仅支持 SPI NOR 芯片",
            chip.name
        )));
    }
    Ok(())
}

fn ensure_skip_blank_erase_supported(chip: &ChipSpec, options: &OperationOptions) -> Result<()> {
    if options.skip_blank && !matches!(chip.geometry, ChipGeometry::SpiNor { .. }) {
        return Err(Error::Unsupported(format!(
            "{}: 跳空擦除目前仅支持 SPI NOR 芯片",
            chip.name
        )));
    }
    Ok(())
}

/// For segmented verification, the verified write clusters plus the verified
/// untouched baseline add up to the full target image. When verification
/// passed, report the full-range readback CRC derived from the write buffer so
/// the log exposes the same whole-range checksum as the caller's buffer.
fn attach_verified_write_crc(
    mut outcome: OperationOutcome,
    buffers: &DualBuffer,
    range: ByteRange,
    verify: bool,
) -> OperationOutcome {
    if verify
        && outcome.result.is_ok()
        && outcome.report.verified
        && outcome.report.verify_crc32.is_none()
        && let Ok(crc) = buffers.write_buffer().crc32_range(range)
    {
        outcome.report.verify_crc32 = Some(crc);
    }
    outcome
}

#[derive(Debug)]
pub struct OperationOutcome {
    pub report: OperationReport,
    pub result: Result<()>,
}

impl OperationOutcome {
    pub fn into_result(self) -> Result<OperationReport> {
        self.result?;
        Ok(self.report)
    }

    pub fn is_ok(&self) -> bool {
        self.result.is_ok()
    }
}

#[derive(Debug, Clone)]
pub struct DetectionResult {
    pub family: ChipFamily,
    pub id: Option<Vec<u8>>,
    pub candidates: Vec<ChipSpec>,
    pub notes: Vec<String>,
}

/// Result of the one-shot automatic probe performed after a real programmer
/// connects. `probes` records every attempted read (NOR, and NAND when NOR
/// had no database match); `primary` is the result to present in the UI.
#[derive(Debug, Clone)]
pub struct AutoDetection {
    pub probes: Vec<DetectionResult>,
    pub primary: DetectionResult,
}

/// Result of comparing the selected chip's expected 3-byte ID with the ID
/// reported by the device. Families without a standard read-ID command (or
/// chips without an expected ID) return `checked = false` and a note.
#[derive(Debug, Clone)]
pub struct ChipIdCheck {
    pub family: ChipFamily,
    pub checked: bool,
    pub expected: Option<[u8; 3]>,
    pub actual: Option<[u8; 3]>,
    pub note: Option<String>,
}

pub struct ProgrammerSession {
    programmer: Box<dyn Programmer>,
    cancel: CancelToken,
}

impl ProgrammerSession {
    pub fn new(programmer: Box<dyn Programmer>) -> Self {
        Self {
            programmer,
            cancel: CancelToken::new(),
        }
    }

    pub fn info(&self) -> ProgrammerInfo {
        self.programmer.info().clone()
    }

    pub fn programmer_mut(&mut self) -> &mut dyn Programmer {
        self.programmer.as_mut()
    }

    pub fn supports_memory_ops(&self) -> bool {
        self.programmer.supports_memory_ops()
    }

    pub fn supports_fast_verify(&self) -> bool {
        self.programmer.supports_fast_verify()
    }

    pub fn supports_fast_verify_chip(&self, chip: &ChipSpec) -> bool {
        self.programmer.supports_fast_verify_chip(chip)
    }

    pub fn supports_spi_mode(&self) -> bool {
        self.programmer.supports_spi_mode()
    }

    pub fn spi_mode(&self) -> Option<SpiMode> {
        self.programmer.spi_mode()
    }

    pub fn set_spi_mode(&mut self, mode: SpiMode) -> Result<()> {
        self.programmer.set_spi_mode(mode)
    }

    pub fn supports_spi_speed(&self) -> bool {
        self.programmer.supports_spi_speed()
    }

    pub fn set_spi_speed(&mut self, speed: SpiSpeed) -> Result<()> {
        self.programmer.set_spi_speed(speed)
    }

    pub fn supports_speed_index(&self) -> bool {
        self.programmer.supports_speed_index()
    }

    pub fn speed_index_labels(&self) -> &'static [&'static str] {
        self.programmer.speed_index_labels()
    }

    pub fn speed_index(&self) -> u8 {
        self.programmer.speed_index()
    }

    pub fn set_speed_index(&mut self, index: u8) -> Result<()> {
        self.programmer.set_speed_index(index)
    }

    pub fn read_chip_id(&mut self, chip: &ChipSpec) -> Result<Vec<u8>> {
        self.programmer.read_chip_id(chip)
    }

    pub fn supports_fuse_lock(&self) -> bool {
        self.programmer.supports_fuse_lock()
    }

    pub fn read_fuse_bytes(&mut self, chip: &ChipSpec, len: u8) -> Result<Vec<u8>> {
        self.programmer.read_fuse_bytes(chip, len)
    }

    pub fn write_fuse_bytes(&mut self, chip: &ChipSpec, data: &[u8]) -> Result<()> {
        self.programmer.write_fuse_bytes(chip, data)
    }

    pub fn write_lock_bytes(&mut self, chip: &ChipSpec, data: &[u8]) -> Result<()> {
        self.programmer.write_lock_bytes(chip, data)
    }

    pub fn supports_spi_channel_selection(&self) -> bool {
        self.programmer.supports_spi_channel_selection()
    }

    pub fn spi_channel_state(&self) -> Option<SpiChannelState> {
        self.programmer.spi_channel_state()
    }

    pub fn set_spi_channel(&mut self, setting: SpiChannelSetting) -> Result<()> {
        self.programmer.set_spi_channel(setting)
    }

    pub fn refresh_spi_channel_presence(
        &mut self,
        chip: Option<&ChipSpec>,
    ) -> Result<Option<SpiChannelState>> {
        self.programmer.refresh_spi_channel_presence(chip)
    }

    pub fn supports_socket_mode(&self) -> bool {
        self.programmer.supports_socket_mode()
    }

    pub fn socket_state(&self) -> Option<SocketState> {
        self.programmer.socket_state()
    }

    pub fn set_socket_mode(&mut self, mode: SocketMode) -> Result<()> {
        self.programmer.set_socket_mode(mode)
    }

    pub fn refresh_socket_status(&mut self, chip: Option<&ChipSpec>) -> Result<SocketState> {
        self.programmer.refresh_socket_status(chip)
    }

    pub fn supports_write_boost(&self) -> bool {
        self.programmer.supports_write_boost()
    }

    pub fn set_write_boost(&mut self, enabled: bool) -> Result<()> {
        self.programmer.set_write_boost(enabled)
    }

    pub fn supports_read_boost(&self) -> bool {
        self.programmer.supports_read_boost()
    }

    pub fn set_read_boost(&mut self, enabled: bool) -> Result<()> {
        self.programmer.set_read_boost(enabled)
    }

    pub fn supports_vcc_override(&self) -> bool {
        self.programmer.supports_vcc_override()
    }

    pub fn set_vcc_override(&mut self, chip: Option<&ChipSpec>, vcc: Option<SpiVcc>) -> Result<()> {
        self.programmer.set_vcc_override(chip, vcc)
    }

    pub fn supports_spi_training(&self) -> bool {
        self.programmer.supports_spi_training()
    }

    pub fn train_spi_speed(
        &mut self,
        chip: &ChipSpec,
        log: &mut dyn FnMut(String),
        progress: &mut dyn FnMut(Progress),
    ) -> Result<SpiTrainingResult> {
        let cancel = self.cancel.clone();
        self.programmer
            .train_spi_speed(chip, &cancel, log, progress)
    }

    pub fn supports_spi_speed_index_training(&self) -> bool {
        self.programmer.supports_spi_speed_index_training()
    }

    pub fn train_spi_speed_index(
        &mut self,
        chip: &ChipSpec,
        log: &mut dyn FnMut(String),
        progress: &mut dyn FnMut(Progress),
    ) -> Result<crate::bus::SpeedIndexTrainingResult> {
        let cancel = self.cancel.clone();
        self.programmer
            .train_spi_speed_index(chip, &cancel, log, progress)
    }

    pub fn cancel_token(&self) -> CancelToken {
        self.cancel.clone()
    }

    pub fn reset_cancel(&self) {
        self.cancel.reset();
    }

    pub fn close(&mut self) -> Result<()> {
        self.programmer.close()
    }

    fn run_with_progress<F>(
        &mut self,
        kind: OperationKind,
        target: ByteRange,
        progress: &mut dyn FnMut(Progress),
        f: F,
    ) -> OperationOutcome
    where
        F: FnOnce(
            &mut dyn Programmer,
            &CancelToken,
            &mut OperationReport,
            &mut bool,
            &mut dyn FnMut(Progress),
        ) -> Result<()>,
    {
        let stats_before = self.programmer.stats();
        let started = Instant::now();
        let cancel = self.cancel.clone();
        let mut report = OperationReport::new(kind, target);
        let mut modified = false;
        let result = f(
            self.programmer.as_mut(),
            &cancel,
            &mut report,
            &mut modified,
            progress,
        );
        if modified && result.is_err() {
            report.partial = true;
        }
        if result.is_err() {
            // A failed segmented write may have verified an earlier cluster;
            // never report that partial verification as an overall success.
            report.verified = false;
        }
        report.stats = self.programmer.stats().delta(stats_before);
        report.elapsed_ms = started.elapsed().as_millis() as u64;
        OperationOutcome { report, result }
    }

    pub fn preview(
        &self,
        chip: &ChipSpec,
        mode: PlanMode,
        range: ByteRange,
        preserve_outside: bool,
        verify: bool,
    ) -> Result<PlanPreview> {
        PlanPreview::for_range(chip, mode, range, preserve_outside, verify)
    }

    pub fn read(
        &mut self,
        chip: &ChipSpec,
        range: ByteRange,
        buffers: &mut DualBuffer,
        progress: &mut dyn FnMut(Progress),
    ) -> OperationOutcome {
        self.run_with_progress(
            OperationKind::Read,
            range,
            progress,
            |prog, cancel, report, _, p| {
                validate_buffers(chip, buffers)?;
                range.validate(chip.size_bytes, "read")?;
                let out = read_output(prog, chip, range, cancel, Phase::Reading, p)?;
                let spare = if out.spare.is_empty() {
                    None
                } else {
                    Some((
                        out.spare_page_start * u64::from(out.oob_size),
                        out.spare.as_slice(),
                    ))
                };
                buffers.apply_read(range, &out.main, spare)?;
                let skipped: u64 = out.skipped.iter().map(|r| r.len).sum();
                report.bytes_read = range.len.saturating_sub(skipped);
                report.bad_blocks = out.bad_blocks;
                report.ecc_corrected_pages = out.ecc_corrected;
                if skipped != 0 {
                    report
                        .notes
                        .push(format!("已跳过坏块中的 {skipped} 字节（读为 0xFF）"));
                }
                Ok(())
            },
        )
    }

    pub fn write(
        &mut self,
        chip: &ChipSpec,
        range: ByteRange,
        buffers: &DualBuffer,
        options: OperationOptions,
        progress: &mut dyn FnMut(Progress),
    ) -> OperationOutcome {
        let outcome = self.run_with_progress(
            OperationKind::Write,
            range,
            progress,
            |prog, cancel, report, modified, p| {
                validate_buffers(chip, buffers)?;
                range.validate(chip.size_bytes, "write")?;
                ensure_fast_verify_supported(prog, chip, &options)?;
                ensure_skip_blank_supported(chip, &options)?;
                if options.skip_blank {
                    return skip_blank_direct_write(
                        prog, chip, range, buffers, &options, cancel, report, modified, p,
                    );
                }
                if options.write_mode == WriteMode::Differential {
                    report.differential_mode = Some(DifferentialMode::FullRange);
                }
                let mut sink = ModifySink {
                    cancel,
                    report,
                    modified,
                    progress: p,
                };
                match options.write_mode {
                    WriteMode::Full => {
                        let desired = buffers
                            .write_buffer()
                            .get(range.offset, range.len as usize)?;
                        let desired_spare = buffers
                            .write_buffer()
                            .spare_edited()
                            .then(|| buffers.write_buffer().spare());
                        modify_chip(
                            prog,
                            chip,
                            range,
                            Some(desired),
                            ModifyMode::Write,
                            &options,
                            Some(buffers.read_buffer()),
                            desired_spare,
                            &mut sink,
                        )
                    }
                    WriteMode::Differential => {
                        write_differential(prog, chip, range, buffers, &options, &mut sink)
                    }
                }
            },
        );
        attach_verified_write_crc(outcome, buffers, range, options.verify)
    }

    /// Differential write with automatic strategy selection:
    ///
    /// * if the read buffer already covers `range`, run the full-range
    ///   one-shot differential ([`DifferentialMode::FullRange`]) after filling
    ///   untouched write-buffer bytes from the cached chip baseline;
    /// * otherwise split on erase units and stream each segment read -> diff
    ///   -> write ([`DifferentialMode::Realtime`]).
    ///
    /// In both modes, bytes explicitly loaded/edited in the write buffer are
    /// preserved while never-edited bytes adopt the chip baseline; only the
    /// chosen strategy (cached whole-range baseline vs per-segment fresh reads)
    /// depends on read-buffer coverage.
    pub fn write_differential_auto(
        &mut self,
        chip: &ChipSpec,
        range: ByteRange,
        buffers: &mut DualBuffer,
        mut options: OperationOptions,
        progress: &mut dyn FnMut(Progress),
    ) -> OperationOutcome {
        options.write_mode = WriteMode::Differential;
        match DifferentialMode::select(buffers, range) {
            DifferentialMode::FullRange => {
                self.write_differential_full(chip, range, buffers, options, progress)
            }
            DifferentialMode::Realtime => {
                self.write_differential_realtime(chip, range, buffers, options, progress)
            }
        }
    }

    fn write_differential_full(
        &mut self,
        chip: &ChipSpec,
        range: ByteRange,
        buffers: &mut DualBuffer,
        options: OperationOptions,
        progress: &mut dyn FnMut(Progress),
    ) -> OperationOutcome {
        let outcome = self.run_with_progress(
            OperationKind::Write,
            range,
            progress,
            |prog, cancel, report, modified, p| {
                validate_buffers(chip, buffers)?;
                range.validate(chip.size_bytes, "write")?;
                ensure_fast_verify_supported(prog, chip, &options)?;
                ensure_skip_blank_supported(chip, &options)?;
                if options.skip_blank {
                    return skip_blank_direct_write(
                        prog, chip, range, buffers, &options, cancel, report, modified, p,
                    );
                }
                report.differential_mode = Some(DifferentialMode::FullRange);
                buffers.require_read_coverage(range)?;
                if range.len != 0 {
                    buffers.sync_read_to_write_unedited_range(range)?;
                }
                let mut sink = ModifySink {
                    cancel,
                    report,
                    modified,
                    progress: p,
                };
                write_differential(prog, chip, range, buffers, &options, &mut sink)
            },
        );
        attach_verified_write_crc(outcome, buffers, range, options.verify)
    }

    /// Real-time differential write: split `range` on erase-unit boundaries
    /// (SPI NOR erase units, SPI NAND blocks; other families stay one
    /// segment), then for each segment read the chip baseline into the read
    /// buffer, fill only untouched write-buffer bytes, diff, and modify only
    /// changed hardware clusters before advancing. Modified segments lose
    /// their read-buffer coverage; unchanged segments stay covered by the
    /// fresh read.
    pub fn write_differential_realtime(
        &mut self,
        chip: &ChipSpec,
        range: ByteRange,
        buffers: &mut DualBuffer,
        options: OperationOptions,
        progress: &mut dyn FnMut(Progress),
    ) -> OperationOutcome {
        let outcome = self.run_with_progress(
            OperationKind::Write,
            range,
            progress,
            |prog, cancel, report, modified, p| {
                validate_buffers(chip, buffers)?;
                range.validate(chip.size_bytes, "write")?;
                ensure_fast_verify_supported(prog, chip, &options)?;
                ensure_skip_blank_supported(chip, &options)?;
                if options.skip_blank {
                    return skip_blank_direct_write(
                        prog, chip, range, buffers, &options, cancel, report, modified, p,
                    );
                }
                report.differential_mode = Some(DifferentialMode::Realtime);
                let segments = differential_segments(chip, range)?;
                let total_segments = segments.len();
                let mut completed = 0u64;
                let mut changed_segments = 0usize;
                let mut unchanged_segments = 0usize;
                let mut diff_bytes = 0u64;
                let mut diff_runs = 0usize;
                // With fast verify enabled, defer post-write verification to
                // one whole-range MCU CRC32 pass after all RMW segments.
                let defer_fast_verify = options.verify && options.fast_verify;
                let mut modify_options = options;
                if defer_fast_verify {
                    modify_options.verify = false;
                }
                for segment in segments {
                    cancel.checkpoint()?;
                    let base = completed;
                    let seg_len = segment.len;
                    let overall = range.len.max(1);
                    let mut mapped = |event: Progress| {
                        let frac = if event.total == 0 {
                            0.0
                        } else {
                            (event.done as f64 / event.total as f64).clamp(0.0, 1.0)
                        };
                        let mapped_done = base
                            .saturating_add((seg_len as f64 * frac).round() as u64)
                            .min(overall);
                        p(Progress {
                            phase: event.phase,
                            // Keep the inner sub-operation/segment progress in
                            // done/total for the small bar; the whole-chip bar
                            // follows the mapped absolute offset below.
                            done: event.done,
                            total: event.total,
                            message: event.message,
                            offset: Some(
                                range
                                    .offset
                                    .saturating_add(mapped_done)
                                    .min(range.offset.saturating_add(range.len)),
                            ),
                            segment: Some(segment),
                        });
                    };
                    let out = read_output(
                        prog,
                        chip,
                        segment,
                        cancel,
                        Phase::Reading,
                        &mut mapped,
                    )?;
                    let spare = if out.spare.is_empty() {
                        None
                    } else {
                        Some((
                            out.spare_page_start * u64::from(out.oob_size),
                            out.spare.as_slice(),
                        ))
                    };
                    buffers.apply_read(segment, &out.main, spare)?;
                    let skipped: u64 = out.skipped.iter().map(|range| range.len).sum();
                    report.bytes_read += segment.len.saturating_sub(skipped);
                    report.bad_blocks.extend(out.bad_blocks);
                    report.ecc_corrected_pages += out.ecc_corrected;
                    buffers.sync_read_to_write_unedited_range(segment)?;
                    let diff = buffers.diff(segment)?;
                    let spare_edit = chip.is_nand()
                        && buffers.write_buffer().spare_edited();
                    if diff.is_empty() && !spare_edit {
                        unchanged_segments += 1;
                        completed = completed.saturating_add(segment.len);
                        continue;
                    }
                    changed_segments += 1;
                    diff_bytes += diff.changed_bytes;
                    diff_runs += diff.changed.len();
                    let clusters = if diff.is_empty() {
                        differential_clusters(chip, segment, std::slice::from_ref(&segment))?
                    } else {
                        differential_clusters(chip, segment, &diff.changed)?
                    };
                    let segment_result = (|| -> Result<()> {
                        for cluster in clusters {
                            let desired = buffers
                                .write_buffer()
                                .get(cluster.offset, cluster.len as usize)?;
                            let mut sink = ModifySink {
                                cancel,
                                report,
                                modified,
                                progress: &mut mapped,
                            };
                            let desired_spare = buffers
                                .write_buffer()
                                .spare_edited()
                                .then(|| buffers.write_buffer().spare());
                            modify_chip(
                                prog,
                                chip,
                                cluster,
                                Some(desired),
                                ModifyMode::Write,
                                &modify_options,
                                Some(buffers.read_buffer()),
                                desired_spare,
                                &mut sink,
                            )?;
                        }
                        Ok(())
                    })();
                    buffers.invalidate_read(segment);
                    drop(mapped);
                    segment_result?;
                    completed = completed.saturating_add(segment.len);
                }
                report.bad_blocks.sort_unstable();
                report.bad_blocks.dedup();
                report.notes.push(format!(
                    "实时差分：按擦除单元分为 {total_segments} 段，{changed_segments} 段有差异（{diff_bytes} 字节/{diff_runs} 段），{unchanged_segments} 段一致跳过"
                ));
                if defer_fast_verify && *modified {
                    let expected = buffers
                        .write_buffer()
                        .get(range.offset, range.len as usize)?;
                    verify_range_expected(
                        prog, chip, range, expected, true, cancel, p, report,
                    )?;
                }
                Ok(())
            },
        );
        attach_verified_write_crc(outcome, buffers, range, options.verify)
    }

    /// Production copy between two XTW-5 SPI channels: read the full source
    /// chip, then differential-RMW write it to the destination channel and
    /// optionally verify the destination against the source image.
    pub fn production_copy(
        &mut self,
        source_chip: &ChipSpec,
        destination_chip: &ChipSpec,
        source_channel: u8,
        destination_channel: u8,
        verify: bool,
        progress: &mut dyn FnMut(Progress),
    ) -> OperationOutcome {
        let range = ByteRange::new(0, source_chip.size_bytes);
        self.run_with_progress(
            OperationKind::Copy,
            range,
            progress,
            |prog, cancel, report, modified, progress| {
                if source_channel > 1 || destination_channel > 1 {
                    return Err(Error::InvalidArgument(format!(
                        "量产复制通道无效: 源 {source_channel}，目标 {destination_channel}（仅支持 0/1）"
                    )));
                }
                if source_channel == destination_channel {
                    return Err(Error::InvalidArgument(
                        "量产复制源通道与目标通道不能相同".into(),
                    ));
                }
                if !prog.supports_spi_channel_selection() {
                    return Err(Error::Unsupported(
                        "量产复制仅支持带显式 SPI 通道选择的 XTW-5 后端（SPI1/SPI2）".into(),
                    ));
                }
                if !matches!(source_chip.geometry, ChipGeometry::SpiNor { .. }) {
                    return Err(Error::Unsupported(format!(
                        "{}: 量产复制源芯片目前仅支持 SPI NOR 芯片",
                        source_chip.name
                    )));
                }
                if !matches!(destination_chip.geometry, ChipGeometry::SpiNor { .. }) {
                    return Err(Error::Unsupported(format!(
                        "{}: 量产复制目标芯片目前仅支持 SPI NOR 芯片（目标采用 RMW 差分擦写）",
                        destination_chip.name
                    )));
                }
                if !destination_chip.writable {
                    return Err(Error::Unsupported(format!(
                        "{}: 量产复制目标芯片不可写",
                        destination_chip.name
                    )));
                }
                if source_chip.size_bytes != destination_chip.size_bytes {
                    return Err(Error::InvalidArgument(format!(
                        "量产复制要求源芯片与目标芯片容量一致：源 {}（{}），目标 {}（{}）",
                        source_chip.name,
                        crate::fmt_size(source_chip.size_bytes),
                        destination_chip.name,
                        crate::fmt_size(destination_chip.size_bytes)
                    )));
                }
                if range.len == 0 {
                    return Ok(());
                }
                let original = prog.spi_channel_state().ok_or_else(|| {
                    Error::Unsupported("无法获取 XTW-5 SPI 通道状态".into())
                })?;
                // Refresh the two channel presence flags via 0x31.
                let _ = prog.detect_memory()?;
                let state = prog.spi_channel_state().ok_or_else(|| {
                    Error::Unsupported("无法获取 XTW-5 SPI 通道检测状态".into())
                })?;
                if !state.available[usize::from(source_channel)]
                    || !state.available[usize::from(destination_channel)]
                {
                    return Err(Error::Protocol(format!(
                        "量产复制要求 XTW-5 两个通道均检测到芯片（当前 0x31 标志: 通道0={}，通道1={}）",
                        if state.available[0] { "有芯片" } else { "无" },
                        if state.available[1] { "有芯片" } else { "无" }
                    )));
                }

                report.notes.push(format!(
                    "量产（片内复制）: {} [{}] → {} [{}]，整片 0x0 - 0x{:X}（{} 字节），目标采用基线差分 RMW{}",
                    spi_channel_label(source_channel),
                    source_chip.name,
                    spi_channel_label(destination_channel),
                    destination_chip.name,
                    destination_chip.size_bytes,
                    destination_chip.size_bytes,
                    if verify { "并校验" } else { "" }
                ));

                let total = range.len.max(1);
                let source_base = 0u64;
                let source_span = total * 30 / 100;
                let baseline_base = source_base + source_span;
                let baseline_span = total * 25 / 100;
                let rmw_base = baseline_base + baseline_span;
                let rmw_span = total * 25 / 100;
                let verify_base = rmw_base + rmw_span;
                let verify_span = total.saturating_sub(verify_base);

                let stage_done = |event: &Progress, base: u64, span: u64| -> u64 {
                    let scaled = if let Some(offset) = event.offset {
                        let denom = u128::from(total.max(1));
                        let scaled =
                            u128::from(offset.min(total)) * u128::from(span) / denom;
                        scaled as u64
                    } else {
                        let part = event.done.min(event.total);
                        span.checked_mul(part)
                            .and_then(|value| value.checked_div(event.total))
                            .unwrap_or(0)
                            .min(span)
                    };
                    base.saturating_add(scaled).min(total)
                };

                let result = (|| -> Result<()> {
                    // Switch to the source channel and capture the complete
                    // source image in host memory.
                    prog.set_spi_channel(SpiChannelSetting::Fixed(source_channel))?;
                    let source_data = {
                        let mut source_progress = |event: Progress| {
                            let done = stage_done(&event, source_base, source_span);
                            progress(Progress {
                                phase: Phase::Copying,
                                done: event.done,
                                total: event.total,
                                message: Some("读取源芯片".into()),
                                offset: Some(done.min(range.len)),
                                segment: event.segment,
                            });
                        };
                        let out = read_output(
                            prog,
                            source_chip,
                            range,
                            cancel,
                            Phase::Copying,
                            &mut source_progress,
                        )?;
                        report.bytes_read += out.main.len() as u64;
                        out.main
                    };
                    if source_data.len() as u64 != range.len {
                        return Err(Error::Protocol(format!(
                            "量产复制读取源芯片返回 {} 字节，期望 {} 字节",
                            source_data.len(),
                            range.len
                        )));
                    }

                    // Switch to the destination channel, read its baseline,
                    // then run the same baseline differential RMW used by
                    // normal differential writes.
                    prog.set_spi_channel(SpiChannelSetting::Fixed(destination_channel))?;
                    let baseline = {
                        let mut baseline_progress = |event: Progress| {
                            let done = stage_done(&event, baseline_base, baseline_span);
                            progress(Progress {
                                phase: Phase::Copying,
                                done: event.done,
                                total: event.total,
                                message: Some("读取目标芯片基线".into()),
                                offset: Some(done.min(range.len)),
                                segment: event.segment,
                            });
                        };
                        let out = read_output(
                            prog,
                            destination_chip,
                            range,
                            cancel,
                            Phase::Copying,
                            &mut baseline_progress,
                        )?;
                        report.bytes_read += out.main.len() as u64;
                        out.main
                    };
                    if baseline.len() as u64 != range.len {
                        return Err(Error::Protocol(format!(
                            "量产复制读取目标芯片返回 {} 字节，期望 {} 字节",
                            baseline.len(),
                            range.len
                        )));
                    }
                    let mut buffers =
                        DualBuffer::new(crate::image::ImageLayout::flat(destination_chip.size_bytes))?;
                    buffers.apply_read(range, &baseline, None)?;
                    buffers.write_buffer_mut().write_range(0, &source_data)?;

                    let options = OperationOptions {
                        verify: false,
                        fast_verify: false,
                        preserve_outside: true,
                        write_mode: WriteMode::Differential,
                        skip_blank: false,
                    };
                    {
                        let mut rmw_progress = |event: Progress| {
                            let done = stage_done(&event, rmw_base, rmw_span);
                            progress(Progress {
                                phase: Phase::Copying,
                                done: event.done,
                                total: event.total,
                                message: Some("目标 RMW 差分写入".into()),
                                offset: Some(done.min(range.len)),
                                segment: event.segment,
                            });
                        };
                        let mut sink = ModifySink {
                            cancel,
                            report,
                            modified,
                            progress: &mut rmw_progress,
                        };
                        write_differential(
                            prog,
                            destination_chip,
                            range,
                            &buffers,
                            &options,
                            &mut sink,
                        )?;
                    }
                    if !*modified {
                        report.notes.push(
                            "量产复制: 目标芯片与源芯片内容完全一致，未执行擦除或编程".into(),
                        );
                    }
                    if verify && *modified {
                        let fast_verify = prog.supports_fast_verify_chip(destination_chip);
                        let mut verify_progress = |event: Progress| {
                            let done = stage_done(&event, verify_base, verify_span);
                            progress(Progress {
                                phase: Phase::Copying,
                                done: event.done,
                                total: event.total,
                                message: Some("校验目标芯片".into()),
                                offset: Some(done.min(range.len)),
                                segment: event.segment,
                            });
                        };
                        verify_range_expected(
                            prog,
                            destination_chip,
                            range,
                            &source_data,
                            fast_verify,
                            cancel,
                            &mut verify_progress,
                            report,
                        )?;
                    }
                    Ok(())
                })();

                // Restore the user's prior channel selection even when copy
                // fails or is cancelled. For Auto, re-apply the original active
                // channel as a hint before returning to Auto so detection
                // preserves the user's prior view where both channels exist.
                let restore = match original.setting {
                    SpiChannelSetting::Fixed(channel) => {
                        prog.set_spi_channel(SpiChannelSetting::Fixed(channel))
                    }
                    SpiChannelSetting::Auto => prog
                        .set_spi_channel(SpiChannelSetting::Fixed(original.active))
                        .and_then(|()| prog.set_spi_channel(SpiChannelSetting::Auto)),
                };
                match (result, restore) {
                    (Err(err), _) => Err(err),
                    (Ok(()), Err(err)) => Err(Error::Protocol(format!(
                        "量产复制完成但恢复原 SPI 通道选择失败: {err}"
                    ))),
                    (Ok(()), Ok(())) => Ok(()),
                }
            },
        )
    }

    pub fn erase(
        &mut self,
        chip: &ChipSpec,
        range: ByteRange,
        options: OperationOptions,
        progress: &mut dyn FnMut(Progress),
    ) -> OperationOutcome {
        self.run_with_progress(
            OperationKind::Erase,
            range,
            progress,
            |prog, cancel, report, modified, p| {
                range.validate(chip.size_bytes, "erase")?;
                ensure_skip_blank_erase_supported(chip, &options)?;
                let mut sink = ModifySink {
                    cancel,
                    report,
                    modified,
                    progress: p,
                };
                modify_chip(
                    prog,
                    chip,
                    range,
                    None,
                    ModifyMode::Erase,
                    &options,
                    None,
                    None,
                    &mut sink,
                )
            },
        )
    }

    /// Fill a chip range with a repeating custom pattern using differential
    /// RMW: only affected erase units are erased when a 0->1 bit transition is
    /// required, bytes outside the target are restored, and only changed pages
    /// are programmed. The workbench write/read buffers are not modified.
    pub fn pattern_fill(
        &mut self,
        chip: &ChipSpec,
        range: ByteRange,
        pattern: &[u8],
        options: OperationOptions,
        progress: &mut dyn FnMut(Progress),
    ) -> OperationOutcome {
        let prepared = (|| -> Result<(DualBuffer, OperationOptions)> {
            range.validate(chip.size_bytes, "pattern fill")?;
            if pattern.is_empty() {
                return Err(Error::InvalidArgument(
                    "pattern fill requires at least one pattern byte".into(),
                ));
            }
            let layout = crate::image::ImageLayout::for_chip(chip)?;
            let mut buffers = DualBuffer::new(layout)?;
            let len = usize::try_from(range.len)
                .map_err(|_| Error::InvalidArgument("pattern fill range too large".into()))?;
            let mut data = vec![0u8; len];
            for (index, byte) in data.iter_mut().enumerate() {
                *byte = pattern[index % pattern.len()];
            }
            buffers
                .write_buffer_mut()
                .write_range(range.offset, &data)?;
            let mut fill_options = options;
            fill_options.write_mode = WriteMode::Differential;
            fill_options.skip_blank = false;
            Ok((buffers, fill_options))
        })();
        match prepared {
            Ok((mut buffers, options)) => {
                let mut outcome =
                    self.write_differential_realtime(chip, range, &mut buffers, options, progress);
                if outcome.result.is_ok() {
                    outcome.report.notes.push(format!(
                        "自定义 Pattern 填充：范围 0x{:X}..0x{:X}，{} 字节循环图案",
                        range.offset,
                        range.end().unwrap_or(range.offset),
                        pattern.len()
                    ));
                }
                outcome
            }
            Err(err) => OperationOutcome {
                report: OperationReport::new(OperationKind::Write, range),
                result: Err(err),
            },
        }
    }

    pub fn verify(
        &mut self,
        chip: &ChipSpec,
        range: ByteRange,
        buffers: &DualBuffer,
        progress: &mut dyn FnMut(Progress),
    ) -> OperationOutcome {
        self.verify_with_options(chip, range, buffers, false, progress)
    }

    pub fn verify_with_options(
        &mut self,
        chip: &ChipSpec,
        range: ByteRange,
        buffers: &DualBuffer,
        fast_verify: bool,
        progress: &mut dyn FnMut(Progress),
    ) -> OperationOutcome {
        self.run_with_progress(
            OperationKind::Verify,
            range,
            progress,
            |prog, cancel, report, _, p| {
                validate_buffers(chip, buffers)?;
                range.validate(chip.size_bytes, "verify")?;
                if range.len == 0 {
                    let matched = BufferVerifyStatus::Match { checked_bytes: 0 };
                    report.verify_result = Some(VerifyResult {
                        range,
                        read_buffer: matched,
                        write_buffer: matched,
                    });
                    report.verified = true;
                    return Ok(());
                }
                if fast_verify {
                    if !prog.supports_fast_verify_chip(chip) {
                        return Err(Error::Unsupported(
                            "当前编程器/固件不支持固件内快速校验（需要 XTW-5 .8C/.8K/.8P 固件与 SPI NOR 芯片）".into(),
                        ));
                    }
                    let write_crc = buffers.write_buffer().crc32_range(range)?;
                    let read_crc = if buffers.read_buffer().covers(range) {
                        Some(buffers.read_buffer().crc32_range(range)?)
                    } else {
                        None
                    };
                    let chip_crc = {
                        let mut mapped = |event: Progress| {
                            p(progress_in_range(
                                range,
                                Progress {
                                    phase: Phase::Verifying,
                                    ..event
                                },
                            ))
                        };
                        prog.verify_memory_crc32(chip, range, cancel, &mut mapped)?
                    };
                    report.bytes_read += range.len;
                    record_verify_crc_value(report, range, chip_crc);
                    let write_status = crc_verify_status(write_crc, chip_crc, range.len);
                    let read_status = read_crc
                        .map(|crc| crc_verify_status(crc, chip_crc, range.len))
                        .unwrap_or(BufferVerifyStatus::NotCovered);
                    let result = VerifyResult {
                        range,
                        read_buffer: read_status,
                        write_buffer: write_status,
                    };
                    report.verified = result.passed();
                    report.verify_result = Some(result);
                    if write_status.is_match() {
                        push_note_once(
                            report,
                            "快速校验通过",
                            format!(
                                "快速校验通过：MCU 内部读取并计算 CRC32=0x{chip_crc:08X}（无 USB 数据回传）"
                            ),
                        );
                        return Ok(());
                    }
                    push_note_once(
                        report,
                        "快速校验 CRC32 不一致",
                        format!(
                            "快速校验 CRC32 不一致（写入缓冲 0x{write_crc:08X}，芯片 0x{chip_crc:08X}）；校验失败，不执行 USB 慢速回退。请检查连接/接触并重刷，或使用“读出”进行手动慢速校验"
                        ),
                    );
                    return Err(Error::VerifyCrcMismatch {
                        expected: write_crc,
                        actual: chip_crc,
                    });
                }
                let out = read_output(prog, chip, range, cancel, Phase::Verifying, p)?;
                record_verify_crc(report, range, &out.main);
                let read_status = if buffers.read_buffer().covers(range) {
                    let expected = buffers
                        .read_buffer()
                        .get(range.offset, range.len as usize)?;
                    compare_verify_buffer(range, &out.main, &out.skipped, expected)
                } else {
                    BufferVerifyStatus::NotCovered
                };
                let write_expected = buffers
                    .write_buffer()
                    .get(range.offset, range.len as usize)?;
                let write_status =
                    compare_verify_buffer(range, &out.main, &out.skipped, write_expected);
                report.bytes_read += write_status.checked_bytes();
                report.bad_blocks.extend(out.bad_blocks);
                report.bad_blocks.sort_unstable();
                report.bad_blocks.dedup();
                report.ecc_corrected_pages += out.ecc_corrected;
                let result = VerifyResult {
                    range,
                    read_buffer: read_status,
                    write_buffer: write_status,
                };
                report.verified = result.passed();
                report.verify_result = Some(result);
                if let Some(first) = write_status.first_mismatch() {
                    return Err(Error::VerifyMismatch {
                        offset: first.offset,
                        expected: first.expected,
                        actual: first.actual,
                    });
                }
                Ok(())
            },
        )
    }

    pub fn blank_check(
        &mut self,
        chip: &ChipSpec,
        range: ByteRange,
        progress: &mut dyn FnMut(Progress),
    ) -> OperationOutcome {
        self.run_with_progress(
            OperationKind::BlankCheck,
            range,
            progress,
            |prog, cancel, report, _, p| {
                range.validate(chip.size_bytes, "blank check")?;
                if prog.supports_fast_blank_check_chip(chip) {
                    let result = {
                        let mut mapped = |event: Progress| {
                            p(progress_in_range(
                                range,
                                Progress {
                                    phase: Phase::BlankChecking,
                                    ..event
                                },
                            ))
                        };
                        prog.blank_check_memory(chip, range, cancel, &mut mapped)?
                    };
                    if result.blank {
                        report.bytes_read = range.len;
                        report.verified = true;
                        report.notes.push(
                            "快速查空通过：MCU 内部读取并直接检测全 0xFF（无 USB 数据回传）"
                                .to_string(),
                        );
                        return Ok(());
                    }
                    let address = result.first_non_ff.ok_or_else(|| {
                        Error::Protocol(
                            "firmware blank check reported non-blank without an address".into(),
                        )
                    })?;
                    report.notes.push(format!(
                        "快速查空失败：MCU 内部检测到非 0xFF 数据（首个非空地址 0x{address:X}）；未执行 USB 慢速读出，如需定位具体字节请使用“读出”手动检查"
                    ));
                    return Err(Error::BlankCheckFailed { address });
                }
                let out = read_output(prog, chip, range, cancel, Phase::BlankChecking, p)?;
                let mut compared = 0u64;
                for (index, byte) in out.main.iter().enumerate() {
                    let off = range.offset + index as u64;
                    if is_skipped(&out.skipped, off) {
                        continue;
                    }
                    if *byte != 0xFF {
                        return Err(Error::VerifyMismatch {
                            offset: off,
                            expected: 0xFF,
                            actual: *byte,
                        });
                    }
                    compared += 1;
                }
                report.bytes_read = compared;
                report.bad_blocks = out.bad_blocks;
                report.ecc_corrected_pages = out.ecc_corrected;
                report.verified = true;
                Ok(())
            },
        )
    }

    pub fn pattern_check(
        &mut self,
        chip: &ChipSpec,
        range: ByteRange,
        pattern: MemoryPattern,
        progress: &mut dyn FnMut(Progress),
    ) -> OperationOutcome {
        self.run_with_progress(
            OperationKind::PatternCheck,
            range,
            progress,
            |prog, cancel, report, _, p| {
                range.validate(chip.size_bytes, "pattern check")?;
                if !pattern.accepts_len(range.len) {
                    return Err(Error::InvalidArgument(
                        "DWORD pattern check requires a range length divisible by 4".into(),
                    ));
                }
                if prog.supports_fast_pattern_check_chip(chip) {
                    let result = {
                        let mut mapped = |event: Progress| {
                            p(progress_in_range(
                                range,
                                Progress {
                                    phase: Phase::BlankChecking,
                                    ..event
                                },
                            ))
                        };
                        prog.check_memory_pattern(chip, range, pattern, cancel, &mut mapped)?
                    };
                    if result.matched {
                        report.bytes_read = range.len;
                        report.verified = true;
                        report.notes.push(format!(
                            "快速图案检查通过：MCU 内部检测全为 {}（无 USB 数据回传）",
                            pattern.label()
                        ));
                        return Ok(());
                    }
                    let address = result.first_mismatch.ok_or_else(|| {
                        Error::Protocol(
                            "firmware pattern check reported mismatch without an address".into(),
                        )
                    })?;
                    report.notes.push(format!(
                        "快速图案检查失败：MCU 内部检测到首个不匹配地址 0x{address:X}（期望 {}）；未执行 USB 慢速读出，如需定位具体字节请使用“读出”手动检查",
                        pattern.label()
                    ));
                    return Err(Error::PatternCheckFailed {
                        address,
                        expected: pattern.label(),
                    });
                }
                let out = read_output(prog, chip, range, cancel, Phase::BlankChecking, p)?;
                let mut compared = 0u64;
                for (index, byte) in out.main.iter().enumerate() {
                    let off = range.offset + index as u64;
                    if is_skipped(&out.skipped, off) {
                        continue;
                    }
                    let expected = pattern.byte_at(index as u64);
                    if *byte != expected {
                        return Err(Error::PatternCheckFailed {
                            address: off,
                            expected: pattern.label(),
                        });
                    }
                    compared += 1;
                }
                report.bytes_read = compared;
                report.bad_blocks = out.bad_blocks;
                report.ecc_corrected_pages = out.ecc_corrected;
                report.verified = true;
                Ok(())
            },
        )
    }

    fn detect_high_level(&mut self, db: &ChipDatabase) -> Result<DetectionResult> {
        let detected = self.programmer.detect_memory()?;
        let mut notes = detected.notes;
        let mut candidates = Vec::new();
        if detected.family == ChipFamily::SpiNor {
            if let Some(id) = detected.id.as_deref()
                && id.len() == 3
            {
                let jedec = [id[0], id[1], id[2]];
                let blank = is_blank_spi_id(Some(&jedec));
                if blank {
                    if notes.is_empty() {
                        notes.push("没有检测到 SPI 芯片（JEDEC ID 全 0 或全 FF）".into());
                    }
                } else {
                    candidates = db
                        .by_jedec(jedec)
                        .into_iter()
                        .filter(|c| c.family == ChipFamily::SpiNor)
                        .cloned()
                        .collect();
                    if candidates.is_empty() {
                        // Detection is not limited to NOR: 25xx/95xx EEPROM and
                        // AT45 DataFlash entries share the same 24-bit detect
                        // result when their JEDEC/ID record is populated.
                        candidates = db.by_jedec(jedec).into_iter().cloned().collect();
                    }
                    if candidates.is_empty() {
                        notes.push("JEDEC ID 不在数据库中，请手动选择或更新数据库".into());
                    }
                    if candidates.len() > 1 {
                        notes.push(format!(
                            "JEDEC ID 对应 {} 个候选，请确认具体型号",
                            candidates.len()
                        ));
                    }
                }
            } else if notes.is_empty() {
                notes.push("没有检测到 SPI 芯片".into());
            }
        }
        Ok(DetectionResult {
            family: detected.family,
            id: detected.id,
            candidates,
            notes,
        })
    }

    fn verify_chip_id_high_level(&mut self, chip: &ChipSpec) -> Result<ChipIdCheck> {
        if chip.family != ChipFamily::SpiNor {
            return Ok(ChipIdCheck {
                family: chip.family,
                checked: false,
                expected: chip.jedec_id,
                actual: None,
                note: Some("该芯片类型不提供标准 ID".into()),
            });
        }
        let Some(expected) = chip.jedec_id else {
            return Ok(ChipIdCheck {
                family: chip.family,
                checked: false,
                expected: None,
                actual: None,
                note: Some("芯片数据库缺少期望 ID".into()),
            });
        };
        let direct = self.programmer.read_chip_id(chip);
        let actual = match direct {
            Ok(bytes) if bytes.len() >= 3 => [bytes[0], bytes[1], bytes[2]],
            Ok(_) => {
                return Err(Error::Protocol(
                    "short chip ID response from high-level read-ID command".into(),
                ));
            }
            Err(Error::Unsupported(_)) => {
                let detected = self.programmer.detect_memory()?;
                match (detected.family, detected.id.as_deref()) {
                    (ChipFamily::SpiNor, Some(bytes)) if bytes.len() == 3 => {
                        [bytes[0], bytes[1], bytes[2]]
                    }
                    _ => {
                        let detail = if detected.notes.is_empty() {
                            "未检测到 SPI NOR 芯片".to_string()
                        } else {
                            detected.notes.join("; ")
                        };
                        return Err(Error::ChipMismatch(format!(
                            "expected {:02X} {:02X} {:02X}, {detail}",
                            expected[0], expected[1], expected[2]
                        )));
                    }
                }
            }
            Err(err) => return Err(err),
        };
        if actual != expected {
            return Err(Error::ChipMismatch(format!(
                "expected {:02X} {:02X} {:02X}, read {:02X} {:02X} {:02X}",
                expected[0], expected[1], expected[2], actual[0], actual[1], actual[2]
            )));
        }
        Ok(ChipIdCheck {
            family: chip.family,
            checked: true,
            expected: Some(expected),
            actual: Some(actual),
            note: None,
        })
    }

    pub fn detect_nor(&mut self, db: &ChipDatabase) -> Result<DetectionResult> {
        if self.programmer.supports_memory_ops() {
            return self.detect_high_level(db);
        }
        let id = self.programmer.spi_transfer(&[0x9F], 3)?;
        if id.len() != 3 {
            return Err(Error::Protocol("short JEDEC ID response".into()));
        }
        let jedec = [id[0], id[1], id[2]];
        let blank = is_blank_spi_id(Some(&jedec));
        let mut notes = Vec::new();
        if blank {
            notes.push("没有检测到 SPI 芯片（JEDEC ID 全 0 或全 FF）".into());
        }
        let candidates: Vec<ChipSpec> = db
            .by_jedec(jedec)
            .into_iter()
            .filter(|c| c.family == ChipFamily::SpiNor)
            .cloned()
            .collect();
        if candidates.is_empty() && !blank {
            notes.push("JEDEC ID 不在数据库中，请手动选择或更新数据库".into());
        }
        if candidates.len() > 1 {
            notes.push(format!(
                "JEDEC ID 对应 {} 个候选，请确认具体型号",
                candidates.len()
            ));
        }
        Ok(DetectionResult {
            family: ChipFamily::SpiNor,
            id: Some(jedec.to_vec()),
            candidates,
            notes,
        })
    }

    pub fn detect_nand(&mut self, db: &ChipDatabase) -> Result<DetectionResult> {
        if self.programmer.supports_memory_ops() && !self.programmer.supports_raw_spi_nand() {
            return Err(self.programmer.unsupported_memory("SPI NAND detection"));
        }
        let id = self.programmer.spi_transfer(&[0x9F, 0x00], 3)?;
        if id.len() != 3 {
            return Err(Error::Protocol("short NAND ID response".into()));
        }
        let jedec = [id[0], id[1], id[2]];
        let candidates: Vec<ChipSpec> = db
            .by_jedec(jedec)
            .into_iter()
            .filter(|c| c.family == ChipFamily::SpiNand)
            .cloned()
            .collect();
        let mut notes = Vec::new();
        if candidates.is_empty() {
            notes.push("NAND ID 不在数据库中；NAND 还需要明确的几何参数，不能自动写入".into());
        }
        Ok(DetectionResult {
            family: ChipFamily::SpiNand,
            id: Some(jedec.to_vec()),
            candidates,
            notes,
        })
    }

    /// One-shot automatic probe used after a real programmer connects.
    ///
    /// Reads 0x9F as SPI NOR first; only when NOR has no database match does
    /// it retry with the SPI NAND read-ID transaction. I2C and Microwire have
    /// no standard read-ID command and remain manual probes. The caller must
    /// auto-select only when `primary.candidates.len() == 1`.
    pub fn detect_auto(&mut self, db: &ChipDatabase) -> Result<AutoDetection> {
        if self.programmer.supports_memory_ops() {
            let detected = self.detect_high_level(db)?;
            if self.programmer.supports_raw_spi_nand() && detected.candidates.is_empty() {
                let nand = self.detect_nand(db)?;
                if !nand.candidates.is_empty() {
                    return Ok(AutoDetection {
                        probes: vec![detected, nand.clone()],
                        primary: nand,
                    });
                }
            }
            return Ok(AutoDetection {
                probes: vec![detected.clone()],
                primary: detected,
            });
        }
        let nor = self.detect_nor(db)?;
        if !nor.candidates.is_empty() {
            return Ok(AutoDetection {
                probes: vec![nor.clone()],
                primary: nor,
            });
        }
        let nand = self.detect_nand(db)?;
        if !nand.candidates.is_empty() {
            return Ok(AutoDetection {
                probes: vec![nor, nand.clone()],
                primary: nand,
            });
        }
        let nor_blank = is_blank_spi_id(nor.id.as_deref());
        let nand_blank = is_blank_spi_id(nand.id.as_deref());
        let mut notes = Vec::new();
        match (nor_blank, nand_blank) {
            (true, true) => {
                notes.push("未检测到 SPI NOR 或 SPI NAND 芯片（0x9F 返回全 0 或全 FF）".into());
            }
            (false, true) => {
                notes.push("SPI NOR ID 不在数据库中，请手动选择或更新数据库".into());
                notes.push("已尝试 SPI NAND，无匹配".into());
            }
            (true, false) => {
                notes.push("SPI NOR 无响应".into());
                notes.push(
                    "SPI NAND ID 不在数据库中；NAND 还需要明确的几何参数，不能自动写入".into(),
                );
            }
            (false, false) => {
                notes.push("SPI NOR 与 SPI NAND 均未匹配到数据库芯片".into());
                notes.push(format!(
                    "NOR ID {} / NAND ID {}",
                    format_spi_id(nor.id.as_deref()),
                    format_spi_id(nand.id.as_deref())
                ));
            }
        }
        let probes = vec![nor.clone(), nand.clone()];
        let mut primary = if nor_blank && !nand_blank { nand } else { nor };
        primary.notes = notes;
        Ok(AutoDetection { probes, primary })
    }

    /// Compare the selected chip's expected 3-byte ID against the device's
    /// 0x9F response (SPI NOR / SPI NAND). Other families skip the check and
    /// return `checked = false`; chips without an expected ID do the same.
    /// A mismatch is reported as [`Error::ChipMismatch`].
    pub fn verify_chip_id(&mut self, chip: &ChipSpec) -> Result<ChipIdCheck> {
        if self.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        if self.programmer.supports_memory_ops()
            && !(chip.family == ChipFamily::SpiNand && self.programmer.supports_raw_spi_nand())
        {
            return self.verify_chip_id_high_level(chip);
        }
        let command: &[u8] = match chip.family {
            ChipFamily::SpiNor => &[0x9F],
            ChipFamily::SpiNand => &[0x9F, 0x00],
            _ => {
                return Ok(ChipIdCheck {
                    family: chip.family,
                    checked: false,
                    expected: chip.jedec_id,
                    actual: None,
                    note: Some("该芯片类型不提供标准 ID".into()),
                });
            }
        };
        let Some(expected) = chip.jedec_id else {
            return Ok(ChipIdCheck {
                family: chip.family,
                checked: false,
                expected: None,
                actual: None,
                note: Some("芯片数据库缺少期望 ID".into()),
            });
        };
        let bytes = self.programmer.spi_transfer(command, 3)?;
        if bytes.len() != 3 {
            return Err(Error::Protocol("short chip ID response".into()));
        }
        let actual = [bytes[0], bytes[1], bytes[2]];
        if actual != expected {
            return Err(Error::ChipMismatch(format!(
                "expected {:02X} {:02X} {:02X}, read {:02X} {:02X} {:02X}",
                expected[0], expected[1], expected[2], actual[0], actual[1], actual[2]
            )));
        }
        Ok(ChipIdCheck {
            family: chip.family,
            checked: true,
            expected: Some(expected),
            actual: Some(actual),
            note: None,
        })
    }

    pub fn probe_i2c(&mut self) -> Result<Vec<u8>> {
        let mut found = Vec::new();
        for addr in 0x50u8..=0x57 {
            if self.cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            if self.programmer.i2c_probe(addr)? {
                found.push(addr);
            }
        }
        Ok(found)
    }

    /// Read one SPI NOR security register (OTP area). Register indices are
    /// 0-based and follow [`crate::security::security_register_profile`].
    pub fn read_security_register(
        &mut self,
        chip: &ChipSpec,
        index: usize,
    ) -> Result<crate::security::SecurityRegisterData> {
        let cancel = self.cancel.clone();
        crate::security::read_security_register(self.programmer.as_mut(), chip, index, &cancel)
    }

    /// Program one SPI NOR security register (OTP area). `data` must match
    /// the register size from [`crate::security::security_register_profile`].
    pub fn write_security_register(
        &mut self,
        chip: &ChipSpec,
        index: usize,
        data: &[u8],
    ) -> Result<crate::security::SecurityRegisterData> {
        let cancel = self.cancel.clone();
        crate::security::write_security_register(
            self.programmer.as_mut(),
            chip,
            index,
            data,
            &cancel,
        )
    }

    /// Erase one SPI NOR security register when the chip profile supports it.
    pub fn erase_security_register(&mut self, chip: &ChipSpec, index: usize) -> Result<()> {
        let cancel = self.cancel.clone();
        crate::security::erase_security_register(self.programmer.as_mut(), chip, index, &cancel)
    }

    pub fn read_sfdp(&mut self, chip: &ChipSpec) -> Result<Sfdp> {
        let prog = self.programmer.as_mut();
        let mut nor = SpiNor::new(prog, chip)?;
        let bytes = nor.read_sfdp(512)?;
        Sfdp::parse(&bytes)
    }

    pub fn scan_bad_blocks(&mut self, chip: &ChipSpec) -> Result<Vec<u64>> {
        let cancel = self.cancel.clone();
        let prog = self.programmer.as_mut();
        let mut nand = SpiNand::new(prog, chip)?;
        nand.scan_bad_blocks(&cancel)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModifyMode {
    Write,
    Erase,
}

fn validate_layout(
    chip: &ChipSpec,
    layout: crate::image::ImageLayout,
    spare_len: usize,
    what: &str,
) -> Result<()> {
    if layout.main_size != chip.size_bytes {
        return Err(Error::InvalidArgument(format!(
            "{what} buffer size 0x{:x} does not match chip size 0x{:x}",
            layout.main_size, chip.size_bytes
        )));
    }
    if chip.is_nand() {
        let geom = chip
            .nand_geometry()
            .ok_or_else(|| Error::Protocol("invalid NAND geometry".into()))?;
        let expected = geom.spare_size(chip.size_bytes);
        if spare_len as u64 != expected {
            return Err(Error::InvalidArgument(format!(
                "NAND {what} buffer needs {expected} spare bytes, got {spare_len}"
            )));
        }
    }
    Ok(())
}

fn validate_buffers(chip: &ChipSpec, buffers: &DualBuffer) -> Result<()> {
    validate_layout(
        chip,
        buffers.read_buffer().layout(),
        buffers.read_buffer().spare().len(),
        "read",
    )?;
    validate_layout(
        chip,
        buffers.write_buffer().layout(),
        buffers.write_buffer().spare().len(),
        "write",
    )
}

fn is_skipped(skipped: &[ByteRange], offset: u64) -> bool {
    skipped.iter().any(|r| r.contains(offset))
}

struct ReadOutput {
    main: Vec<u8>,
    spare: Vec<u8>,
    spare_page_start: u64,
    oob_size: u32,
    bad_blocks: Vec<u64>,
    skipped: Vec<ByteRange>,
    ecc_corrected: u64,
}

impl ReadOutput {
    fn simple(main: Vec<u8>) -> Self {
        Self {
            main,
            spare: Vec::new(),
            spare_page_start: 0,
            oob_size: 0,
            bad_blocks: Vec::new(),
            skipped: Vec::new(),
            ecc_corrected: 0,
        }
    }
}

fn rmw_progress_segment(chip: &ChipSpec, offset: u64, fallback: ByteRange) -> ByteRange {
    let fallback_end = fallback.offset.saturating_add(fallback.len);
    let point = offset
        .saturating_sub(1)
        .max(fallback.offset)
        .min(fallback_end.saturating_sub(1));
    if let Some(erase_map) = chip.erase_map()
        && let Some(unit) = erase_map
            .units_intersecting(ByteRange::new(point, 1))
            .first()
    {
        return ByteRange::new(unit.offset, unit.len);
    }
    match &chip.geometry {
        ChipGeometry::I2cEeprom { page_size, .. }
        | ChipGeometry::SpiEeprom25 { page_size, .. }
        | ChipGeometry::SpiEeprom95 { page_size, .. }
        | ChipGeometry::DataFlash45 { page_size, .. }
        | ChipGeometry::SwdArm { page_size } => {
            let size = u64::from(*page_size).max(1);
            let start = point / size * size;
            ByteRange::new(start, size.min(chip.size_bytes.saturating_sub(start)))
        }
        ChipGeometry::Microwire { org_bits, .. } => {
            let size = u64::from(*org_bits / 8).max(1);
            let start = point / size * size;
            ByteRange::new(start, size.min(chip.size_bytes.saturating_sub(start)))
        }
        ChipGeometry::SpiNand {
            page_size,
            pages_per_block,
            ..
        } => {
            let size = (u64::from(*page_size) * u64::from(*pages_per_block)).max(1);
            let start = point / size * size;
            ByteRange::new(start, size.min(chip.size_bytes.saturating_sub(start)))
        }
        _ => fallback,
    }
}

/// True when this chip must use the programmer's high-level memory engine.
/// XTW-5 keeps NOR/EEPROM on the native high-level engine, but SPI NAND uses
/// the raw SPI NAND protocol with large page transactions on `.8N` firmware.
fn uses_high_level_protocol(prog: &dyn Programmer, chip: &ChipSpec) -> bool {
    if !prog.supports_memory_ops() {
        return false;
    }
    if matches!(chip.geometry, ChipGeometry::SpiNand { .. }) && prog.supports_raw_spi_nand() {
        return false;
    }
    true
}

fn progress_in_range(range: ByteRange, progress: Progress) -> Progress {
    let offset = if progress.total == 0 {
        range.offset
    } else {
        let done = progress.done.min(progress.total) as u128;
        let scaled = done.saturating_mul(range.len as u128) / progress.total as u128;
        range.offset.saturating_add(scaled as u64)
    };
    Progress {
        offset: Some(offset.min(range.offset.saturating_add(range.len))),
        ..progress
    }
}

/// Read a range. For NAND, bad blocks are skipped and reported; the returned
/// main data keeps the full range length with skipped bytes filled by 0xFF.
fn read_output(
    prog: &mut dyn Programmer,
    chip: &ChipSpec,
    range: ByteRange,
    cancel: &CancelToken,
    phase: Phase,
    progress: &mut dyn FnMut(Progress),
) -> Result<ReadOutput> {
    range.validate(chip.size_bytes, "read")?;
    if range.len == 0 {
        return Ok(ReadOutput::simple(Vec::new()));
    }
    if uses_high_level_protocol(prog, chip) {
        let mut mapped = |p: Progress| progress(progress_in_range(range, Progress { phase, ..p }));
        return Ok(ReadOutput::simple(prog.read_memory(
            chip,
            range,
            cancel,
            &mut mapped,
        )?));
    }
    match &chip.geometry {
        ChipGeometry::SpiNor { .. } => {
            let mut mapped =
                |p: Progress| progress(progress_in_range(range, Progress { phase, ..p }));
            let mut nor = SpiNor::new(prog, chip)?;
            Ok(ReadOutput::simple(nor.read(range, cancel, &mut mapped)?))
        }
        ChipGeometry::I2cEeprom { .. } => {
            let mut mapped =
                |p: Progress| progress(progress_in_range(range, Progress { phase, ..p }));
            let mut eeprom = I2cEeprom::new(prog, chip)?;
            Ok(ReadOutput::simple(eeprom.read(
                range,
                cancel,
                &mut mapped,
            )?))
        }
        ChipGeometry::Microwire { .. } => {
            let mut mapped =
                |p: Progress| progress(progress_in_range(range, Progress { phase, ..p }));
            let mut mw = Microwire::new(prog, chip)?;
            Ok(ReadOutput::simple(mw.read_bytes(
                range,
                cancel,
                &mut mapped,
            )?))
        }
        ChipGeometry::SpiEeprom25 { .. }
        | ChipGeometry::SpiEeprom95 { .. }
        | ChipGeometry::DataFlash45 { .. }
        | ChipGeometry::SwdArm { .. } => Err(Error::Unsupported(format!(
            "{}: 当前编程器的原始协议不支持 {}，请使用 XTW-3 高级内存模式",
            chip.name,
            chip.family.label()
        ))),
        ChipGeometry::SpiNand {
            page_size,
            oob_size,
            ..
        } => {
            let mut nand = SpiNand::new(prog, chip)?;
            let geom = nand.geometry();
            let page = u64::from(*page_size);
            let oob = *oob_size;
            let start_page = range.offset / page;
            let last_page = (range.offset + range.len - 1) / page;
            let page_count = last_page - start_page + 1;
            let mut main = vec![0xFFu8; range.len as usize];
            let mut spare = vec![0xFFu8; (page_count * u64::from(oob)) as usize];
            let mut bad_blocks = Vec::new();
            let mut skipped = Vec::new();
            let mut ecc_corrected = 0u64;
            let mut current_block = u64::MAX;
            let mut block_bad = false;
            let ppb = u64::from(geom.pages_per_block);
            for page_index in start_page..=last_page {
                cancel.checkpoint()?;
                let block = page_index / ppb;
                if block != current_block {
                    current_block = block;
                    block_bad = nand.is_bad_block(block, cancel)?;
                    if block_bad {
                        bad_blocks.push(block);
                    }
                }
                let page_range = ByteRange::new(page_index * page, page);
                let overlap = range.intersection(page_range);
                if block_bad {
                    if let Some(inter) = overlap {
                        skipped.push(inter);
                    }
                } else {
                    let data: NandPage = nand.read_page(page_index, true, cancel)?;
                    if SpiNand::ecc_status(data.status) == 1 {
                        ecc_corrected += 1;
                    }
                    if let Some(inter) = overlap {
                        let dst = (inter.offset - range.offset) as usize;
                        let src = (inter.offset - page_index * page) as usize;
                        main[dst..dst + inter.len as usize]
                            .copy_from_slice(&data.main[src..src + inter.len as usize]);
                    }
                    let spare_dst = ((page_index - start_page) * u64::from(oob)) as usize;
                    spare[spare_dst..spare_dst + oob as usize].copy_from_slice(&data.spare);
                }
                progress(progress_in_range(
                    range,
                    Progress::new(
                        phase,
                        (page_index - start_page + 1) * page,
                        page_count * page,
                    ),
                ));
            }
            skipped = ByteRange::merge(skipped);
            Ok(ReadOutput {
                main,
                spare,
                spare_page_start: start_page,
                oob_size: oob,
                bad_blocks,
                skipped,
                ecc_corrected,
            })
        }
        ChipGeometry::Unsupported { reason } => Err(Error::Unsupported(reason.clone())),
    }
}

/// Compare one buffer against a chip readback over the whole range, counting
/// every mismatch (natural byte order, first mismatch preserved) instead of
/// stopping at the first difference. Skipped bad-block bytes are excluded.
fn compare_verify_buffer(
    range: ByteRange,
    readback: &[u8],
    skipped: &[ByteRange],
    expected: &[u8],
) -> BufferVerifyStatus {
    debug_assert_eq!(readback.len(), expected.len());
    let mut checked_bytes = 0u64;
    let mut mismatch_bytes = 0u64;
    let mut first_mismatch = None;
    for (index, want) in expected.iter().enumerate() {
        let offset = range.offset + index as u64;
        if is_skipped(skipped, offset) {
            continue;
        }
        checked_bytes += 1;
        let actual = readback[index];
        if actual != *want {
            mismatch_bytes += 1;
            if first_mismatch.is_none() {
                first_mismatch = Some(VerifyMismatchInfo {
                    offset,
                    expected: *want,
                    actual,
                });
            }
        }
    }
    match first_mismatch {
        Some(first_mismatch) => BufferVerifyStatus::Mismatch {
            checked_bytes,
            mismatch_bytes,
            first_mismatch,
        },
        None => BufferVerifyStatus::Match { checked_bytes },
    }
}

fn read_nand_block(
    prog: &mut dyn Programmer,
    chip: &ChipSpec,
    block: u64,
    cancel: &CancelToken,
    report: &mut OperationReport,
) -> Result<(Vec<u8>, Vec<u8>)> {
    let mut nand = SpiNand::new(prog, chip)?;
    let geom = nand.geometry();
    let page = geom.page_size as usize;
    let oob = geom.oob_size as usize;
    let ppb = geom.pages_per_block as usize;
    let mut main = Vec::with_capacity(page * ppb);
    let mut spare = Vec::with_capacity(oob * ppb);
    let mut corrected = 0u64;
    let first = block * u64::from(geom.pages_per_block);
    for index in 0..ppb {
        cancel.checkpoint()?;
        let data = nand.read_page(first + index as u64, true, cancel)?;
        if SpiNand::ecc_status(data.status) == 1 {
            corrected += 1;
        }
        main.extend_from_slice(&data.main);
        spare.extend_from_slice(&data.spare);
    }
    report.bytes_read += (main.len() + spare.len()) as u64;
    report.ecc_corrected_pages += corrected;
    Ok((main, spare))
}

struct ModifySink<'a> {
    cancel: &'a CancelToken,
    report: &'a mut OperationReport,
    modified: &'a mut bool,
    progress: &'a mut dyn FnMut(Progress),
}

/// Direct skip-blank write path. Blankness is judged solely from the write
/// buffer: all-0xFF pages are skipped and remaining pages are programmed
/// directly, with no read, erase, blank check or differential RMW. When the
/// user also selected differential write, only a log note reminds them that
/// blank checking was not performed automatically.
#[allow(clippy::too_many_arguments)]
fn skip_blank_direct_write(
    prog: &mut dyn Programmer,
    chip: &ChipSpec,
    range: ByteRange,
    buffers: &DualBuffer,
    options: &OperationOptions,
    cancel: &CancelToken,
    report: &mut OperationReport,
    modified: &mut bool,
    progress: &mut dyn FnMut(Progress),
) -> Result<()> {
    if range.len == 0 {
        return Ok(());
    }
    if options.write_mode == WriteMode::Differential {
        report.notes.push(
            "跳空+差分：不会自动查空，直接按写入缓冲执行跳空写入；请先确认芯片为空（可先执行查空/擦除），否则请关闭跳空以使用差分 RMW".into(),
        );
    }
    let desired = buffers
        .write_buffer()
        .get(range.offset, range.len as usize)?;
    let desired_spare = buffers
        .write_buffer()
        .spare_edited()
        .then(|| buffers.write_buffer().spare());
    let mut direct_options = *options;
    direct_options.write_mode = WriteMode::Full;
    let mut sink = ModifySink {
        cancel,
        report,
        modified,
        progress,
    };
    modify_chip(
        prog,
        chip,
        range,
        Some(desired),
        ModifyMode::Write,
        &direct_options,
        Some(buffers.read_buffer()),
        desired_spare,
        &mut sink,
    )?;
    Ok(())
}

/// Split `range` into real-time differential segments aligned to hardware
/// erase units: SPI NOR erase units (including non-uniform bands) and SPI NAND
/// blocks, clipped to the requested range. I2C EEPROM and Microwire have no
/// erase unit and keep the range as a single segment.
pub fn differential_segments(chip: &ChipSpec, range: ByteRange) -> Result<Vec<ByteRange>> {
    range.validate(chip.size_bytes, "differential write")?;
    if range.len == 0 {
        return Ok(Vec::new());
    }
    let mut segments = Vec::new();
    match &chip.geometry {
        ChipGeometry::SpiNor { erase_map, .. } => {
            for unit in erase_map.units_intersecting(range) {
                if let Some(part) = ByteRange::new(unit.offset, unit.len).intersection(range) {
                    segments.push(part);
                }
            }
        }
        ChipGeometry::SpiNand {
            page_size,
            pages_per_block,
            ..
        } => {
            let block = u64::from(*page_size) * u64::from(*pages_per_block);
            if block == 0 {
                return Err(Error::Protocol("NAND block size is zero".into()));
            }
            let Some(range_end) = range.end() else {
                return Err(Error::InvalidArgument(
                    "differential write: range offset + length overflows u64".into(),
                ));
            };
            let first_block = range.offset / block;
            let last_block = (range_end - 1) / block;
            for block_index in first_block..=last_block {
                let unit = ByteRange::new(block_index * block, block);
                if let Some(part) = unit.intersection(range) {
                    segments.push(part);
                }
            }
        }
        ChipGeometry::I2cEeprom { .. }
        | ChipGeometry::Microwire { .. }
        | ChipGeometry::SpiEeprom25 { .. }
        | ChipGeometry::SpiEeprom95 { .. }
        | ChipGeometry::DataFlash45 { .. }
        | ChipGeometry::SwdArm { .. } => {
            segments.push(range);
        }
        ChipGeometry::Unsupported { reason } => return Err(Error::Unsupported(reason.clone())),
    }
    Ok(segments)
}

/// Differential write: consult the read-buffer snapshot, compute the changed
/// byte runs inside `range`, and reduce them to the minimum hardware work
/// clusters (erase units for NOR, pages for I2C, words for Microwire, blocks
/// for NAND) before invoking the same per-family RMW engine.
fn write_differential(
    prog: &mut dyn Programmer,
    chip: &ChipSpec,
    range: ByteRange,
    buffers: &DualBuffer,
    options: &OperationOptions,
    sink: &mut ModifySink<'_>,
) -> Result<()> {
    if range.len == 0 {
        return Ok(());
    }
    buffers.require_read_coverage(range)?;
    let diff = buffers.diff(range)?;
    let spare_edit = chip.is_nand() && buffers.write_buffer().spare_edited();
    if diff.is_empty() && !spare_edit {
        sink.report.notes.push(format!(
            "全量差分：读出缓冲与写入缓冲在 0x{:x}..0x{:x} 内一致，没有需要写入的差异",
            range.offset,
            range.end().unwrap_or(range.offset)
        ));
        return Ok(());
    }
    if diff.is_empty() {
        sink.report.notes.push(format!(
            "全量差分：主存储区在 0x{:x}..0x{:x} 内一致，仅处理 NAND 备用区修改",
            range.offset,
            range.end().unwrap_or(range.offset)
        ));
    } else {
        sink.report.notes.push(format!(
            "全量差分：{} 字节不同（{} 段），仅处理受影响的最小单元",
            diff.changed_bytes,
            diff.changed.len()
        ));
    }
    let clusters = if diff.is_empty() {
        differential_clusters(chip, range, std::slice::from_ref(&range))?
    } else {
        differential_clusters(chip, range, &diff.changed)?
    };
    if clusters.is_empty() {
        return Ok(());
    }
    // On-chip fast verification is a whole-range operation: running it once
    // after all RMW clusters avoids re-sending 0x39/0x3E for every cluster.
    let defer_fast_verify = options.verify && options.fast_verify;
    let mut modify_options = *options;
    if defer_fast_verify {
        modify_options.verify = false;
    }
    for cluster in clusters {
        let desired = buffers
            .write_buffer()
            .get(cluster.offset, cluster.len as usize)?;
        let cancel = sink.cancel;
        let report = &mut *sink.report;
        let modified = &mut *sink.modified;
        let progress = &mut *sink.progress;
        let mut segment_progress = |event: Progress| {
            let offset = event.offset.unwrap_or(cluster.offset);
            let segment = event
                .segment
                .unwrap_or_else(|| rmw_progress_segment(chip, offset, cluster));
            progress(Progress {
                offset: Some(offset),
                segment: Some(segment),
                ..event
            });
        };
        let mut cluster_sink = ModifySink {
            cancel,
            report,
            modified,
            progress: &mut segment_progress,
        };
        let desired_spare = buffers
            .write_buffer()
            .spare_edited()
            .then(|| buffers.write_buffer().spare());
        modify_chip(
            prog,
            chip,
            cluster,
            Some(desired),
            ModifyMode::Write,
            &modify_options,
            Some(buffers.read_buffer()),
            desired_spare,
            &mut cluster_sink,
        )?;
    }
    if defer_fast_verify && *sink.modified {
        let expected = buffers
            .write_buffer()
            .get(range.offset, range.len as usize)?;
        let cancel = sink.cancel;
        let report = &mut *sink.report;
        let progress = &mut *sink.progress;
        verify_range_expected(prog, chip, range, expected, true, cancel, progress, report)?;
    }
    Ok(())
}

/// Merge changed byte runs into contiguous hardware work units and clip them
/// to the requested target range.
fn differential_clusters(
    chip: &ChipSpec,
    range: ByteRange,
    changed: &[ByteRange],
) -> Result<Vec<ByteRange>> {
    if changed.is_empty() {
        return Ok(Vec::new());
    }
    match &chip.geometry {
        ChipGeometry::SpiNor { erase_map, .. } => {
            let mut intervals: Vec<(u64, u64)> = Vec::new();
            for run in changed {
                for unit in erase_map.units_intersecting(*run) {
                    intervals.push((unit.offset, unit.len));
                }
            }
            Ok(merge_and_clip(intervals, range))
        }
        ChipGeometry::I2cEeprom { page_size, .. }
        | ChipGeometry::SpiEeprom25 { page_size, .. }
        | ChipGeometry::SpiEeprom95 { page_size, .. }
        | ChipGeometry::DataFlash45 { page_size, .. }
        | ChipGeometry::SwdArm { page_size } => {
            let page = u64::from(*page_size);
            if page == 0 {
                return Err(Error::Protocol("page size is zero".into()));
            }
            // Group changed bytes per page but keep the tight changed span
            // inside each page so a single-byte patch writes one byte.
            let mut pages: std::collections::BTreeMap<u64, (u64, u64)> =
                std::collections::BTreeMap::new();
            for run in changed {
                let mut pos = run.offset;
                let end = run.offset + run.len;
                while pos < end {
                    let page_index = pos / page;
                    let page_end = (page_index + 1) * page;
                    let segment_end = end.min(page_end);
                    let entry = pages.entry(page_index).or_insert((pos, segment_end));
                    entry.0 = entry.0.min(pos);
                    entry.1 = entry.1.max(segment_end);
                    pos = segment_end;
                }
            }
            let mut clusters: Vec<ByteRange> = Vec::new();
            for (_, (start, end)) in pages {
                if let Some(last) = clusters.last_mut()
                    && last.offset + last.len == start
                {
                    last.len = end - last.offset;
                    continue;
                }
                clusters.push(ByteRange::new(start, end - start));
            }
            Ok(clusters
                .into_iter()
                .filter_map(|cluster| cluster.intersection(range))
                .collect())
        }
        ChipGeometry::Microwire { org_bits, .. } => {
            let word_bytes = u64::from(*org_bits / 8).max(1);
            let mut intervals: Vec<(u64, u64)> = Vec::new();
            for run in changed {
                if run.len == 0 {
                    continue;
                }
                let first_word = run.offset / word_bytes;
                let last_word = (run.offset + run.len - 1) / word_bytes;
                let start = first_word * word_bytes;
                let end = (last_word + 1) * word_bytes;
                intervals.push((start, end - start));
            }
            Ok(merge_and_clip(intervals, range))
        }
        ChipGeometry::SpiNand {
            page_size,
            pages_per_block,
            ..
        } => {
            let block = u64::from(*page_size) * u64::from(*pages_per_block);
            if block == 0 {
                return Err(Error::Protocol("NAND block size is zero".into()));
            }
            let mut intervals: Vec<(u64, u64)> = Vec::new();
            for run in changed {
                if run.len == 0 {
                    continue;
                }
                let first_block = run.offset / block;
                let last_block = (run.offset + run.len - 1) / block;
                let start = first_block * block;
                let end = (last_block + 1) * block;
                intervals.push((start, end - start));
            }
            Ok(merge_and_clip(intervals, range))
        }
        ChipGeometry::Unsupported { reason } => Err(Error::Unsupported(reason.clone())),
    }
}

fn merge_and_clip(mut intervals: Vec<(u64, u64)>, range: ByteRange) -> Vec<ByteRange> {
    intervals.retain(|(_, len)| *len != 0);
    intervals.sort_by_key(|(offset, _)| *offset);
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(intervals.len());
    for (offset, len) in intervals {
        let end = offset.saturating_add(len);
        if let Some(last) = merged.last_mut() {
            let last_end = last.0.saturating_add(last.1);
            if offset <= last_end {
                let new_end = last_end.max(end);
                last.1 = new_end - last.0;
                continue;
            }
        }
        merged.push((offset, end - offset));
    }
    merged
        .into_iter()
        .filter_map(|(offset, len)| ByteRange::new(offset, len).intersection(range))
        .collect()
}

#[derive(Debug, Clone, Copy, Default)]
struct BlankEraseStats {
    blank_units: u64,
    blank_bytes: u64,
    nonblank_units: u64,
    nonblank_bytes: u64,
}

/// Read all affected NOR erase units in one contiguous pass and split the
/// result back into per-unit buffers. This uses the normal read path (raw SPI
/// or the high-level engine) so skip-blank erase really performs a fresh
/// chip read before deciding which units to erase.
fn read_nor_erase_units(
    prog: &mut dyn Programmer,
    chip: &ChipSpec,
    affected: &[crate::model::EraseUnit],
    cancel: &CancelToken,
    progress: &mut dyn FnMut(Progress),
    report: &mut OperationReport,
) -> Result<Vec<(crate::model::EraseUnit, Vec<u8>)>> {
    if affected.is_empty() {
        return Ok(Vec::new());
    }
    let span_start = affected[0].offset;
    let mut expected = span_start;
    for unit in affected {
        if unit.offset != expected {
            return Err(Error::Internal(format!(
                "NOR erase units are not contiguous at 0x{:x}",
                unit.offset
            )));
        }
        expected = unit
            .offset
            .checked_add(unit.len)
            .ok_or_else(|| Error::Internal("NOR erase unit range overflow".into()))?;
    }
    let span = ByteRange::new(span_start, expected - span_start);
    let out = read_output(prog, chip, span, cancel, Phase::Reading, progress)?;
    report.bytes_read += out.main.len() as u64;
    let mut units = Vec::with_capacity(affected.len());
    let mut pos = 0usize;
    for unit in affected {
        let len = usize::try_from(unit.len)
            .map_err(|_| Error::InvalidArgument("erase unit length overflow".into()))?;
        let end = pos
            .checked_add(len)
            .ok_or_else(|| Error::InvalidArgument("erase unit slice overflow".into()))?;
        let data = out.main.get(pos..end).ok_or_else(|| {
            Error::Internal(format!(
                "short read for erase unit at 0x{:x}: got {} bytes, need {}",
                unit.offset,
                out.main.len(),
                end
            ))
        })?;
        units.push((*unit, data.to_vec()));
        pos = end;
    }
    Ok(units)
}

fn blank_erase_stats(
    range: ByteRange,
    preserve_outside: bool,
    units: &[(crate::model::EraseUnit, Vec<u8>)],
) -> BlankEraseStats {
    let mut stats = BlankEraseStats::default();
    for (unit, data) in units {
        let blank = if preserve_outside {
            match range.intersection(ByteRange::new(unit.offset, unit.len)) {
                Some(inter) => {
                    let start = (inter.offset - unit.offset) as usize;
                    let end = start.saturating_add(inter.len as usize);
                    data.get(start..end)
                        .is_some_and(|slice| slice.iter().all(|byte| *byte == 0xFF))
                }
                None => true,
            }
        } else {
            data.iter().all(|byte| *byte == 0xFF)
        };
        if blank {
            stats.blank_units += 1;
            stats.blank_bytes += unit.len;
        } else {
            stats.nonblank_units += 1;
            stats.nonblank_bytes += unit.len;
        }
    }
    stats
}

fn record_skip_blank_erase_plan(
    report: &mut OperationReport,
    stats: BlankEraseStats,
    erased_units: u64,
    erased_bytes: u64,
) {
    report.skipped_blank_erase_units += stats.blank_units;
    report.skipped_blank_erase_bytes += stats.blank_bytes;
    if erased_units == 0 {
        report.notes.push(format!(
            "跳空擦除：目标范围已经全为 0xFF，跳过 {} 个空白擦除单元（{}），未执行擦除",
            stats.blank_units,
            crate::fmt_size(stats.blank_bytes)
        ));
    } else {
        report.notes.push(format!(
            "跳空擦除：读取后跳过 {} 个空白擦除单元（{}），擦除 {} 个非空擦除单元（{}）",
            stats.blank_units,
            crate::fmt_size(stats.blank_bytes),
            erased_units,
            crate::fmt_size(erased_bytes)
        ));
    }
}

#[allow(clippy::too_many_arguments)]
fn modify_chip(
    prog: &mut dyn Programmer,
    chip: &ChipSpec,
    range: ByteRange,
    desired: Option<&[u8]>,
    mode: ModifyMode,
    options: &OperationOptions,
    baseline: Option<&ReadBuffer>,
    desired_spare: Option<&[u8]>,
    sink: &mut ModifySink<'_>,
) -> Result<()> {
    if range.len == 0 {
        return Ok(());
    }
    if let Some(data) = desired
        && data.len() as u64 != range.len
    {
        return Err(Error::InvalidArgument(
            "desired data length does not match range".into(),
        ));
    }
    if uses_high_level_protocol(prog, chip) {
        return modify_memory_programmer(prog, chip, range, desired, mode, options, baseline, sink);
    }
    match &chip.geometry {
        ChipGeometry::SpiNor { .. } => {
            modify_nor(prog, chip, range, desired, mode, options, baseline, sink)
        }
        ChipGeometry::I2cEeprom { .. } => {
            modify_i2c(prog, chip, range, desired, mode, options, baseline, sink)
        }
        ChipGeometry::Microwire { .. } => {
            modify_microwire(prog, chip, range, desired, mode, options, baseline, sink)
        }
        ChipGeometry::SpiEeprom25 { .. }
        | ChipGeometry::SpiEeprom95 { .. }
        | ChipGeometry::DataFlash45 { .. }
        | ChipGeometry::SwdArm { .. } => Err(Error::Unsupported(format!(
            "{}: 当前编程器的原始协议不支持 {}，请使用 XTW-3 高级内存模式",
            chip.name,
            chip.family.label()
        ))),
        ChipGeometry::SpiNand { .. } => modify_nand(
            prog,
            chip,
            range,
            desired,
            desired_spare,
            mode,
            options,
            baseline,
            sink,
        ),
        ChipGeometry::Unsupported { reason } => Err(Error::Unsupported(reason.clone())),
    }
}

#[allow(clippy::too_many_arguments)]
fn modify_memory_programmer(
    prog: &mut dyn Programmer,
    chip: &ChipSpec,
    range: ByteRange,
    desired: Option<&[u8]>,
    mode: ModifyMode,
    options: &OperationOptions,
    baseline: Option<&ReadBuffer>,
    sink: &mut ModifySink<'_>,
) -> Result<()> {
    let cancel: &CancelToken = sink.cancel;
    let report: &mut OperationReport = &mut *sink.report;
    let modified: &mut bool = &mut *sink.modified;
    let progress: &mut dyn FnMut(Progress) = &mut *sink.progress;
    match mode {
        ModifyMode::Erase => {
            let is_nor = matches!(chip.geometry, ChipGeometry::SpiNor { .. });
            let full_units_selected = matches!(&chip.geometry, ChipGeometry::SpiNor { erase_map, .. } if erase_map.units_intersecting(range).iter().all(|unit| range.offset <= unit.offset && range.end().is_some_and(|end| end >= unit.offset + unit.len)));
            let partial_erase = is_nor && prog.supports_partial_erase(chip);
            let read_before_erase = is_nor
                && (options.skip_blank
                    || (options.preserve_outside && partial_erase && !full_units_selected));
            if read_before_erase {
                let ChipGeometry::SpiNor { erase_map, .. } = &chip.geometry else {
                    unreachable!()
                };
                let affected = erase_map.units_intersecting(range);
                let current_units =
                    read_nor_erase_units(prog, chip, &affected, cancel, progress, report)?;
                if options.skip_blank && !partial_erase {
                    let stats = blank_erase_stats(range, options.preserve_outside, &current_units);
                    if stats.nonblank_units == 0 {
                        report.skipped_units += stats.blank_units;
                        record_skip_blank_erase_plan(report, stats, 0, 0);
                        return Ok(());
                    }
                    report.notes.push(format!(
                        "跳空擦除：读取后检测到 {} 个非空擦除单元（{}），当前编程器不支持按擦除单元局部擦除，将执行原范围擦除",
                        stats.nonblank_units,
                        crate::fmt_size(stats.nonblank_bytes)
                    ));
                } else {
                    let preserve_outside = options.preserve_outside;
                    let plan = crate::plan::plan_nor_erase(
                        chip,
                        range,
                        preserve_outside,
                        &current_units,
                        false,
                    )?;
                    report.skipped_units += plan.unchanged_units as u64;
                    if options.skip_blank {
                        let stats = blank_erase_stats(range, preserve_outside, &current_units);
                        let erased_bytes =
                            plan.erase_units.iter().map(|unit| unit.len).sum::<u64>();
                        record_skip_blank_erase_plan(
                            report,
                            stats,
                            plan.erase_units.len() as u64,
                            erased_bytes,
                        );
                    } else if plan.is_noop() {
                        report
                            .notes
                            .push("目标范围已经为全 0xFF，没有执行擦除或回写".into());
                    }
                    if plan.is_noop() {
                        return Ok(());
                    }
                    *modified = true;
                    if !plan.erase_units.is_empty() {
                        let mut groups: Vec<ByteRange> = Vec::new();
                        for unit in &plan.erase_units {
                            if let Some(last) = groups.last_mut()
                                && last.offset + last.len == unit.offset
                            {
                                last.len += unit.len;
                            } else {
                                groups.push(ByteRange::new(unit.offset, unit.len));
                            }
                        }
                        for group in &groups {
                            cancel.checkpoint()?;
                            let mut ep = |p: Progress| {
                                progress(Progress {
                                    phase: Phase::Erasing,
                                    ..progress_in_range(*group, p)
                                })
                            };
                            prog.erase_memory(chip, *group, cancel, &mut ep)?;
                        }
                        report.bytes_erased +=
                            plan.erase_units.iter().map(|unit| unit.len).sum::<u64>();
                    }
                    if !plan.program_pages.is_empty() {
                        let mut index = 0usize;
                        while index < plan.program_pages.len() {
                            let start = plan.program_pages[index].offset;
                            let mut expected = start;
                            let mut bytes = Vec::new();
                            while index < plan.program_pages.len() {
                                let page = &plan.program_pages[index];
                                if page.offset != expected {
                                    break;
                                }
                                bytes.extend_from_slice(&page.data);
                                expected += page.data.len() as u64;
                                index += 1;
                            }
                            if bytes.is_empty() {
                                index += 1;
                                continue;
                            }
                            let program_range = ByteRange::new(start, bytes.len() as u64);
                            let mut wp = |p: Progress| {
                                progress(Progress {
                                    phase: Phase::Programming,
                                    ..progress_in_range(program_range, p)
                                })
                            };
                            cancel.checkpoint()?;
                            prog.write_memory(chip, program_range, &bytes, cancel, &mut wp)?;
                        }
                        report.bytes_written += plan
                            .program_pages
                            .iter()
                            .map(|page| page.data.len() as u64)
                            .sum::<u64>();
                    }
                    return Ok(());
                }
            }
            *modified = true;
            let mut ep = |p: Progress| {
                progress(Progress {
                    phase: Phase::Erasing,
                    ..progress_in_range(range, p)
                })
            };
            prog.erase_memory(chip, range, cancel, &mut ep)?;
            report.bytes_erased += match &chip.geometry {
                ChipGeometry::SpiNor { erase_map, .. } => erase_map
                    .units_intersecting(range)
                    .iter()
                    .map(|unit| unit.len)
                    .sum(),
                _ => range.len,
            };
        }
        ModifyMode::Write => {
            let data = desired.expect("write requires desired data");
            if options.write_mode == WriteMode::Differential
                && matches!(chip.geometry, ChipGeometry::SpiNor { .. })
            {
                // High-level programmers (XTW-5) only expose block erase and
                // page programming. Build the same baseline-based RMW plan as
                // the raw NOR path: read full affected erase units, erase only
                // units needing a 0->1 bit transition, restore outside bytes
                // from the baseline, and program only changed pages.
                let ChipGeometry::SpiNor { erase_map, .. } = &chip.geometry else {
                    unreachable!()
                };
                let affected = erase_map.units_intersecting(range);
                let mut current_units: Vec<(crate::model::EraseUnit, Vec<u8>)> =
                    Vec::with_capacity(affected.len());
                for unit in affected {
                    let unit_range = ByteRange::new(unit.offset, unit.len);
                    let current = match baseline {
                        Some(read) if read.covers(unit_range) => {
                            read.get(unit.offset, unit.len as usize)?.to_vec()
                        }
                        _ => {
                            let bytes = read_output(
                                prog,
                                chip,
                                unit_range,
                                cancel,
                                Phase::Reading,
                                progress,
                            )?;
                            report.bytes_read += unit.len;
                            bytes.main
                        }
                    };
                    current_units.push((unit, current));
                }
                let plan =
                    crate::plan::plan_nor_write(chip, range, data, &current_units, options.verify)?;
                report.skipped_units += plan.unchanged_units as u64;
                if !plan.is_noop() {
                    *modified = true;
                    if !plan.erase_units.is_empty() {
                        let mut groups: Vec<ByteRange> = Vec::new();
                        for unit in &plan.erase_units {
                            if let Some(last) = groups.last_mut()
                                && last.offset + last.len == unit.offset
                            {
                                last.len += unit.len;
                            } else {
                                groups.push(ByteRange::new(unit.offset, unit.len));
                            }
                        }
                        for group in &groups {
                            cancel.checkpoint()?;
                            let mut ep = |p: Progress| {
                                progress(Progress {
                                    phase: Phase::Erasing,
                                    ..progress_in_range(*group, p)
                                })
                            };
                            prog.erase_memory(chip, *group, cancel, &mut ep)?;
                        }
                        report.bytes_erased +=
                            plan.erase_units.iter().map(|unit| unit.len).sum::<u64>();
                    }
                    if !plan.program_pages.is_empty() {
                        let mut index = 0usize;
                        while index < plan.program_pages.len() {
                            let start = plan.program_pages[index].offset;
                            let mut expected = start;
                            let mut bytes = Vec::new();
                            while index < plan.program_pages.len() {
                                let page = &plan.program_pages[index];
                                if page.offset != expected {
                                    break;
                                }
                                bytes.extend_from_slice(&page.data);
                                expected += page.data.len() as u64;
                                index += 1;
                            }
                            if bytes.is_empty() {
                                index += 1;
                                continue;
                            }
                            let program_range = ByteRange::new(start, bytes.len() as u64);
                            let mut wp = |p: Progress| {
                                progress(Progress {
                                    phase: Phase::Programming,
                                    ..progress_in_range(program_range, p)
                                })
                            };
                            cancel.checkpoint()?;
                            prog.write_memory(chip, program_range, &bytes, cancel, &mut wp)?;
                        }
                        report.bytes_written += plan
                            .program_pages
                            .iter()
                            .map(|page| page.data.len() as u64)
                            .sum::<u64>();
                    }
                }
            } else if options.skip_blank && matches!(chip.geometry, ChipGeometry::SpiNor { .. }) {
                direct_skip_blank_memory_programmer(
                    prog, chip, range, data, cancel, progress, report, modified,
                )?;
            } else {
                *modified = true;
                let mut wp = |p: Progress| {
                    progress(Progress {
                        phase: Phase::Programming,
                        ..progress_in_range(range, p)
                    })
                };
                prog.write_memory(chip, range, data, cancel, &mut wp)?;
                report.bytes_written += range.len;
            }
            if options.verify {
                verify_range_expected(
                    prog,
                    chip,
                    range,
                    data,
                    options.fast_verify,
                    cancel,
                    progress,
                    report,
                )?;
            }
        }
    }
    Ok(())
}

/// High-level (XTW-5) direct skip-blank write: build NOR pages from the write
/// buffer, skip all-0xFF pages, and program contiguous non-blank page groups.
#[allow(clippy::too_many_arguments)]
fn direct_skip_blank_memory_programmer(
    prog: &mut dyn Programmer,
    chip: &ChipSpec,
    range: ByteRange,
    data: &[u8],
    cancel: &CancelToken,
    progress: &mut dyn FnMut(Progress),
    report: &mut OperationReport,
    modified: &mut bool,
) -> Result<()> {
    let plan = build_nor_pages(chip, range, data, true)?;
    record_skip_blank_plan(report, &plan);
    if plan.pages.is_empty() {
        return Ok(());
    }
    *modified = true;
    let total: u64 = plan.pages.iter().map(|page| page.data.len() as u64).sum();
    let mut index = 0usize;
    while index < plan.pages.len() {
        let start = plan.pages[index].offset;
        let mut expected = start;
        let mut bytes = Vec::new();
        while index < plan.pages.len() {
            let page = &plan.pages[index];
            if page.offset != expected {
                break;
            }
            bytes.extend_from_slice(&page.data);
            expected += page.data.len() as u64;
            index += 1;
        }
        if bytes.is_empty() {
            index += 1;
            continue;
        }
        let program_range = ByteRange::new(start, bytes.len() as u64);
        let mut wp = |p: Progress| {
            progress(Progress {
                phase: Phase::Programming,
                ..progress_in_range(range, p)
            })
        };
        cancel.checkpoint()?;
        prog.write_memory(chip, program_range, &bytes, cancel, &mut wp)?;
    }
    report.bytes_written += total;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn verify_range_expected(
    prog: &mut dyn Programmer,
    chip: &ChipSpec,
    range: ByteRange,
    expected: &[u8],
    fast_verify: bool,
    cancel: &CancelToken,
    progress: &mut dyn FnMut(Progress),
    report: &mut OperationReport,
) -> Result<()> {
    if fast_verify {
        if !prog.supports_fast_verify_chip(chip) {
            return Err(Error::Unsupported(
                "当前编程器/固件不支持固件内快速校验（需要 XTW-5 .8C/.8K/.8P 固件与 SPI NOR 芯片）"
                    .into(),
            ));
        }
        let expected_crc = crate::crc32::crc32(expected);
        let actual_crc = {
            let mut mapped = |event: Progress| {
                progress(progress_in_range(
                    range,
                    Progress {
                        phase: Phase::Verifying,
                        ..event
                    },
                ))
            };
            prog.verify_memory_crc32(chip, range, cancel, &mut mapped)?
        };
        report.bytes_read += range.len;
        record_verify_crc_value(report, range, actual_crc);
        if actual_crc == expected_crc {
            report.verified = true;
            push_note_once(
                report,
                "快速校验通过",
                format!(
                    "快速校验通过：MCU 内部读取并计算 CRC32=0x{actual_crc:08X}（无 USB 数据回传）"
                ),
            );
            return Ok(());
        }
        push_note_once(
            report,
            "快速校验 CRC32 不一致",
            format!(
                "快速校验 CRC32 不一致（写入缓冲 0x{expected_crc:08X}，芯片 0x{actual_crc:08X}）；校验失败，不执行 USB 慢速回退。请检查连接/接触并重刷，或使用“读出”进行手动慢速校验"
            ),
        );
        return Err(Error::VerifyCrcMismatch {
            expected: expected_crc,
            actual: actual_crc,
        });
    }
    let actual = read_output(prog, chip, range, cancel, Phase::Verifying, progress)?;
    report.bytes_read += actual.main.len() as u64;
    record_verify_crc(report, range, &actual.main);
    compare_bytes(range.offset, expected, &actual.main)?;
    report.verified = true;
    Ok(())
}

fn verify_nor_range(
    prog: &mut dyn Programmer,
    chip: &ChipSpec,
    range: ByteRange,
    expected: &[u8],
    cancel: &CancelToken,
    progress: &mut dyn FnMut(Progress),
    report: &mut OperationReport,
) -> Result<()> {
    let actual = {
        let mut vp = |p: Progress| {
            progress(Progress {
                phase: Phase::Verifying,
                ..progress_in_range(range, p)
            })
        };
        let mut nor = SpiNor::new(prog, chip)?;
        nor.read(range, cancel, &mut vp)?
    };
    report.bytes_read += range.len;
    record_verify_crc(report, range, &actual);
    for (index, (want, have)) in expected.iter().zip(actual.iter()).enumerate() {
        if want != have {
            return Err(Error::VerifyMismatch {
                offset: range.offset + index as u64,
                expected: *want,
                actual: *have,
            });
        }
    }
    report.verified = true;
    Ok(())
}

struct NorPagePlan {
    pages: Vec<PageProgram>,
    skipped_blank_pages: u64,
    skipped_blank_bytes: u64,
}

fn build_nor_pages(
    chip: &ChipSpec,
    range: ByteRange,
    data: &[u8],
    skip_blank: bool,
) -> Result<NorPagePlan> {
    let ChipGeometry::SpiNor { page_size, .. } = &chip.geometry else {
        unreachable!()
    };
    let page = u64::from(*page_size);
    if page == 0 {
        return Err(Error::Protocol("SPI NOR page size is zero".into()));
    }
    if data.len() as u64 != range.len {
        return Err(Error::InvalidArgument(
            "write data length does not match range".into(),
        ));
    }
    let end = range
        .offset
        .checked_add(range.len)
        .ok_or_else(|| Error::InvalidArgument("write range overflows u64".into()))?;
    let first_page = range.offset / page * page;
    let mut pages: Vec<PageProgram> = Vec::new();
    let mut skipped_blank_pages = 0u64;
    let mut skipped_blank_bytes = 0u64;
    let mut pos = first_page;
    while pos < end {
        let page_end = (pos + page).min(chip.size_bytes);
        let page_len = (page_end - pos) as usize;
        let mut buf = vec![0xFFu8; page_len];
        let overlap_start = range.offset.max(pos);
        let overlap_end = end.min(page_end);
        if overlap_end > overlap_start {
            let dst = (overlap_start - pos) as usize;
            let src = (overlap_start - range.offset) as usize;
            let len = (overlap_end - overlap_start) as usize;
            buf[dst..dst + len].copy_from_slice(&data[src..src + len]);
        }
        if skip_blank && buf.iter().all(|byte| *byte == 0xFF) {
            skipped_blank_pages += 1;
            skipped_blank_bytes += buf.len() as u64;
        } else {
            pages.push(PageProgram {
                offset: pos,
                data: buf,
            });
        }
        pos = page_end;
    }
    Ok(NorPagePlan {
        pages,
        skipped_blank_pages,
        skipped_blank_bytes,
    })
}

fn record_skip_blank_plan(report: &mut OperationReport, plan: &NorPagePlan) {
    report.skipped_blank_pages += plan.skipped_blank_pages;
    report.skipped_blank_bytes += plan.skipped_blank_bytes;
    let programmed_pages = plan.pages.len() as u64;
    let programmed_bytes: u64 = plan.pages.iter().map(|page| page.data.len() as u64).sum();
    if plan.pages.is_empty() {
        report.notes.push(format!(
            "跳空写入：目标范围内容全为 0xFF，跳过 {} 个空白页（{}），未编程",
            plan.skipped_blank_pages,
            crate::fmt_size(plan.skipped_blank_bytes)
        ));
    } else {
        report.notes.push(format!(
            "跳空写入：跳过 {} 个全 FF 页（{}），直接编程 {} 页（{}）",
            plan.skipped_blank_pages,
            crate::fmt_size(plan.skipped_blank_bytes),
            programmed_pages,
            crate::fmt_size(programmed_bytes)
        ));
    }
}

#[allow(clippy::too_many_arguments)]
fn program_nor_range_pages(
    prog: &mut dyn Programmer,
    chip: &ChipSpec,
    range: ByteRange,
    data: &[u8],
    skip_blank: bool,
    cancel: &CancelToken,
    progress: &mut dyn FnMut(Progress),
    report: &mut OperationReport,
    modified: &mut bool,
) -> Result<()> {
    let plan = build_nor_pages(chip, range, data, skip_blank)?;
    if skip_blank {
        record_skip_blank_plan(report, &plan);
    }
    if plan.pages.is_empty() {
        return Ok(());
    }
    *modified = true;
    let total: u64 = plan.pages.iter().map(|p| p.data.len() as u64).sum();
    let mut pp = |p: Progress| {
        progress(Progress {
            phase: Phase::Programming,
            ..progress_in_range(range, p)
        })
    };
    let mut nor = SpiNor::new(prog, chip)?;
    nor.program_pages(&plan.pages, cancel, &mut pp)?;
    report.bytes_written += total;
    Ok(())
}

fn direct_nor_write(
    prog: &mut dyn Programmer,
    chip: &ChipSpec,
    range: ByteRange,
    data: &[u8],
    options: &OperationOptions,
    sink: &mut ModifySink<'_>,
) -> Result<()> {
    let cancel: &CancelToken = sink.cancel;
    let report: &mut OperationReport = &mut *sink.report;
    let modified: &mut bool = &mut *sink.modified;
    let progress: &mut dyn FnMut(Progress) = &mut *sink.progress;
    // Write is literal: program the target pages only, never erase first.
    program_nor_range_pages(
        prog,
        chip,
        range,
        data,
        options.skip_blank,
        cancel,
        progress,
        report,
        modified,
    )?;
    if options.verify {
        verify_nor_range(prog, chip, range, data, cancel, progress, report)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn modify_nor(
    prog: &mut dyn Programmer,
    chip: &ChipSpec,
    range: ByteRange,
    desired: Option<&[u8]>,
    mode: ModifyMode,
    options: &OperationOptions,
    _baseline: Option<&ReadBuffer>,
    sink: &mut ModifySink<'_>,
) -> Result<()> {
    let cancel: &CancelToken = sink.cancel;
    let report: &mut OperationReport = &mut *sink.report;
    let modified: &mut bool = &mut *sink.modified;
    let progress: &mut dyn FnMut(Progress) = &mut *sink.progress;
    let ChipGeometry::SpiNor { erase_map, .. } = &chip.geometry else {
        unreachable!()
    };
    let affected = erase_map.units_intersecting(range);
    if affected.is_empty() {
        return Ok(());
    }

    if mode == ModifyMode::Erase {
        // Erase is literal: no implicit post-erase blank-check. When
        // preserve_outside is enabled and the target is not a whole erase
        // unit, read the affected units, erase them, and restore every byte
        // outside the target (RMW). Skip-blank erase always reads first and
        // erases only units whose target data is not already all 0xFF.
        let full_units_selected = affected.iter().all(|unit| {
            range.offset <= unit.offset
                && range.end().is_some_and(|end| end >= unit.offset + unit.len)
        });
        let read_before_erase =
            options.skip_blank || (options.preserve_outside && !full_units_selected);
        if read_before_erase {
            let current_units =
                read_nor_erase_units(prog, chip, &affected, cancel, progress, report)?;
            let preserve_outside = options.preserve_outside;
            let plan =
                crate::plan::plan_nor_erase(chip, range, preserve_outside, &current_units, false)?;
            report.skipped_units += plan.unchanged_units as u64;
            if options.skip_blank {
                let stats = blank_erase_stats(range, preserve_outside, &current_units);
                let erased_bytes = plan.erase_units.iter().map(|unit| unit.len).sum::<u64>();
                record_skip_blank_erase_plan(
                    report,
                    stats,
                    plan.erase_units.len() as u64,
                    erased_bytes,
                );
            }
            if plan.is_noop() {
                if !options.skip_blank {
                    report
                        .notes
                        .push("目标范围已经为全 0xFF，没有执行擦除或回写".into());
                }
                return Ok(());
            }
            *modified = true;
            if !plan.erase_units.is_empty() {
                let total: u64 = plan.erase_units.iter().map(|u| u.len).sum();
                let mut ep = |p: Progress| {
                    progress(Progress {
                        phase: Phase::Erasing,
                        ..progress_in_range(range, p)
                    })
                };
                let mut nor = SpiNor::new(prog, chip)?;
                nor.erase_units(&plan.erase_units, cancel, &mut ep)?;
                report.bytes_erased += total;
            }
            if !plan.program_pages.is_empty() {
                let total: u64 = plan.program_pages.iter().map(|p| p.data.len() as u64).sum();
                let mut pp = |p: Progress| {
                    progress(Progress {
                        phase: Phase::Programming,
                        ..progress_in_range(range, p)
                    })
                };
                let mut nor = SpiNor::new(prog, chip)?;
                nor.program_pages(&plan.program_pages, cancel, &mut pp)?;
                report.bytes_written += total;
            }
            return Ok(());
        }
        *modified = true;
        let total: u64 = affected.iter().map(|u| u.len).sum();
        let mut ep = |p: Progress| {
            progress(Progress {
                phase: Phase::Erasing,
                ..progress_in_range(range, p)
            })
        };
        let mut nor = SpiNor::new(prog, chip)?;
        nor.erase_units(&affected, cancel, &mut ep)?;
        report.bytes_erased += total;
        return Ok(());
    }

    let data = desired.expect("write requires desired data");
    if options.write_mode == WriteMode::Differential {
        // Differential write is a read-modify-write of the affected erase
        // units: erase only when a 0->1 bit transition is required, restore
        // bytes outside the target range from the read baseline, and program
        // only pages whose final content differs from the current bytes.
        return differential_nor_write(prog, chip, range, data, options, _baseline, sink);
    }
    direct_nor_write(prog, chip, range, data, options, sink)
}

#[allow(clippy::too_many_arguments)]
fn differential_nor_write(
    prog: &mut dyn Programmer,
    chip: &ChipSpec,
    range: ByteRange,
    data: &[u8],
    options: &OperationOptions,
    baseline: Option<&ReadBuffer>,
    sink: &mut ModifySink<'_>,
) -> Result<()> {
    let cancel: &CancelToken = sink.cancel;
    let report: &mut OperationReport = &mut *sink.report;
    let modified: &mut bool = &mut *sink.modified;
    let progress: &mut dyn FnMut(Progress) = &mut *sink.progress;
    let ChipGeometry::SpiNor { erase_map, .. } = &chip.geometry else {
        unreachable!()
    };
    let affected = erase_map.units_intersecting(range);
    let mut current_units = Vec::with_capacity(affected.len());
    for unit in &affected {
        let unit_range = ByteRange::new(unit.offset, unit.len);
        let current = match baseline {
            Some(read) if read.covers(unit_range) => {
                read.get(unit.offset, unit.len as usize)?.to_vec()
            }
            _ => {
                let mut rp = |p: Progress| {
                    progress(Progress {
                        phase: Phase::Reading,
                        ..progress_in_range(unit_range, p)
                    })
                };
                let mut nor = SpiNor::new(prog, chip)?;
                let bytes = nor.read(unit_range, cancel, &mut rp)?;
                report.bytes_read += unit.len;
                bytes
            }
        };
        current_units.push((*unit, current));
    }
    let plan = crate::plan::plan_nor_write(chip, range, data, &current_units, options.verify)?;
    if plan.is_noop() {
        report.skipped_units += plan.unchanged_units as u64;
        return Ok(());
    }
    *modified = true;
    if !plan.erase_units.is_empty() {
        let total: u64 = plan.erase_units.iter().map(|u| u.len).sum();
        let mut ep = |p: Progress| {
            progress(Progress {
                phase: Phase::Erasing,
                ..progress_in_range(range, p)
            })
        };
        let mut nor = SpiNor::new(prog, chip)?;
        nor.erase_units(&plan.erase_units, cancel, &mut ep)?;
        report.bytes_erased += total;
    }
    if !plan.program_pages.is_empty() {
        let total: u64 = plan.program_pages.iter().map(|p| p.data.len() as u64).sum();
        let mut pp = |p: Progress| {
            progress(Progress {
                phase: Phase::Programming,
                ..progress_in_range(range, p)
            })
        };
        let mut nor = SpiNor::new(prog, chip)?;
        nor.program_pages(&plan.program_pages, cancel, &mut pp)?;
        report.bytes_written += total;
    }
    if options.verify {
        verify_nor_range(prog, chip, range, data, cancel, progress, report)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn modify_i2c(
    prog: &mut dyn Programmer,
    chip: &ChipSpec,
    range: ByteRange,
    desired: Option<&[u8]>,
    mode: ModifyMode,
    options: &OperationOptions,
    _baseline: Option<&ReadBuffer>,
    sink: &mut ModifySink<'_>,
) -> Result<()> {
    let cancel: &CancelToken = sink.cancel;
    let report: &mut OperationReport = &mut *sink.report;
    let modified: &mut bool = &mut *sink.modified;
    let progress: &mut dyn FnMut(Progress) = &mut *sink.progress;
    let data: Vec<u8> = match mode {
        ModifyMode::Write => desired.expect("write requires desired data").to_vec(),
        ModifyMode::Erase => vec![0xFF; range.len as usize],
    };
    *modified = true;
    {
        let mut wp = |p: Progress| {
            let phase = if mode == ModifyMode::Erase {
                Phase::Erasing
            } else {
                Phase::Programming
            };
            progress(Progress {
                phase,
                ..progress_in_range(range, p)
            })
        };
        let mut eeprom = I2cEeprom::new(prog, chip)?;
        eeprom.write(range, &data, cancel, &mut wp)?;
    }
    match mode {
        ModifyMode::Write => report.bytes_written += range.len,
        ModifyMode::Erase => {
            report.bytes_written += range.len;
            report.bytes_erased += range.len;
        }
    }
    if options.verify && mode == ModifyMode::Write {
        let actual = {
            let mut vp = |p: Progress| {
                progress(Progress {
                    phase: Phase::Verifying,
                    ..progress_in_range(range, p)
                })
            };
            let mut eeprom = I2cEeprom::new(prog, chip)?;
            eeprom.read(range, cancel, &mut vp)?
        };
        report.bytes_read += actual.len() as u64;
        record_verify_crc(report, range, &actual);
        compare_bytes(range.offset, &data, &actual)?;
        report.verified = true;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn modify_microwire(
    prog: &mut dyn Programmer,
    chip: &ChipSpec,
    range: ByteRange,
    desired: Option<&[u8]>,
    mode: ModifyMode,
    options: &OperationOptions,
    _baseline: Option<&ReadBuffer>,
    sink: &mut ModifySink<'_>,
) -> Result<()> {
    let cancel: &CancelToken = sink.cancel;
    let report: &mut OperationReport = &mut *sink.report;
    let modified: &mut bool = &mut *sink.modified;
    let progress: &mut dyn FnMut(Progress) = &mut *sink.progress;
    let wb = match &chip.geometry {
        ChipGeometry::Microwire { org_bits, .. } => u64::from(*org_bits / 8),
        _ => unreachable!(),
    };
    let start_word = range.offset / wb;
    let end_word = (range.offset + range.len).div_ceil(wb);
    let count = end_word - start_word;
    let aligned_start = start_word * wb;
    let aligned_len = count * wb;
    // Word-level read-modify-write requires existing words to preserve bytes
    // outside a partial word; this is a functional read, not a backup.
    let (current_words, current_bytes) = {
        let mut bp = |p: Progress| {
            progress(Progress {
                phase: Phase::Reading,
                ..progress_in_range(range, p)
            })
        };
        let mut mw = Microwire::new(prog, chip)?;
        let words = mw.read_words(start_word, count, cancel, &mut bp)?;
        let bytes = words_to_bytes(&words, wb);
        (words, bytes)
    };
    report.bytes_read += aligned_len;
    let mut merged = current_bytes;
    let local = (range.offset - aligned_start) as usize;
    let expected_target: Vec<u8> = match mode {
        ModifyMode::Write => {
            let data = desired.expect("write requires desired data");
            merged[local..local + range.len as usize].copy_from_slice(data);
            data.to_vec()
        }
        ModifyMode::Erase => {
            merged[local..local + range.len as usize].fill(0xFF);
            vec![0xFF; range.len as usize]
        }
    };
    let merged_words = bytes_to_words(&merged, wb);
    let changed: Vec<usize> = current_words
        .iter()
        .zip(merged_words.iter())
        .enumerate()
        .filter_map(|(i, (a, b))| (a != b).then_some(i))
        .collect();
    if changed.is_empty() {
        report.skipped_units += count;
        report.notes.push("目标字已经一致，没有执行写入".into());
        return Ok(());
    }
    *modified = true;
    let mut runs: Vec<(usize, Vec<u16>)> = Vec::new();
    for index in changed {
        match runs.last_mut() {
            Some((start, words)) if *start + words.len() == index => {
                words.push(merged_words[index]);
            }
            _ => runs.push((index, vec![merged_words[index]])),
        }
    }
    let mut written = 0u64;
    for (start_index, words) in runs {
        let mut pp = |p: Progress| {
            let phase = if mode == ModifyMode::Erase {
                Phase::Erasing
            } else {
                Phase::Programming
            };
            progress(Progress {
                phase,
                ..progress_in_range(range, p)
            })
        };
        let mut mw = Microwire::new(prog, chip)?;
        mw.write_words(start_word + start_index as u64, &words, cancel, &mut pp)?;
        written += words.len() as u64;
    }
    let bytes = written * wb;
    match mode {
        ModifyMode::Write => report.bytes_written += bytes,
        ModifyMode::Erase => {
            report.bytes_written += bytes;
            report.bytes_erased += bytes;
        }
    }
    if options.verify && mode == ModifyMode::Write {
        let actual = {
            let mut vp = |p: Progress| {
                progress(Progress {
                    phase: Phase::Verifying,
                    ..progress_in_range(range, p)
                })
            };
            let mut mw = Microwire::new(prog, chip)?;
            mw.read_bytes(range, cancel, &mut vp)?
        };
        report.bytes_read += actual.len() as u64;
        record_verify_crc(report, range, &actual);
        compare_bytes(range.offset, &expected_target, &actual)?;
        report.verified = true;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn modify_nand(
    prog: &mut dyn Programmer,
    chip: &ChipSpec,
    range: ByteRange,
    desired: Option<&[u8]>,
    desired_spare: Option<&[u8]>,
    mode: ModifyMode,
    options: &OperationOptions,
    _baseline: Option<&ReadBuffer>,
    sink: &mut ModifySink<'_>,
) -> Result<()> {
    let cancel: &CancelToken = sink.cancel;
    let report: &mut OperationReport = &mut *sink.report;
    let modified: &mut bool = &mut *sink.modified;
    let progress: &mut dyn FnMut(Progress) = &mut *sink.progress;
    let geom = chip
        .nand_geometry()
        .ok_or_else(|| Error::Protocol("invalid NAND geometry".into()))?;
    if !geom.on_die_ecc {
        return Err(Error::Unsupported(format!(
            "{} requires software ECC, which this version does not implement",
            chip.name
        )));
    }
    if let Some(spare) = desired_spare {
        let expected = geom.spare_size(chip.size_bytes);
        if spare.len() as u64 != expected {
            return Err(Error::InvalidArgument(format!(
                "NAND spare write buffer needs {expected} bytes, got {}",
                spare.len()
            )));
        }
    }
    let first_block = range.offset / geom.block_size;
    let last_block = (range.offset + range.len - 1) / geom.block_size;
    let blocks: Vec<u64> = (first_block..=last_block).collect();
    let total = blocks.len() as u64;

    // Read every affected block before changing anything.
    let mut pages: Vec<(u64, Vec<u8>, Vec<u8>)> = Vec::with_capacity(blocks.len());
    for &block in &blocks {
        cancel.checkpoint()?;
        let bad = {
            let mut nand = SpiNand::new(prog, chip)?;
            nand.is_bad_block(block, cancel)?
        };
        if bad {
            return Err(Error::BadBlock {
                offset: block * geom.block_size,
            });
        }
        let (main, spare) = read_nand_block(prog, chip, block, cancel, report)?;
        pages.push((block, main, spare));
        progress(progress_in_range(
            range,
            Progress::new(
                Phase::Reading,
                pages.len() as u64 * geom.block_size,
                total * geom.block_size,
            ),
        ));
    }

    struct Change {
        index: usize,
        merged: Vec<u8>,
        merged_spare: Vec<u8>,
    }
    let mut changes = Vec::new();
    let ppb = geom.pages_per_block as usize;
    let oob = geom.oob_size as usize;
    for (index, (block, main, spare)) in pages.iter().enumerate() {
        let block_range = ByteRange::new(block * geom.block_size, geom.block_size);
        let mut merged = main.clone();
        if let Some(inter) = range.intersection(block_range) {
            let local = (inter.offset - block_range.offset) as usize;
            match mode {
                ModifyMode::Write => {
                    let target_offset = (inter.offset - range.offset) as usize;
                    let data = desired.expect("write requires desired data");
                    merged[local..local + inter.len as usize]
                        .copy_from_slice(&data[target_offset..target_offset + inter.len as usize]);
                }
                ModifyMode::Erase => {
                    if options.preserve_outside {
                        merged[local..local + inter.len as usize].fill(0xFF);
                    } else {
                        merged.fill(0xFF);
                    }
                }
            }
        }
        let merged_spare = if let Some(all_spare) = desired_spare {
            let start = *block as usize * ppb * oob;
            all_spare[start..start + ppb * oob].to_vec()
        } else {
            spare.clone()
        };
        if merged == *main && merged_spare == *spare {
            report.skipped_units += 1;
            continue;
        }
        changes.push(Change {
            index,
            merged,
            merged_spare,
        });
    }
    if changes.is_empty() {
        report
            .notes
            .push("目标块内容已经一致，没有擦除或编程".into());
        return Ok(());
    }
    for (done, change) in changes.iter().enumerate() {
        let (block, _, _) = &pages[change.index];
        *modified = true;
        if mode == ModifyMode::Erase {
            let mut nand = SpiNand::new(prog, chip)?;
            nand.erase_block(*block, cancel)?;
            report.bytes_erased += geom.block_size;
        }
        let programmed = {
            let mut nand = SpiNand::new(prog, chip)?;
            nand.program_block(*block, &change.merged, &change.merged_spare, cancel)?
        };
        report.bytes_written += programmed as u64 * u64::from(geom.page_size);
        progress(progress_in_range(
            range,
            Progress::new(
                Phase::Programming,
                (done as u64 + 1) * geom.block_size,
                changes.len() as u64 * geom.block_size,
            ),
        ));
    }

    if options.verify && mode == ModifyMode::Write {
        let mut crc = crate::crc32::Crc32::new();
        let mut covered = 0u64;
        for change in &changes {
            let (block, _, _) = &pages[change.index];
            let (actual, actual_spare) = read_nand_block(prog, chip, *block, cancel, report)?;
            let block_range = ByteRange::new(block * geom.block_size, geom.block_size);
            if let Some(inter) = range.intersection(block_range) {
                let local = (inter.offset - block_range.offset) as usize;
                let len = inter.len as usize;
                if let Some(slice) = actual.get(local..local + len) {
                    crc.update(slice);
                    covered += inter.len;
                }
            }
            compare_bytes(block * geom.block_size, &change.merged, &actual)?;
            compare_bytes(block * geom.block_size, &change.merged_spare, &actual_spare)?;
        }
        if covered == range.len {
            report.verify_crc32 = Some(crc.finalize());
        }
        report.verified = true;
    }
    Ok(())
}

fn is_blank_spi_id(id: Option<&[u8]>) -> bool {
    id.is_some_and(|bytes| {
        !bytes.is_empty() && (bytes.iter().all(|b| *b == 0xFF) || bytes.iter().all(|b| *b == 0x00))
    })
}

fn format_spi_id(id: Option<&[u8]>) -> String {
    id.map(|bytes| {
        bytes
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect::<Vec<_>>()
            .join(" ")
    })
    .unwrap_or_else(|| "-".into())
}

fn compare_bytes(offset: u64, expected: &[u8], actual: &[u8]) -> Result<()> {
    if expected.len() != actual.len() {
        return Err(Error::Internal(format!(
            "comparison length mismatch: {} vs {}",
            expected.len(),
            actual.len()
        )));
    }
    for (index, (want, got)) in expected.iter().zip(actual.iter()).enumerate() {
        if want != got {
            return Err(Error::VerifyMismatch {
                offset: offset + index as u64,
                expected: *want,
                actual: *got,
            });
        }
    }
    Ok(())
}

fn words_to_bytes(words: &[u16], wb: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(words.len() * wb as usize);
    for word in words {
        if wb == 1 {
            out.push((word & 0xFF) as u8);
        } else {
            out.push((word & 0xFF) as u8);
            out.push((word >> 8) as u8);
        }
    }
    out
}

fn bytes_to_words(bytes: &[u8], wb: u64) -> Vec<u16> {
    if wb == 1 {
        bytes.iter().map(|b| u16::from(*b)).collect()
    } else {
        bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from(c[0]) | (u16::from(c[1]) << 8))
            .collect()
    }
}
