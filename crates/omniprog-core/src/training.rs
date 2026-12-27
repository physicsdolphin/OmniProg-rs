// SPDX-License-Identifier: GPL-3.0-or-later
//! Host-side SPI clock auto-training.
//!
//! The host scans the chip's eight equal partitions for a non-FF reference
//! range at a safe baseline clock (tiny chips read the whole chip), then
//! tests the programmer's selectable SPI rates from fastest to slowest. Every
//! candidate is read repeatedly for a minimum number of reads and a minimum
//! probe duration so sparse timing errors are caught; the first rate that
//! passes becomes the selected rate without spending time on slower rates.
//! This is transport-independent: high-level programmers read through
//! [`Programmer::read_memory`], while raw SPI programmers go through the
//! standard SPI NOR read path.

use crate::bus::{
    Programmer, SpeedIndexTrainingAttempt, SpeedIndexTrainingResult, SpiSpeed, SpiTrainingAttempt,
    SpiTrainingResult,
};
use crate::control::CancelToken;
use crate::crc32::crc32;
use crate::error::{Error, Result};
use crate::model::{ChipGeometry, ChipSpec};
use crate::protocols::spi_nor::SpiNor;
use crate::range::ByteRange;
use std::time::Duration;

/// Preferred training reference block size (4 KiB). Chips smaller than this
/// use the whole chip as the reference block.
pub const HOST_TRAINING_BLOCK_LEN: u64 = 4096;
/// Maximum number of blocks scanned by the sequential fallback when the
/// eight partition starts contain no rich reference block.
pub const HOST_TRAINING_SCAN_BLOCKS: u64 = 256;
/// Chip partitions probed for a non-FF reference range.
pub const HOST_TRAINING_PARTITIONS: u64 = 8;
/// Minimum matching reads required at every candidate rate.
pub const HOST_TRAINING_REPEATS: u32 = 5;
/// Minimum probe duration per candidate rate. Sparse read errors (for example
/// CH347T at 60 MHz) can pass a handful of small reads, so keep reading until
/// both the minimum repeat count and this duration have elapsed.
pub const HOST_TRAINING_PROBE_DURATION: Duration = Duration::from_millis(200);
/// Safety cap on reads per candidate (also bounds tests whose clock does not
/// advance).
pub const HOST_TRAINING_MAX_REPEATS: u32 = 512;
/// A reference block with at least this many zero bits exercises the 0->1
/// read-error mode seen at marginal SPI clocks; sparse blocks are only used
/// as a fallback when no better block exists.
const HOST_TRAINING_MIN_ZERO_BITS: u32 = 1024;

/// A verified non-FF training probe block.
#[derive(Clone)]
pub struct TrainingReference {
    pub offset: u64,
    pub data: Vec<u8>,
}

/// Maximum number of distinct reference blocks probed at each candidate rate.
pub const HOST_TRAINING_MAX_REFERENCES: usize = 8;
/// How many contiguous blocks after a rich reference may be added to the
/// probe set (bounded by [`HOST_TRAINING_MAX_REFERENCES`]).
const HOST_TRAINING_EXPAND_BLOCKS: u64 = 8;

/// First block of each of the chip's eight equal partitions (aligned down to
/// the reference block size), de-duplicated for very small chips.
pub fn training_partition_offsets(chip_size: u64, block_len: u64) -> Vec<u64> {
    if block_len == 0 || chip_size < block_len {
        return Vec::new();
    }
    let total_blocks = chip_size / block_len;
    let partition_bytes = chip_size / HOST_TRAINING_PARTITIONS;
    let mut offsets = Vec::with_capacity(HOST_TRAINING_PARTITIONS as usize);
    for partition in 0..HOST_TRAINING_PARTITIONS {
        let start_bytes = partition_bytes.saturating_mul(partition);
        let block = (start_bytes / block_len).min(total_blocks - 1);
        let offset = block * block_len;
        if !offsets.contains(&offset) {
            offsets.push(offset);
        }
    }
    offsets
}

