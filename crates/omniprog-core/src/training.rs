// SPDX-License-Identifier: GPL-3.0-or-later
//! Host-side SPI clock auto-training.
//!
//! The host scans for a non-FF 4 KiB reference range at a safe baseline
//! clock, then climbs through the programmer's selectable SPI rates and
//! requires several exact full-block reads at each rate. The first rate that
//! fails stops the climb and the previous verified rate is selected. This is
//! transport-independent: high-level programmers read through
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

/// Training reference block / probe size.
pub const HOST_TRAINING_BLOCK_LEN: u64 = 4096;
/// Maximum number of blocks scanned from the start of the chip for a non-FF
/// reference range (1 MiB).
pub const HOST_TRAINING_SCAN_BLOCKS: u64 = 256;
/// Consecutive matching reads required at every candidate rate.
pub const HOST_TRAINING_REPEATS: u32 = 5;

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
    error: Option<String>,
}

struct HostTrainingRun<S> {
    reference_offset: u64,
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
    if chip.size_bytes < HOST_TRAINING_BLOCK_LEN {
        return Err(Error::Unsupported(format!(
            "{}: 芯片容量小于 4 KiB，无法建立训练参考段",
            chip.name
        )));
    }

    baseline.apply(prog)?;
    log(format!(
        "SPI 自动训练: 基准 {}，从头查找 4 KiB 非 FF 参考段",
        baseline.label()
    ));

    let max_blocks =
        (chip.size_bytes / HOST_TRAINING_BLOCK_LEN).clamp(1, HOST_TRAINING_SCAN_BLOCKS);
    let mut found: Option<(u64, Vec<u8>)> = None;
    for block in 0..max_blocks {
        cancel.checkpoint()?;
        let offset = block * HOST_TRAINING_BLOCK_LEN;
        let range = ByteRange::new(offset, HOST_TRAINING_BLOCK_LEN);
        let data = read_training_block(prog, chip, range, cancel)?;
        if data.len() as u64 != HOST_TRAINING_BLOCK_LEN {
            return Err(Error::Protocol(format!(
                "SPI 自动训练失败：地址 0x{offset:X} 读回长度 {}，期望 {HOST_TRAINING_BLOCK_LEN}",
                data.len()
            )));
        }
        if data.iter().any(|byte| *byte != 0xFF) {
            found = Some((offset, data));
            break;
        }
    }
    let Some((reference_offset, reference)) = found else {
        let scanned = max_blocks * HOST_TRAINING_BLOCK_LEN;
        return Err(Error::Protocol(format!(
            "SPI 自动训练失败：芯片前 0x{scanned:X} 字节未找到非 FF 的 4 KiB 段"
        )));
    };

    let reference_range = ByteRange::new(reference_offset, HOST_TRAINING_BLOCK_LEN);
    let confirm = read_training_block(prog, chip, reference_range, cancel)?;
    if confirm != reference {
        return Err(Error::Protocol(format!(
            "SPI 自动训练失败：{} 基准重复读取不一致",
            baseline.label()
        )));
    }
    let reference_crc32 = crc32(&reference);
    log(format!(
        "SPI 自动训练: 参考段 0x{:X} - 0x{:X}，CRC32=0x{:08X}",
        reference_offset,
        reference_offset + HOST_TRAINING_BLOCK_LEN,
        reference_crc32
    ));

    let mut best_speed = baseline;
    let mut attempts = Vec::new();
    for &speed in candidates {
        cancel.checkpoint()?;
        let mut matched_reads = 0u32;
        let mut failure: Option<String> = None;
        if let Err(err) = speed.apply(prog) {
            failure = Some(format!("切换速率失败: {err}"));
        } else {
            for read_index in 0..HOST_TRAINING_REPEATS {
                cancel.checkpoint()?;
                match read_training_block(prog, chip, reference_range, cancel) {
                    Ok(data) if data == reference => matched_reads += 1,
                    Ok(_) => {
                        failure = Some(format!(
                            "第 {} 次读回与 {} 基准不一致",
                            read_index + 1,
                            baseline.label()
                        ));
                        break;
                    }
                    Err(err) => {
                        failure = Some(format!("第 {} 次读取失败: {err}", read_index + 1));
                        break;
                    }
                }
            }
        }
        let passed = failure.is_none() && matched_reads == HOST_TRAINING_REPEATS;
        if passed {
            best_speed = speed;
            log(format!(
                "SPI 训练 {}: 通过（{matched_reads}/{HOST_TRAINING_REPEATS} 次读回一致）",
                speed.label()
            ));
        } else if let Some(ref error) = failure {
            log(format!(
                "SPI 训练 {}: 失败（{error}），停止继续升频",
                speed.label()
            ));
        }
        attempts.push(HostTrainingAttempt {
            speed,
            passed,
            matched_reads,
            error: failure,
        });
        if !passed {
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
        reference_len: HOST_TRAINING_BLOCK_LEN,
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
                total_reads: HOST_TRAINING_REPEATS,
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
        reference_len: HOST_TRAINING_BLOCK_LEN,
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
                total_reads: HOST_TRAINING_REPEATS,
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
        corrupt_at: Option<SpiSpeed>,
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
                corrupt_at: None,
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
            let mut data =
                self.memory[range.offset as usize..(range.offset + range.len) as usize].to_vec();
            if self.corrupt_at == Some(self.speed) {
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
                erase_map: EraseMap::uniform(size_bytes, 4096).unwrap(),
                erase_ops: vec![EraseOp {
                    size: 4096,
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
    fn host_training_climbs_until_first_failing_speed() {
        let chip = test_chip(64 * 1024);
        let mut prog = TestProgrammer::new(64 * 1024);
        prog.corrupt_at = Some(SpiSpeed::Mhz9);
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
        assert_eq!(result.attempts.len(), 3);
        assert!(result.attempts[0].passed);
        assert!(result.attempts[1].passed);
        assert!(!result.attempts[2].passed);
        assert_eq!(prog.speed, SpiSpeed::Mhz4_5);
        assert!(logs.iter().any(|line| line.contains("4.5 MHz")));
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
            corrupt_at: Option<u8>,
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
                if self.corrupt_at == Some(self.speed_index) {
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
            corrupt_at: Some(2),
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
        assert_eq!(result.attempts.len(), 5);
        assert_eq!(result.attempts[4].speed_index, 2);
        assert_eq!(result.attempts[4].label, "3MHz");
        assert!(!result.attempts[4].passed);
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