/// Collect non-FF training reference blocks: first probe the start of all
/// eight equal partitions, fall back to a sequential scan of the first 1 MiB
/// only when those probes find nothing rich, then expand a few contiguous
/// blocks after each rich reference so marginal-clock sampling errors across
/// row boundaries and varied data patterns are exposed.
pub fn collect_training_references(
    chip_size: u64,
    block_len: u64,
    cancel: &CancelToken,
    mut read_block: impl FnMut(u64) -> Result<Vec<u8>>,
) -> Result<Vec<TrainingReference>> {
    if block_len == 0 || chip_size < block_len {
        return Ok(Vec::new());
    }
    let mut seen: Vec<u64> = Vec::new();
    let mut rich: Vec<TrainingReference> = Vec::new();
    let mut sparse_fallback: Option<TrainingReference> = None;

    // Phase 1: one aligned block at the start of each equal partition.
    for offset in training_partition_offsets(chip_size, block_len) {
        cancel.checkpoint()?;
        let data = read_block(offset)?;
        if data.len() as u64 != block_len {
            return Err(Error::Protocol(format!(
                "SPI 自动训练失败：地址 0x{offset:X} 读回长度 {}，期望 {block_len}",
                data.len()
            )));
        }
        seen.push(offset);
        consider_training_reference(offset, data, &mut rich, &mut sparse_fallback);
    }

    // Phase 2: if all eight partition starts were blank/sparse, fall back to
    // a sequential scan of the first 1 MiB so chips with data elsewhere in
    // the first region still train.
    if rich.is_empty() {
        let max_blocks = (chip_size / block_len).clamp(1, HOST_TRAINING_SCAN_BLOCKS);
        for block in 0..max_blocks {
            let offset = block * block_len;
            if seen.contains(&offset) {
                continue;
            }
            cancel.checkpoint()?;
            let data = read_block(offset)?;
            if data.len() as u64 != block_len {
                return Err(Error::Protocol(format!(
                    "SPI 自动训练失败：地址 0x{offset:X} 读回长度 {}，期望 {block_len}",
                    data.len()
                )));
            }
            seen.push(offset);
            consider_training_reference(offset, data, &mut rich, &mut sparse_fallback);
            if !rich.is_empty() {
                break;
            }
        }
    }

    // Phase 3: expand contiguous rich blocks after discovered references so
    // the probe includes different row-boundary bytes instead of rereading
    // only one benign 4 KiB block forever.
    if !rich.is_empty() {
        let initial_offsets: Vec<u64> = rich.iter().map(|reference| reference.offset).collect();
        for start in initial_offsets {
            let mut offset = start.saturating_add(block_len);
            let mut expanded = 0u64;
            while rich.len() < HOST_TRAINING_MAX_REFERENCES
                && expanded < HOST_TRAINING_EXPAND_BLOCKS
                && offset.saturating_add(block_len) <= chip_size
            {
                if seen.contains(&offset) {
                    offset = offset.saturating_add(block_len);
                    expanded += 1;
                    continue;
                }
                cancel.checkpoint()?;
                let data = read_block(offset)?;
                if data.len() as u64 != block_len {
                    return Err(Error::Protocol(format!(
                        "SPI 自动训练失败：地址 0x{offset:X} 读回长度 {}，期望 {block_len}",
                        data.len()
                    )));
                }
                seen.push(offset);
                expanded += 1;
                if data.iter().all(|byte| *byte == 0xFF) {
                    break;
                }
                consider_training_reference(offset, data, &mut rich, &mut sparse_fallback);
                offset = offset.saturating_add(block_len);
            }
        }
    }

    if rich.is_empty()
        && let Some(reference) = sparse_fallback
    {
        rich.push(reference);
    }
    Ok(rich)
}

fn consider_training_reference(
    offset: u64,
    data: Vec<u8>,
    rich: &mut Vec<TrainingReference>,
    sparse_fallback: &mut Option<TrainingReference>,
) {
    if data.iter().any(|byte| *byte != 0xFF) {
        let reference = TrainingReference { offset, data };
        if training_reference_is_rich(&reference.data) {
            rich.push(reference);
        } else if sparse_fallback.is_none() {
            *sparse_fallback = Some(reference);
        }
    }
}

/// True when a candidate reference block has enough zero bits to expose
/// marginal-clock 0->1 read errors.
pub fn training_reference_is_rich(data: &[u8]) -> bool {
    let zero_bits: u32 = data.iter().map(|byte| byte.count_zeros()).sum();
    zero_bits >= HOST_TRAINING_MIN_ZERO_BITS
}

/// True once a candidate has both met the minimum match count and either
/// completed the probe duration or reached the safety repeat cap.
pub fn training_probe_done(
    prog: &mut dyn Programmer,
    started: Duration,
    matched_reads: u32,
    attempted_reads: u32,
) -> bool {
    if matched_reads < HOST_TRAINING_REPEATS {
        return false;
    }
    attempted_reads >= HOST_TRAINING_MAX_REPEATS
        || prog.now().saturating_sub(started) >= HOST_TRAINING_PROBE_DURATION
}

fn read_training_block(
    prog: &mut dyn Programmer,
    chip: &ChipSpec,
    range: ByteRange,
    cancel: &CancelToken,
) -> Result<Vec<u8>> {
    if prog.supports_memory_ops() {
        prog.read_memory(chip, range, cancel, &mut |_| {})
    } else {
        SpiNor::new(prog, chip)?.read(range, cancel, &mut |_| {})
    }
}

struct HostTrainingAttempt<S> {
    speed: S,
    passed: bool,
    matched_reads: u32,
    total_reads: u32,
    error: Option<String>,
}

struct HostTrainingRun<S> {
    reference_offset: u64,
    reference_len: u64,
    reference_crc32: u32,
    best_speed: S,
    attempts: Vec<HostTrainingAttempt<S>>,
}

trait HostTrainingStep: Copy + PartialEq {
    fn label(self) -> &'static str;
    fn apply(self, prog: &mut dyn Programmer) -> Result<()>;
}

#[derive(Clone, Copy, PartialEq)]
struct SpiTrainingStep(SpiSpeed);

impl HostTrainingStep for SpiTrainingStep {
    fn label(self) -> &'static str {
        self.0.label()
    }

    fn apply(self, prog: &mut dyn Programmer) -> Result<()> {
        prog.set_spi_speed(self.0)
    }
}

#[derive(Clone, Copy)]
struct SpeedIndexTrainingStep {
    index: u8,
    labels: &'static [&'static str],
}

impl PartialEq for SpeedIndexTrainingStep {
    fn eq(&self, other: &Self) -> bool {
        self.index == other.index
    }
}

impl HostTrainingStep for SpeedIndexTrainingStep {
    fn label(self) -> &'static str {
        self.labels
            .get(usize::from(self.index))
            .copied()
            .unwrap_or("?")
    }

    fn apply(self, prog: &mut dyn Programmer) -> Result<()> {
        prog.set_speed_index(self.index)
    }
}

fn host_train_reference<S: HostTrainingStep>(
    prog: &mut dyn Programmer,
    chip: &ChipSpec,
    baseline: S,
    candidates: &[S],
    cancel: &CancelToken,
    log: &mut dyn FnMut(String),
) -> Result<HostTrainingRun<S>> {
    if !matches!(chip.geometry, ChipGeometry::SpiNor { .. }) {
        return Err(Error::Unsupported(format!(
            "{}: SPI 自动训练仅支持 SPI NOR 芯片",
            chip.name
        )));
    }
    if chip.size_bytes == 0 {
        return Err(Error::Unsupported(format!(
            "{}: 芯片容量为 0，无法建立训练参考段",
            chip.name
        )));
    }
    let reference_len = HOST_TRAINING_BLOCK_LEN.min(chip.size_bytes);

    baseline.apply(prog)?;
    log(format!(
        "SPI 自动训练: 基准 {}，在芯片 8 个等分分区查找 {} 字节非 FF 参考段",
        baseline.label(),
        reference_len
    ));

    let references =
        collect_training_references(chip.size_bytes, reference_len, cancel, |offset| {
            read_training_block(prog, chip, ByteRange::new(offset, reference_len), cancel)
        })?;
    let Some(primary) = references.first() else {
        return Err(Error::Protocol(
            "SPI 自动训练失败：芯片 8 个等分分区内未找到非 FF 参考段".into(),
        ));
    };
    let reference_offset = primary.offset;
    let reference_range = ByteRange::new(reference_offset, reference_len);
    let confirm = read_training_block(prog, chip, reference_range, cancel)?;
    if confirm.as_slice() != primary.data.as_slice() {
        return Err(Error::Protocol(format!(
            "SPI 自动训练失败：{} 基准重复读取不一致",
            baseline.label()
        )));
    }
    let reference_crc32 = crc32(&primary.data);
    log(format!(
        "SPI 自动训练: 参考段 0x{:X} - 0x{:X}，CRC32=0x{:08X}",
        reference_offset,
        reference_offset + reference_len,
        reference_crc32
    ));

    let mut best_speed = baseline;
    let mut attempts = Vec::new();
    // Candidates are supplied slow-to-fast; test the fastest first and stop
    // as soon as a rate passes so slow rates do not consume training time.
    for &speed in candidates.iter().rev() {
        cancel.checkpoint()?;
        let mut matched_reads = 0u32;
        let mut total_reads = 0u32;
        let mut failure: Option<String> = None;
        if let Err(err) = speed.apply(prog) {
            failure = Some(format!("切换速率失败: {err}"));
        } else {
            let started = prog.now();
            loop {
                cancel.checkpoint()?;
                total_reads += 1;
                let reference = &references[(total_reads as usize - 1) % references.len()];
                let range = ByteRange::new(reference.offset, reference_len);
                match read_training_block(prog, chip, range, cancel) {
                    Ok(data) if data == reference.data => matched_reads += 1,
                    Ok(_) => {
                        failure = Some(format!(
                            "第 {total_reads} 次读回与 {} 基准不一致（参考段 0x{:X}）",
                            baseline.label(),
                            reference.offset
                        ));
                        break;
                    }
                    Err(err) => {
                        failure = Some(format!("第 {total_reads} 次读取失败: {err}"));
                        break;
                    }
                }
                if training_probe_done(prog, started, matched_reads, total_reads) {
                    break;
                }
            }
        }
        let passed = failure.is_none() && matched_reads >= HOST_TRAINING_REPEATS;
        if passed {
            best_speed = speed;
            log(format!(
                "SPI 训练 {}: 通过（{matched_reads}/{total_reads} 次读回一致）",
                speed.label()
            ));
        } else if let Some(ref error) = failure {
            log(format!(
                "SPI 训练 {}: 失败（{error}），继续测试下一档",
                speed.label()
            ));
        }
        attempts.push(HostTrainingAttempt {
            speed,
            passed,
            matched_reads,
            total_reads,
            error: failure,
        });
        if passed {
            break;
        }
    }

    best_speed.apply(prog)?;
    log(format!(
        "SPI 自动训练完成: 最高稳定速率 {}，已自动选择",
        best_speed.label()
    ));
    Ok(HostTrainingRun {
        reference_offset,
        reference_len,
        reference_crc32,
        best_speed,
        attempts,
    })
}

/// Run the host-side SPI speed training algorithm and leave `prog` set to the
/// highest verified rate. Callers that need to restore the caller's previous
/// speed on failure should capture it before calling this helper.
pub fn host_train_spi_speed(
    prog: &mut dyn Programmer,
    chip: &ChipSpec,
    baseline: SpiSpeed,
    candidates: &[SpiSpeed],
    cancel: &CancelToken,
    log: &mut dyn FnMut(String),
) -> Result<SpiTrainingResult> {
    let baseline = SpiTrainingStep(baseline);
    let candidates: Vec<SpiTrainingStep> =
        candidates.iter().copied().map(SpiTrainingStep).collect();
    let run = host_train_reference(prog, chip, baseline, &candidates, cancel, log)?;
    Ok(SpiTrainingResult {
        reference_offset: run.reference_offset,
        reference_len: run.reference_len,
        reference_crc32: run.reference_crc32,
        best_speed: run.best_speed.0,
        best_read_boost: false,
        attempts: run
            .attempts
            .into_iter()
            .map(|attempt| SpiTrainingAttempt {
                speed: attempt.speed.0,
                read_boost: false,
                passed: attempt.passed,
                matched_reads: attempt.matched_reads,
                total_reads: attempt.total_reads,
                error: attempt.error,
            })
            .collect(),
    })
}

/// Run the same reference-block training algorithm over a programmer's
/// vendor speed-index selector. `baseline` and `candidates` use the index
/// numbering exposed by [`Programmer::speed_index_labels`] (faster indices
/// first in display order, so candidates are typically passed in the
/// slow-to-fast index order).
pub fn host_train_spi_speed_index(
    prog: &mut dyn Programmer,
    chip: &ChipSpec,
    baseline: u8,
    candidates: &[u8],
    cancel: &CancelToken,
    log: &mut dyn FnMut(String),
) -> Result<SpeedIndexTrainingResult> {
    let labels = prog.speed_index_labels();
    let baseline = SpeedIndexTrainingStep {
        index: baseline,
        labels,
    };
    let candidates: Vec<SpeedIndexTrainingStep> = candidates
        .iter()
        .map(|&index| SpeedIndexTrainingStep { index, labels })
        .collect();
    let run = host_train_reference(prog, chip, baseline, &candidates, cancel, log)?;
    Ok(SpeedIndexTrainingResult {
        reference_offset: run.reference_offset,
        reference_len: run.reference_len,
        reference_crc32: run.reference_crc32,
        best_index: run.best_speed.index,
        best_label: run.best_speed.label(),
        attempts: run
            .attempts
            .into_iter()
            .map(|attempt| SpeedIndexTrainingAttempt {
                speed_index: attempt.speed.index,
                label: attempt.speed.label(),
                passed: attempt.passed,
                matched_reads: attempt.matched_reads,
                total_reads: attempt.total_reads,
                error: attempt.error,
            })
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::{ProgrammerCapabilities, ProgrammerInfo};
    use crate::control::Progress;
    use crate::model::{ChipFamily, EraseMap, EraseOp, NorAddressing, Voltage};
    use std::time::Duration;

    struct TestProgrammer {
        info: ProgrammerInfo,
        speed: SpiSpeed,
        fail_at_or_above: Option<SpiSpeed>,
        corrupt_read_number: Option<(SpiSpeed, u32)>,
        read_calls: u32,
        read_ranges: Vec<(u64, u64)>,
        memory: Vec<u8>,
    }

    impl TestProgrammer {
        fn new(size: usize) -> Self {
            let mut memory = vec![0xFFu8; size];
            if size >= 8192 {
                memory[4096..8192].fill(0x5A);
            }
            Self {
                info: ProgrammerInfo {
                    id: "test".into(),
                    name: "Test".into(),
                    detail: String::new(),
                    capabilities: ProgrammerCapabilities {
                        spi: true,
                        i2c: false,
                        microwire: false,
                        max_spi_hz: 36_000_000,
                        i2c_ack_polling: false,
                    },
                },
                speed: SpiSpeed::Mhz1_125,
                fail_at_or_above: None,
                corrupt_read_number: None,
                read_calls: 0,
                read_ranges: Vec::new(),
                memory,
            }
        }
    }

    impl Programmer for TestProgrammer {
        fn info(&self) -> &ProgrammerInfo {
            &self.info
        }

        fn supports_spi_speed(&self) -> bool {
            true
        }

        fn spi_speed_steps(&self) -> &'static [SpiSpeed] {
            &SpiSpeed::XTW100_STEPS
        }

        fn set_spi_speed(&mut self, speed: SpiSpeed) -> Result<()> {
            self.speed = speed;
            self.read_calls = 0;
            Ok(())
        }

        fn supports_memory_ops(&self) -> bool {
            true
        }

        fn read_memory(
            &mut self,
            _chip: &ChipSpec,
            range: ByteRange,
            _cancel: &CancelToken,
            _progress: &mut dyn FnMut(Progress),
        ) -> Result<Vec<u8>> {
            self.read_calls += 1;
            self.read_ranges.push((range.offset, range.len));
            let mut data =
                self.memory[range.offset as usize..(range.offset + range.len) as usize].to_vec();
            let speed_fails = self
                .fail_at_or_above
                .is_some_and(|threshold| self.speed.hz() >= threshold.hz());
            let sparse_fails = self
                .corrupt_read_number
                .is_some_and(|(speed, read)| self.speed == speed && self.read_calls == read);
            if speed_fails || sparse_fails {
                data[0] ^= 0xFF;
            }
            Ok(data)
        }

        fn now(&mut self) -> Duration {
            Duration::ZERO
        }

        fn delay(&mut self, _duration: Duration) {}
    }

    fn test_chip(size_bytes: u64) -> ChipSpec {
        let erase_unit = 4096.min(size_bytes);
        ChipSpec {
            id: 0,
            family: ChipFamily::SpiNor,
            manufacturer: "TEST".into(),
            name: "TEST25".into(),
            size_bytes,
            voltage: Voltage::V3_3,
            jedec_id: Some([0xEF, 0x40, 0x17]),
            raw_algorithm: 0,
            speed_factor: 0,
            geometry: ChipGeometry::SpiNor {
                page_size: 256,
                addressing: NorAddressing::ThreeByte,
                erase_map: EraseMap::uniform(size_bytes, erase_unit).unwrap(),
                erase_ops: vec![EraseOp {
                    size: erase_unit,
                    opcode: 0x20,
                }],
                chip_erase: true,
            },
            writable: true,
            source: "test".into(),
            metadata: Vec::new(),
        }
    }

    #[test]
    fn host_training_tests_fastest_candidates_first_and_stops_on_first_pass() {
        let chip = test_chip(64 * 1024);
        let mut prog = TestProgrammer::new(64 * 1024);
        prog.fail_at_or_above = Some(SpiSpeed::Mhz9);
        let cancel = CancelToken::new();
        let mut logs = Vec::new();
        let result = host_train_spi_speed(
            &mut prog,
            &chip,
            SpiSpeed::Mhz1_125,
            &[
                SpiSpeed::Mhz2_25,
                SpiSpeed::Mhz4_5,
                SpiSpeed::Mhz9,
                SpiSpeed::Mhz18,
                SpiSpeed::Mhz36,
            ],
            &cancel,
            &mut |line| logs.push(line),
        )
        .unwrap();
        assert_eq!(result.best_speed, SpiSpeed::Mhz4_5);
        assert!(!result.best_read_boost);
        assert_eq!(result.reference_offset, 4096);
        assert_eq!(result.attempts.len(), 4);
        assert_eq!(result.attempts[0].speed, SpiSpeed::Mhz36);
        assert!(!result.attempts[0].passed);
        assert_eq!(result.attempts[1].speed, SpiSpeed::Mhz18);
        assert!(!result.attempts[1].passed);
        assert_eq!(result.attempts[2].speed, SpiSpeed::Mhz9);
        assert!(!result.attempts[2].passed);
        assert_eq!(result.attempts[3].speed, SpiSpeed::Mhz4_5);
        assert!(result.attempts[3].passed);
        assert_eq!(result.attempts[3].matched_reads, HOST_TRAINING_MAX_REPEATS);
        assert_eq!(result.attempts[3].total_reads, HOST_TRAINING_MAX_REPEATS);
        assert_eq!(prog.speed, SpiSpeed::Mhz4_5);
        assert!(logs.iter().any(|line| line.contains("4.5 MHz")));
        assert!(logs.iter().any(|line| line.contains("继续测试下一档")));
    }

    #[test]
    fn host_training_skips_slower_candidates_after_highest_passes() {
        let chip = test_chip(64 * 1024);
        let mut prog = TestProgrammer::new(64 * 1024);
        let cancel = CancelToken::new();
        let result = host_train_spi_speed(
            &mut prog,
            &chip,
            SpiSpeed::Mhz1_125,
            &[SpiSpeed::Mhz2_25, SpiSpeed::Mhz4_5, SpiSpeed::Mhz9],
            &cancel,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(result.best_speed, SpiSpeed::Mhz9);
        assert_eq!(result.attempts.len(), 1);
        assert_eq!(result.attempts[0].speed, SpiSpeed::Mhz9);
        assert!(result.attempts[0].passed);
        assert_eq!(prog.speed, SpiSpeed::Mhz9);
    }

    #[test]
    fn host_training_detects_sparse_errors_beyond_five_reads() {
        let chip = test_chip(64 * 1024);
        let mut prog = TestProgrammer::new(64 * 1024);
        prog.corrupt_read_number = Some((SpiSpeed::Mhz2_25, 10));
        let result = host_train_spi_speed(
            &mut prog,
            &chip,
            SpiSpeed::Mhz1_125,
            &[SpiSpeed::Mhz2_25],
            &CancelToken::new(),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(result.best_speed, SpiSpeed::Mhz1_125);
        assert_eq!(result.attempts.len(), 1);
        assert!(!result.attempts[0].passed);
        assert_eq!(result.attempts[0].matched_reads, 9);
        assert_eq!(result.attempts[0].total_reads, 10);
        assert_eq!(prog.speed, SpiSpeed::Mhz1_125);
        assert!(
            result.attempts[0]
                .error
                .as_deref()
                .is_some_and(|err| err.contains("第 10 次"))
        );
    }

    #[test]
    fn host_training_scans_all_eight_partitions_for_reference() {
        let chip = test_chip(2 * 1024 * 1024);
        let mut prog = TestProgrammer::new(2 * 1024 * 1024);
        prog.memory.fill(0xFF);
        let target = 1024 * 1024;
        prog.memory[target..target + 4096].fill(0x5A);
        let result = host_train_spi_speed(
            &mut prog,
            &chip,
            SpiSpeed::Mhz1_125,
            &[SpiSpeed::Mhz2_25],
            &CancelToken::new(),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(result.reference_offset, target as u64);
        assert_eq!(result.reference_len, HOST_TRAINING_BLOCK_LEN);
        assert_eq!(result.best_speed, SpiSpeed::Mhz2_25);
    }

    #[test]
    fn host_training_uses_whole_chip_as_reference_when_smaller_than_4k() {
        let chip = test_chip(1024);
        let mut prog = TestProgrammer::new(1024);
        prog.memory.fill(0x5A);
        let result = host_train_spi_speed(
            &mut prog,
            &chip,
            SpiSpeed::Mhz1_125,
            &[SpiSpeed::Mhz2_25],
            &CancelToken::new(),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(result.reference_offset, 0);
        assert_eq!(result.reference_len, 1024);
        assert_eq!(result.best_speed, SpiSpeed::Mhz2_25);
        assert!(
            prog.read_ranges.len() > HOST_TRAINING_REPEATS as usize,
            "tiny chip should be read repeatedly as a whole"
        );
        assert!(
            prog.read_ranges
                .iter()
                .all(|&(offset, len)| offset == 0 && len == 1024)
        );
    }

    #[test]
    fn host_training_cycles_multiple_reference_blocks_after_rich_block() {
        let chip = test_chip(64 * 1024);
        let mut prog = TestProgrammer::new(64 * 1024);
        prog.memory.fill(0xFF);
        for offset in (4096..32768).step_by(4096) {
            prog.memory[offset..offset + 4096].fill(0x5A);
        }
        // Corruption on the 8th candidate read lands on a later reference
        // block, proving later blocks from the expanded set are really used.
        prog.corrupt_read_number = Some((SpiSpeed::Mhz2_25, 8));
        let result = host_train_spi_speed(
            &mut prog,
            &chip,
            SpiSpeed::Mhz1_125,
            &[SpiSpeed::Mhz2_25],
            &CancelToken::new(),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(result.best_speed, SpiSpeed::Mhz1_125);
        assert_eq!(result.reference_offset, 8192);
        assert!(!result.attempts[0].passed);
        assert_eq!(result.attempts[0].matched_reads, 7);
        assert_eq!(result.attempts[0].total_reads, 8);
        let candidate_offsets: Vec<u64> = prog
            .read_ranges
            .iter()
            .rev()
            .take(8)
            .map(|&(offset, _)| offset)
            .collect();
        assert!(
            candidate_offsets.iter().any(|&offset| offset > 8192),
            "probe should visit expanded reference blocks: {candidate_offsets:?}"
        );
    }

    #[test]
    fn host_training_rejects_blank_scan_range() {
        let chip = test_chip(4096);
        let mut prog = TestProgrammer::new(4096);
        prog.memory.fill(0xFF);
        let cancel = CancelToken::new();
        let err = host_train_spi_speed(
            &mut prog,
            &chip,
            SpiSpeed::Mhz1_125,
            &[SpiSpeed::Mhz2_25],
            &cancel,
            &mut |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("未找到非 FF"));
    }

    #[test]
    fn host_training_raw_spi_path_reads_standard_command() {
        struct RawProg {
            info: ProgrammerInfo,
            memory: Vec<u8>,
            speed: SpiSpeed,
        }
        impl Programmer for RawProg {
            fn info(&self) -> &ProgrammerInfo {
                &self.info
            }
            fn supports_spi_speed(&self) -> bool {
                true
            }
            fn spi_speed_steps(&self) -> &'static [SpiSpeed] {
                &SpiSpeed::CH347_STEPS
            }
            fn set_spi_speed(&mut self, speed: SpiSpeed) -> Result<()> {
                self.speed = speed;
                Ok(())
            }
            fn spi_transfer(&mut self, write: &[u8], read_len: usize) -> Result<Vec<u8>> {
                if write.first() != Some(&0x03) || write.len() != 4 {
                    return Err(Error::Protocol("unexpected SPI command".into()));
                }
                let addr = ((u32::from(write[1])) << 16)
                    | ((u32::from(write[2])) << 8)
                    | u32::from(write[3]);
                let start = addr as usize;
                Ok(self.memory[start..start + read_len].to_vec())
            }
            fn now(&mut self) -> Duration {
                Duration::ZERO
            }
            fn delay(&mut self, _duration: Duration) {}
        }

        let chip = test_chip(64 * 1024);
        let prog_info = ProgrammerInfo {
            id: "raw".into(),
            name: "Raw".into(),
            detail: String::new(),
            capabilities: ProgrammerCapabilities::CH347,
        };
        let mut memory = vec![0xFFu8; 64 * 1024];
        memory[8192..12288].fill(0xA5);
        let mut prog = RawProg {
            info: prog_info,
            memory,
            speed: SpiSpeed::Mhz15,
        };
        let cancel = CancelToken::new();
        let result = host_train_spi_speed(
            &mut prog,
            &chip,
            SpiSpeed::Mhz1_875,
            &[SpiSpeed::Mhz3_75],
            &cancel,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(result.reference_offset, 8192);
        assert_eq!(result.best_speed, SpiSpeed::Mhz3_75);
        assert_eq!(prog.speed, SpiSpeed::Mhz3_75);
    }

    #[test]
    fn host_training_supports_speed_index_programmers() {
        const LABELS: &[&str] = &[
            "12MHz", "6MHz", "3MHz", "1.5MHz", "750KHz", "375Khz", "185KHz", "95KHz",
        ];
        struct IndexProgrammer {
            info: ProgrammerInfo,
            speed_index: u8,
            fail_at_or_faster: Option<u8>,
            memory: Vec<u8>,
        }
        impl Programmer for IndexProgrammer {
            fn info(&self) -> &ProgrammerInfo {
                &self.info
            }
            fn supports_speed_index(&self) -> bool {
                true
            }
            fn speed_index_labels(&self) -> &'static [&'static str] {
                LABELS
            }
            fn set_speed_index(&mut self, index: u8) -> Result<()> {
                if usize::from(index) >= LABELS.len() {
                    return Err(Error::InvalidArgument(format!(
                        "speed index {index} out of range"
                    )));
                }
                self.speed_index = index;
                Ok(())
            }
            fn supports_memory_ops(&self) -> bool {
                true
            }
            fn read_memory(
                &mut self,
                _chip: &ChipSpec,
                range: ByteRange,
                _cancel: &CancelToken,
                _progress: &mut dyn FnMut(Progress),
            ) -> Result<Vec<u8>> {
                let mut data = self.memory
                    [range.offset as usize..(range.offset + range.len) as usize]
                    .to_vec();
                if self
                    .fail_at_or_faster
                    .is_some_and(|threshold| self.speed_index <= threshold)
                {
                    data[0] ^= 0xFF;
                }
                Ok(data)
            }
            fn now(&mut self) -> Duration {
                Duration::ZERO
            }
            fn delay(&mut self, _duration: Duration) {}
        }

        let chip = test_chip(64 * 1024);
        let mut memory = vec![0xFFu8; 64 * 1024];
        memory[4096..8192].fill(0x5A);
        let mut prog = IndexProgrammer {
            info: ProgrammerInfo {
                id: "index".into(),
                name: "Index".into(),
                detail: String::new(),
                capabilities: ProgrammerCapabilities::EZP2025,
            },
            speed_index: 0,
            fail_at_or_faster: Some(2),
            memory,
        };
        let cancel = CancelToken::new();
        let mut logs = Vec::new();
        let result = host_train_spi_speed_index(
            &mut prog,
            &chip,
            7,
            &[6, 5, 4, 3, 2, 1, 0],
            &cancel,
            &mut |line| logs.push(line),
        )
        .unwrap();
        assert_eq!(result.best_index, 3);
        assert_eq!(result.best_label, "1.5MHz");
        assert_eq!(result.reference_offset, 4096);
        assert_eq!(result.attempts.len(), 4);
        assert_eq!(result.attempts[0].speed_index, 0);
        assert_eq!(result.attempts[1].speed_index, 1);
        assert!(!result.attempts[1].passed);
        assert_eq!(result.attempts[2].speed_index, 2);
        assert!(!result.attempts[2].passed);
        assert_eq!(result.attempts[3].speed_index, 3);
        assert!(result.attempts[3].passed);
        assert_eq!(prog.speed_index, 3);
        assert!(logs.iter().any(|line| line.contains("95KHz")));
        assert!(logs.iter().any(|line| line.contains("1.5MHz")));
    }

    #[test]
    fn host_training_rejects_non_spi_chip() {
        let mut chip = test_chip(4096);
        chip.geometry = ChipGeometry::I2cEeprom {
            address_bytes: 2,
            page_size: 32,
            device_address_mask: 0,
            high_address: crate::model::I2cHighAddress::None,
        };
        let mut prog = TestProgrammer::new(4096);
        let err = host_train_spi_speed(
            &mut prog,
            &chip,
            SpiSpeed::Mhz1_125,
            &[],
            &CancelToken::new(),
            &mut |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("仅支持 SPI NOR"));
    }
}
