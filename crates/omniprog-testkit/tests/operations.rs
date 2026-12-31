// SPDX-License-Identifier: GPL-3.0-or-later
use omniprog_core::buffer::DualBuffer;
use omniprog_core::image::ImageLayout;
use omniprog_core::operation::{
    DifferentialMode, OperationOptions, ProgrammerSession, WriteMode, differential_segments,
};
use omniprog_core::plan::PlanMode;
use omniprog_core::{
    BufferVerifyStatus, BusStats, ByteRange, CancelToken, ChipDatabase, ChipFamily, ChipSpec,
    Error, FastBlankCheckResult, Image, MemoryDetection, MemoryPattern, MemoryPatternCheckResult,
    Phase, Programmer, ProgrammerCapabilities, ProgrammerInfo, Progress, SpiChannelSetting,
    SpiChannelState, VerifyMismatchInfo,
};
use omniprog_testkit::MockProgrammer;
use omniprog_testkit::samples::{i2c_chip, microwire_chip, spi_nand_chip, spi_nor_chip};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

fn noop(_: omniprog_core::Progress) {}

fn read_all(
    session: &mut ProgrammerSession,
    chip: &omniprog_core::ChipSpec,
    buffers: &mut DualBuffer,
) {
    let n = buffers.layout().main_size;
    let outcome = session.read(chip, ByteRange::new(0, n), buffers, &mut noop);
    outcome.into_result().expect("read");
}

fn snapshot_read(buffers: &DualBuffer) -> Image {
    let mut image = Image::new(buffers.layout()).unwrap();
    image.write_range(0, buffers.read_buffer().main()).unwrap();
    if buffers.read_buffer().has_spare() {
        image.write_spare(0, buffers.read_buffer().spare()).unwrap();
    }
    image
}

fn assert_read_equal(buffers: &DualBuffer, expected: &Image) {
    assert_eq!(buffers.read_buffer().main().len(), expected.main().len());
    if let Some((i, (x, y))) = buffers
        .read_buffer()
        .main()
        .iter()
        .zip(expected.main().iter())
        .enumerate()
        .find(|(_, (x, y))| x != y)
    {
        panic!("main mismatch at 0x{i:x}: {x:02x} != {y:02x}");
    }
    assert_eq!(buffers.read_buffer().spare(), expected.spare());
}

#[test]
fn spi_nor_read_and_partial_write_preserve_outside() {
    let chip = spi_nor_chip(64 * 1024, 4096, false);
    let mut mock = MockProgrammer::for_chip(&chip).unwrap();
    mock.fill_pattern();
    let mut session = ProgrammerSession::new(Box::new(mock));

    let layout = ImageLayout::for_chip(&chip).unwrap();
    let mut buffers = DualBuffer::new(layout).unwrap();
    read_all(&mut session, &chip, &mut buffers);
    let base = snapshot_read(&buffers);
    buffers.copy_read_to_write();

    // Unaligned range spanning two 4 KiB erase units.
    let target = ByteRange::new(0x0F00, 0x600);
    let new_data: Vec<u8> = (0..target.len).map(|i| (i as u8) ^ 0xA5).collect();
    let mut expected = base.clone();
    // Literal write programs without a pre-erase, so NOR bits can only go 1->0.
    let programmed: Vec<u8> = new_data
        .iter()
        .enumerate()
        .map(|(i, byte)| byte & base.get(target.offset + i as u64, 1).unwrap()[0])
        .collect();
    expected.write_range(target.offset, &programmed).unwrap();
    buffers
        .write_buffer_mut()
        .write_range(target.offset, &new_data)
        .unwrap();

    let mut phases = Vec::new();
    let mut progress = |p: omniprog_core::Progress| phases.push(p.phase);
    let outcome = session.write(
        &chip,
        target,
        &buffers,
        OperationOptions {
            verify: false,
            ..Default::default()
        },
        &mut progress,
    );
    let report = outcome
        .result
        .as_ref()
        .map(|_| ())
        .map_err(|e| format!("{e:?}"));
    assert!(report.is_ok(), "{report:?}");
    let report = outcome.report;
    assert!(!report.verified);
    assert_eq!(report.bytes_erased, 0, "write must not erase first");
    assert!(report.backup.is_none(), "write must not read a backup");
    assert!(phases.contains(&Phase::Programming));
    assert!(!phases.contains(&Phase::Erasing));

    let mut actual = DualBuffer::new(layout).unwrap();
    read_all(&mut session, &chip, &mut actual);
    assert_read_equal(&actual, &expected);
}

#[test]
fn spi_nor_bit_clear_only_does_not_erase() {
    let chip = spi_nor_chip(64 * 1024, 4096, false);
    let mock = MockProgrammer::for_chip(&chip).unwrap(); // erased, all FF
    let mut session = ProgrammerSession::new(Box::new(mock));
    let layout = ImageLayout::for_chip(&chip).unwrap();
    let target = ByteRange::new(0x123, 37);
    let mut buffers = DualBuffer::new(layout).unwrap();
    read_all(&mut session, &chip, &mut buffers);
    let expected = {
        let mut image = Image::new(layout).unwrap();
        image.write_range(target.offset, &[0x5Au8; 37]).unwrap();
        image
    };
    buffers
        .write_buffer_mut()
        .write_range(target.offset, &[0x5Au8; 37])
        .unwrap();
    let outcome = session.write(
        &chip,
        target,
        &buffers,
        OperationOptions::default(),
        &mut noop,
    );
    assert!(outcome.result.is_ok(), "{:?}", outcome.result);
    assert_eq!(outcome.report.bytes_erased, 0);
    assert!(outcome.report.verified);

    let mut actual = DualBuffer::new(layout).unwrap();
    read_all(&mut session, &chip, &mut actual);
    assert_read_equal(&actual, &expected);
}

#[test]
fn spi_nor_four_byte_addressing() {
    let chip = spi_nor_chip(128 * 1024, 4096, true);
    let mut mock = MockProgrammer::for_chip(&chip).unwrap();
    mock.fill_pattern();
    let mut session = ProgrammerSession::new(Box::new(mock));
    let layout = ImageLayout::for_chip(&chip).unwrap();
    let mut buffers = DualBuffer::new(layout).unwrap();
    read_all(&mut session, &chip, &mut buffers);
    let base = snapshot_read(&buffers);
    buffers.copy_read_to_write();
    let target = ByteRange::new(0x2000, 300);
    let mut expected = base.clone();
    let data: Vec<u8> = (0..300).map(|i| (i * 3) as u8).collect();
    let programmed: Vec<u8> = data
        .iter()
        .enumerate()
        .map(|(i, byte)| byte & base.get(target.offset + i as u64, 1).unwrap()[0])
        .collect();
    expected.write_range(target.offset, &programmed).unwrap();
    buffers
        .write_buffer_mut()
        .write_range(target.offset, &data)
        .unwrap();
    let outcome = session.write(
        &chip,
        target,
        &buffers,
        OperationOptions {
            verify: false,
            ..Default::default()
        },
        &mut noop,
    );
    assert!(outcome.result.is_ok(), "{:?}", outcome.result);
    assert_eq!(outcome.report.bytes_erased, 0);
    let mut actual = DualBuffer::new(layout).unwrap();
    read_all(&mut session, &chip, &mut actual);
    assert_read_equal(&actual, &expected);
}

#[test]
fn spi_nor_erase_preserve_outside_and_blank_check() {
    let chip = spi_nor_chip(64 * 1024, 4096, false);
    let mut mock = MockProgrammer::for_chip(&chip).unwrap();
    mock.fill_pattern();
    let mut session = ProgrammerSession::new(Box::new(mock));
    let layout = ImageLayout::for_chip(&chip).unwrap();
    let mut buffers = DualBuffer::new(layout).unwrap();
    read_all(&mut session, &chip, &mut buffers);
    let base = snapshot_read(&buffers);

    let target = ByteRange::new(0x234, 0x100);
    let mut expected = base.clone();
    // Default preserve_outside performs an RMW: the affected erase unit is
    // erased and bytes outside the requested range are restored, so only the
    // target bytes become 0xFF.
    expected.fill(target, 0xFF).unwrap();
    let outcome = session.erase(&chip, target, OperationOptions::default(), &mut noop);
    assert!(outcome.result.is_ok(), "{:?}", outcome.result);
    assert!(outcome.report.backup.is_none());
    assert!(outcome.report.bytes_written > 0);
    assert!(
        !outcome.report.verified,
        "erase must not read back by default"
    );
    let mut actual = DualBuffer::new(layout).unwrap();
    read_all(&mut session, &chip, &mut actual);
    assert_read_equal(&actual, &expected);

    // Turning preserve_outside off restores the literal whole-erase-unit
    // behavior.
    let unaligned = ByteRange::new(0x3123, 0x20);
    let mut whole = expected.clone();
    whole.fill(ByteRange::new(0x3000, 0x1000), 0xFF).unwrap();
    let outcome = session.erase(
        &chip,
        unaligned,
        OperationOptions {
            preserve_outside: false,
            ..Default::default()
        },
        &mut noop,
    );
    assert!(outcome.result.is_ok(), "{:?}", outcome.result);
    assert_eq!(outcome.report.bytes_erased, 0x1000);
    let mut actual = DualBuffer::new(layout).unwrap();
    read_all(&mut session, &chip, &mut actual);
    assert_read_equal(&actual, &whole);

    // Erasing an aligned 4 KiB unit should make it blank.
    let unit = ByteRange::new(0x2000, 4096);
    let outcome = session.erase(
        &chip,
        unit,
        OperationOptions {
            verify: true,
            fast_verify: false,
            preserve_outside: true,
            write_mode: WriteMode::Full,
            skip_blank: false,
        },
        &mut noop,
    );
    assert!(outcome.result.is_ok(), "{:?}", outcome.result);
    let blank = session.blank_check(&chip, unit, &mut noop);
    assert!(blank.result.is_ok(), "{:?}", blank.result);
    assert!(blank.report.verified);
}

#[test]
fn spi_nor_pattern_fill_preserves_outside_and_repeats_pattern() {
    let chip = spi_nor_chip(64 * 1024, 4096, false);
    let mut mock = MockProgrammer::for_chip(&chip).unwrap();
    mock.fill_pattern();
    let mut session = ProgrammerSession::new(Box::new(mock));
    let layout = ImageLayout::for_chip(&chip).unwrap();
    let mut before = DualBuffer::new(layout).unwrap();
    read_all(&mut session, &chip, &mut before);
    let base = snapshot_read(&before);

    let target = ByteRange::new(0x234, 0x200);
    let pattern = [0xAAu8, 0x55, 0x00, 0xFF];
    let outcome = session.pattern_fill(
        &chip,
        target,
        &pattern,
        OperationOptions::default(),
        &mut noop,
    );
    let report = outcome.into_result().expect("pattern fill");
    assert!(report.verified);

    let mut actual = DualBuffer::new(ImageLayout::for_chip(&chip).unwrap()).unwrap();
    read_all(&mut session, &chip, &mut actual);
    for index in 0..chip.size_bytes {
        let expected = if index >= target.offset && index < target.offset + target.len {
            pattern[((index - target.offset) as usize) % pattern.len()]
        } else {
            base.get(index, 1).unwrap()[0]
        };
        assert_eq!(
            actual.read_buffer().get(index, 1).unwrap()[0],
            expected,
            "byte at 0x{index:X}"
        );
    }
}

#[test]
fn spi_nor_verify_detects_mismatch() {
    let chip = spi_nor_chip(4096, 4096, false);
    let mock = MockProgrammer::for_chip(&chip).unwrap();
    let mut session = ProgrammerSession::new(Box::new(mock));
    let layout = ImageLayout::for_chip(&chip).unwrap();
    let mut buffers = DualBuffer::new(layout).unwrap();
    buffers
        .write_buffer_mut()
        .fill(ByteRange::new(0, 4096), 0x00)
        .unwrap(); // chip is erased
    let outcome = session.verify(&chip, ByteRange::new(0, 4096), &buffers, &mut noop);
    match outcome.result {
        Err(Error::VerifyMismatch {
            offset,
            expected,
            actual,
        }) => {
            assert_eq!(offset, 0);
            assert_eq!(expected, 0);
            assert_eq!(actual, 0xFF);
        }
        other => panic!("expected mismatch, got {other:?}"),
    }
    let verify = outcome.report.verify_result.expect("verify result");
    assert_eq!(verify.read_buffer, BufferVerifyStatus::NotCovered);
    assert_eq!(
        verify.write_buffer,
        BufferVerifyStatus::Mismatch {
            checked_bytes: 4096,
            mismatch_bytes: 4096,
            first_mismatch: VerifyMismatchInfo {
                offset: 0,
                expected: 0,
                actual: 0xFF,
            },
        }
    );
    assert!(!verify.passed());
}

#[test]
fn verify_compares_both_buffers_without_writing_read_buffer() {
    let chip = spi_nor_chip(4096, 4096, false);
    let mut mock = MockProgrammer::for_chip(&chip).unwrap();
    mock.as_spi_nor_mut().unwrap().memory = vec![0xAA; 4096];
    let mut session = ProgrammerSession::new(Box::new(mock));
    let layout = ImageLayout::for_chip(&chip).unwrap();
    let mut buffers = DualBuffer::new(layout).unwrap();
    read_all(&mut session, &chip, &mut buffers);
    let range = ByteRange::full(4096);

    // Chip matches the read buffer; the untouched write buffer (all FF) mismatches.
    let outcome = session.verify(&chip, range, &buffers, &mut noop);
    let verify = outcome.report.verify_result.expect("verify result");
    assert_eq!(
        verify.read_buffer,
        BufferVerifyStatus::Match {
            checked_bytes: 4096
        }
    );
    assert_eq!(
        verify.write_buffer,
        BufferVerifyStatus::Mismatch {
            checked_bytes: 4096,
            mismatch_bytes: 4096,
            first_mismatch: VerifyMismatchInfo {
                offset: 0,
                expected: 0xFF,
                actual: 0xAA,
            },
        }
    );
    assert!(!verify.passed());
    assert!(outcome.result.is_err());
    // Verification read the chip into temporary memory only, not the read buffer.
    assert_eq!(buffers.read_buffer().get(0, 4096).unwrap(), &[0xAA; 4096]);

    // Erase first (literal erase), then program the target; now chip matches
    // the write buffer but not the old read snapshot.
    session
        .erase(&chip, range, OperationOptions::default(), &mut noop)
        .into_result()
        .unwrap();
    buffers
        .write_buffer_mut()
        .write_range(0, &[0x55; 4096])
        .unwrap();
    session
        .write(
            &chip,
            range,
            &buffers,
            OperationOptions::default(),
            &mut noop,
        )
        .into_result()
        .unwrap();
    let outcome = session.verify(&chip, range, &buffers, &mut noop);
    let verify = outcome.report.verify_result.expect("verify result");
    assert_eq!(
        verify.read_buffer,
        BufferVerifyStatus::Mismatch {
            checked_bytes: 4096,
            mismatch_bytes: 4096,
            first_mismatch: VerifyMismatchInfo {
                offset: 0,
                expected: 0xAA,
                actual: 0x55,
            },
        }
    );
    assert_eq!(
        verify.write_buffer,
        BufferVerifyStatus::Match {
            checked_bytes: 4096
        }
    );
    assert!(verify.passed());
    assert!(outcome.result.is_ok());
    assert_eq!(outcome.report.bytes_read, 4096);

    // A fresh read updates only the read buffer; both now match the chip.
    read_all(&mut session, &chip, &mut buffers);
    let outcome = session.verify(&chip, range, &buffers, &mut noop);
    let verify = outcome.report.verify_result.expect("verify result");
    assert_eq!(
        verify.read_buffer,
        BufferVerifyStatus::Match {
            checked_bytes: 4096
        }
    );
    assert_eq!(
        verify.write_buffer,
        BufferVerifyStatus::Match {
            checked_bytes: 4096
        }
    );
    assert!(verify.passed());
    assert!(outcome.result.is_ok());
}

#[test]
fn i2c_read_and_unaligned_page_write() {
    let chip = i2c_chip(64 * 1024, 64);
    let mut mock = MockProgrammer::for_chip(&chip).unwrap();
    mock.fill_pattern();
    let mut session = ProgrammerSession::new(Box::new(mock));
    let layout = ImageLayout::for_chip(&chip).unwrap();
    let mut buffers = DualBuffer::new(layout).unwrap();
    read_all(&mut session, &chip, &mut buffers);
    let base = snapshot_read(&buffers);
    buffers.copy_read_to_write();

    // Range crossing a 64-byte page boundary.
    let target = ByteRange::new(0x1020, 100);
    let data: Vec<u8> = (0..100).map(|i| (i as u8).wrapping_mul(13)).collect();
    let mut expected = base.clone();
    expected.write_range(target.offset, &data).unwrap();
    buffers
        .write_buffer_mut()
        .write_range(target.offset, &data)
        .unwrap();
    let outcome = session.write(
        &chip,
        target,
        &buffers,
        OperationOptions::default(),
        &mut noop,
    );
    assert!(outcome.result.is_ok(), "{:?}", outcome.result);
    assert!(outcome.report.verified);
    let mut actual = DualBuffer::new(layout).unwrap();
    read_all(&mut session, &chip, &mut actual);
    assert_read_equal(&actual, &expected);

    // Erase/fill a range and verify it reads back as FF.
    let erase = ByteRange::new(0x2100, 300);
    let outcome = session.erase(&chip, erase, OperationOptions::default(), &mut noop);
    assert!(outcome.result.is_ok(), "{:?}", outcome.result);
    let mut after = DualBuffer::new(layout).unwrap();
    read_all(&mut session, &chip, &mut after);
    assert!(
        after
            .read_buffer()
            .read_range(erase.offset, erase.len as usize)
            .unwrap()
            .iter()
            .all(|b| *b == 0xFF)
    );
    // Outside the range is unchanged.
    assert_eq!(
        after.read_buffer().get(0, 0x100).unwrap(),
        expected.get(0, 0x100).unwrap()
    );
}

#[test]
fn microwire_partial_word_write_and_erase() {
    let chip = microwire_chip(2048, 16, 10);
    let mut mock = MockProgrammer::for_chip(&chip).unwrap();
    mock.fill_pattern();
    let mut session = ProgrammerSession::new(Box::new(mock));
    let layout = ImageLayout::for_chip(&chip).unwrap();
    let mut buffers = DualBuffer::new(layout).unwrap();
    read_all(&mut session, &chip, &mut buffers);
    let base = snapshot_read(&buffers);
    buffers.copy_read_to_write();

    // Odd start and odd length: both ends share a 16-bit word with untouched bytes.
    let target = ByteRange::new(0x101, 19);
    let data: Vec<u8> = (0..19).map(|i| 0x10 + i as u8).collect();
    let mut expected = base.clone();
    expected.write_range(target.offset, &data).unwrap();
    buffers
        .write_buffer_mut()
        .write_range(target.offset, &data)
        .unwrap();
    let outcome = session.write(
        &chip,
        target,
        &buffers,
        OperationOptions::default(),
        &mut noop,
    );
    assert!(outcome.result.is_ok(), "{:?}", outcome.result);
    assert!(outcome.report.verified);
    let mut actual = DualBuffer::new(layout).unwrap();
    read_all(&mut session, &chip, &mut actual);
    assert_read_equal(&actual, &expected);

    // Erase an unaligned range: the touched words become FF, neighbours survive.
    let erase = ByteRange::new(0x201, 5);
    let mut expected_after_erase = expected.clone();
    expected_after_erase.fill(erase, 0xFF).unwrap();
    let outcome = session.erase(&chip, erase, OperationOptions::default(), &mut noop);
    assert!(outcome.result.is_ok(), "{:?}", outcome.result);
    let mut after = DualBuffer::new(layout).unwrap();
    read_all(&mut session, &chip, &mut after);
    assert_read_equal(&after, &expected_after_erase);
}

#[test]
fn spi_nand_partial_block_rmw_and_bad_block_refusal() {
    let chip = spi_nand_chip(4, 4);
    let mut mock = MockProgrammer::for_chip(&chip).unwrap();
    mock.fill_pattern();
    mock.as_spi_nand_mut().unwrap().set_bad_block(3);
    let mut session = ProgrammerSession::new(Box::new(mock));
    let layout = ImageLayout::for_chip(&chip).unwrap();
    let mut buffers = DualBuffer::new(layout).unwrap();
    read_all(&mut session, &chip, &mut buffers);
    let base = snapshot_read(&buffers);
    buffers.copy_read_to_write();
    assert!(
        base.get(chip.size_bytes - 16, 16)
            .unwrap()
            .iter()
            .all(|b| *b == 0xFF)
    );

    let block_size = 2048 * 4;
    let target = ByteRange::new(block_size + 100, 50);
    let data: Vec<u8> = (0..50).map(|i| (i as u8) ^ 0x77).collect();
    let mut expected = base.clone();
    expected.write_range(target.offset, &data).unwrap();
    buffers
        .write_buffer_mut()
        .write_range(target.offset, &data)
        .unwrap();
    let outcome = session.write(
        &chip,
        target,
        &buffers,
        OperationOptions::default(),
        &mut noop,
    );
    assert!(outcome.result.is_ok(), "{:?}", outcome.result);
    assert!(outcome.report.verified);
    assert_eq!(outcome.report.bytes_erased, 0, "write must not erase first");
    assert!(
        outcome.report.backup.is_none(),
        "write must not read a backup"
    );

    let mut actual = DualBuffer::new(layout).unwrap();
    read_all(&mut session, &chip, &mut actual);
    assert_read_equal(&actual, &expected);

    // A range intersecting bad block 3 must be refused before any change.
    let bad_range = ByteRange::new(chip.size_bytes - 20, 10);
    let outcome = session.write(
        &chip,
        bad_range,
        &buffers,
        OperationOptions::default(),
        &mut noop,
    );
    assert!(matches!(outcome.result, Err(Error::BadBlock { .. })));
    assert!(!outcome.report.partial);
}

#[test]
fn spi_nand_ecc_error_aborts_before_modifying() {
    let chip = spi_nand_chip(2, 4);
    let mut mock = MockProgrammer::for_chip(&chip).unwrap();
    mock.fill_pattern();
    let block_size = 2048 * 4;
    // Page 1 is in block 0 and is outside the target; it must be preserved.
    mock.as_spi_nand_mut().unwrap().ecc_uncorrectable.insert(5);
    let mut session = ProgrammerSession::new(Box::new(mock));
    let layout = ImageLayout::for_chip(&chip).unwrap();
    let mut buffers = DualBuffer::new(layout).unwrap();
    let target = ByteRange::new(block_size + 2048 * 2 + 10, 20);
    buffers
        .write_buffer_mut()
        .write_range(target.offset, &[0x12u8; 20])
        .unwrap();
    let outcome = session.write(
        &chip,
        target,
        &buffers,
        OperationOptions::default(),
        &mut noop,
    );
    assert!(matches!(
        outcome.result,
        Err(Error::EccUncorrectable { .. })
    ));
    assert!(!outcome.report.partial, "must fail before erase");
    assert_eq!(outcome.report.bytes_erased, 0);
}

#[test]
fn nand_spare_write_programs_edited_spare_without_touching_main() {
    let chip = spi_nand_chip(2, 4);
    let geom = chip.nand_geometry().unwrap();
    let mut mock = MockProgrammer::for_chip(&chip).unwrap();
    mock.fill_pattern();
    {
        let nand = mock.as_spi_nand_mut().unwrap();
        for (i, byte) in nand.spare.iter_mut().enumerate() {
            *byte = (i as u8).wrapping_mul(7) ^ 0x5A;
        }
        // Keep factory bad-block markers in the first two OOB bytes of each
        // block's first page at 0xFF so the blocks are treated as good.
        let ppb = geom.pages_per_block as usize;
        let oob = geom.oob_size as usize;
        for block in 0..geom.block_count as usize {
            let off = block * ppb * oob;
            nand.spare[off] = 0xFF;
            nand.spare[off + 1] = 0xFF;
        }
    }
    let mut session = ProgrammerSession::new(Box::new(mock));
    let layout = ImageLayout::for_chip(&chip).unwrap();
    let mut buffers = DualBuffer::new(layout).unwrap();
    read_all(&mut session, &chip, &mut buffers);
    buffers.copy_read_to_write();

    let oob = geom.oob_size as usize;
    let spare_off = oob + 3; // block 0, page 1, OOB byte 3
    buffers
        .write_buffer_mut()
        .write_spare(spare_off as u64, &[0x12, 0x34])
        .unwrap();
    assert!(buffers.write_buffer().spare_edited());
    let expected_main = buffers.write_buffer().main().to_vec();
    let expected_spare = buffers.write_buffer().spare().to_vec();

    let outcome = session.write(
        &chip,
        ByteRange::full(chip.size_bytes),
        &buffers,
        OperationOptions {
            write_mode: WriteMode::Differential,
            verify: true,
            ..Default::default()
        },
        &mut noop,
    );
    let report = outcome.into_result().unwrap();
    assert!(report.verified);

    let mut actual = DualBuffer::new(ImageLayout::for_chip(&chip).unwrap()).unwrap();
    read_all(&mut session, &chip, &mut actual);
    assert_eq!(actual.read_buffer().main(), expected_main.as_slice());
    assert_eq!(actual.read_buffer().spare(), expected_spare.as_slice());
}

/// High-level programmer (like XTW-5 `.8N`) whose native engine handles NOR
/// but whose SPI NAND operations must route through raw page-sized SPI transfers.
struct RawNandMemoryOpsMock {
    inner: MockProgrammer,
    info: ProgrammerInfo,
}

impl RawNandMemoryOpsMock {
    fn new(chip: &ChipSpec) -> Self {
        let mut inner = MockProgrammer::for_chip(chip).unwrap();
        inner.fill_pattern();
        let mut info = inner.info().clone();
        info.capabilities.spi = true;
        Self { inner, info }
    }
}

impl Programmer for RawNandMemoryOpsMock {
    fn info(&self) -> &ProgrammerInfo {
        &self.info
    }

    fn supports_memory_ops(&self) -> bool {
        true
    }

    fn supports_raw_spi_nand(&self) -> bool {
        true
    }

    fn spi_transfer(&mut self, write: &[u8], read_len: usize) -> Result<Vec<u8>, Error> {
        self.inner.spi_transfer(write, read_len)
    }

    fn now(&mut self) -> std::time::Duration {
        self.inner.now()
    }

    fn delay(&mut self, duration: std::time::Duration) {
        self.inner.delay(duration);
    }

    fn stats(&self) -> omniprog_core::bus::BusStats {
        self.inner.stats()
    }

    fn reset_stats(&mut self) {
        self.inner.reset_stats();
    }

    fn close(&mut self) -> Result<(), Error> {
        self.inner.close()
    }
}

#[test]
fn high_level_programmer_with_raw_spi_nand_uses_nand_protocol() {
    let chip = spi_nand_chip(2, 4);
    let geom = chip.nand_geometry().unwrap();
    let mut session = ProgrammerSession::new(Box::new(RawNandMemoryOpsMock::new(&chip)));
    let layout = ImageLayout::for_chip(&chip).unwrap();
    let mut buffers = DualBuffer::new(layout).unwrap();
    read_all(&mut session, &chip, &mut buffers);
    assert_eq!(buffers.read_buffer().main().len() as u64, chip.size_bytes);
    assert_eq!(
        buffers.read_buffer().spare().len() as u64,
        geom.spare_size(chip.size_bytes)
    );

    let patch = ByteRange::new(100, 20);
    let data = vec![0x3C; 20];
    buffers
        .write_buffer_mut()
        .write_range(patch.offset, &data)
        .unwrap();
    let outcome = session.write(
        &chip,
        patch,
        &buffers,
        OperationOptions {
            verify: true,
            ..Default::default()
        },
        &mut noop,
    );
    outcome.into_result().unwrap();

    let mut actual = DualBuffer::new(ImageLayout::for_chip(&chip).unwrap()).unwrap();
    read_all(&mut session, &chip, &mut actual);
    assert_eq!(actual.read_buffer().get(patch.offset, 20).unwrap(), &data);

    let erase = ByteRange::new(0, geom.block_size);
    session
        .erase(&chip, erase, OperationOptions::default(), &mut noop)
        .into_result()
        .unwrap();
    let mut after = DualBuffer::new(ImageLayout::for_chip(&chip).unwrap()).unwrap();
    read_all(&mut session, &chip, &mut after);
    assert!(
        after.read_buffer().main()[..geom.block_size as usize]
            .iter()
            .all(|b| *b == 0xFF)
    );
}

#[test]
fn sfdp_is_read_and_parsed() {
    let chip = spi_nor_chip(64 * 1024, 4096, false);
    let mut mock = MockProgrammer::for_chip(&chip).unwrap();
    let mut sfdp = vec![0u8; 256];
    sfdp[0..4].copy_from_slice(b"SFDP");
    sfdp[4] = 6;
    sfdp[5] = 1;
    sfdp[6] = 0;
    sfdp[8] = 0x00;
    sfdp[10] = 1;
    sfdp[11] = 9;
    sfdp[12] = 0x30;
    sfdp[15] = 0xFF;
    let table = &mut sfdp[0x30..];
    table[0..4].copy_from_slice(&(2u32 << 17).to_le_bytes());
    let bits: u32 = (64 * 1024 * 8) - 1;
    table[4..8].copy_from_slice(&bits.to_le_bytes());
    table[28..32].copy_from_slice(&(0x0Cu32 | (0x20 << 8)).to_le_bytes());
    table[40..44].copy_from_slice(&(8u32 << 4).to_le_bytes());
    mock.as_spi_nor_mut().unwrap().sfdp = Some(sfdp);
    let mut session = ProgrammerSession::new(Box::new(mock));
    let parsed = session.read_sfdp(&chip).unwrap();
    assert_eq!(parsed.density_bytes, Some(64 * 1024));
    assert_eq!(parsed.address_bytes, Some(4));
    assert_eq!(parsed.page_size, 256);
    assert_eq!(parsed.erase_ops[0].size, 4096);
    let refined = parsed.apply_to_chip(&chip).unwrap();
    assert!(matches!(
        refined.geometry,
        omniprog_core::ChipGeometry::SpiNor {
            addressing: omniprog_core::model::NorAddressing::FourByte(_),
            ..
        }
    ));
}

#[test]
fn pre_cancelled_operation_fails_cleanly() {
    let chip = spi_nor_chip(4096, 4096, false);
    let mock = MockProgrammer::for_chip(&chip).unwrap();
    let mut session = ProgrammerSession::new(Box::new(mock));
    session.cancel_token().cancel();
    let layout = ImageLayout::for_chip(&chip).unwrap();
    let mut buffers = DualBuffer::new(layout).unwrap();
    let outcome = session.read(&chip, ByteRange::new(0, 4096), &mut buffers, &mut noop);
    assert!(matches!(outcome.result, Err(Error::Cancelled)));
    assert_eq!(outcome.report.bytes_read, 0);
}

#[test]
fn detection_uses_database_and_groups_candidates() {
    let db = ChipDatabase::bundled().unwrap();
    // Use a chip whose ID is actually in the database so detection resolves it.
    let chip = db
        .chips()
        .iter()
        .find(|c| {
            c.family == omniprog_core::ChipFamily::SpiNor && c.jedec_id.is_some() && !c.writable
                || c.name.starts_with("W25Q64")
        })
        .cloned()
        .unwrap_or_else(|| spi_nor_chip(64 * 1024, 4096, false));
    let mut mock = MockProgrammer::for_chip(&chip).unwrap();
    mock.as_spi_nor_mut().unwrap().chip.jedec_id = Some([0xEF, 0x40, 0x17]);
    // W25Q64JV is 0xEF4017 in the IMSProg database in most revisions.
    let mut session = ProgrammerSession::new(Box::new(mock));
    let result = session.detect_nor(&db).unwrap();
    assert_eq!(result.id, Some(vec![0xEF, 0x40, 0x17]));
    assert!(!result.candidates.is_empty());
    assert!(
        result
            .candidates
            .iter()
            .all(|c| c.jedec_id == Some([0xEF, 0x40, 0x17]))
    );
}

#[test]
fn auto_detection_prefers_nor_and_selects_only_unique_match() {
    let db = ChipDatabase::bundled().unwrap();
    let nor = db
        .chips()
        .iter()
        .find(|c| {
            c.family == omniprog_core::ChipFamily::SpiNor
                && c.jedec_id.is_some_and(|id| {
                    db.by_jedec(id)
                        .iter()
                        .filter(|x| x.family == omniprog_core::ChipFamily::SpiNor)
                        .count()
                        == 1
                })
        })
        .cloned()
        .expect("a uniquely identifiable SPI NOR in the bundled database");
    let mut device = spi_nor_chip(64 * 1024, 4096, false);
    device.jedec_id = nor.jedec_id;
    let mock = MockProgrammer::for_chip(&device).unwrap();
    let mut session = ProgrammerSession::new(Box::new(mock));

    let detected = session.detect_auto(&db).unwrap();
    assert_eq!(detected.probes.len(), 1);
    assert_eq!(detected.primary.family, omniprog_core::ChipFamily::SpiNor);
    assert_eq!(detected.primary.candidates.len(), 1);
    assert_eq!(detected.primary.candidates[0].id, nor.id);
    assert_eq!(detected.primary.id, nor.jedec_id.map(|id| id.to_vec()));
}

#[test]
fn auto_detection_falls_back_to_spi_nand() {
    let db = ChipDatabase::bundled().unwrap();
    let nand = db
        .chips()
        .iter()
        .find(|c| {
            c.family == omniprog_core::ChipFamily::SpiNand
                && c.jedec_id.is_some_and(|id| {
                    db.by_jedec(id)
                        .iter()
                        .filter(|x| x.family == omniprog_core::ChipFamily::SpiNand)
                        .count()
                        == 1
                })
        })
        .cloned()
        .expect("a uniquely identifiable SPI NAND in the bundled database");
    let mut device = spi_nand_chip(4, 4);
    device.jedec_id = nand.jedec_id;
    let mock = MockProgrammer::for_chip(&device).unwrap();
    let mut session = ProgrammerSession::new(Box::new(mock));

    let detected = session.detect_auto(&db).unwrap();
    assert_eq!(detected.probes.len(), 2);
    assert_eq!(detected.probes[0].family, omniprog_core::ChipFamily::SpiNor);
    assert!(detected.probes[0].candidates.is_empty());
    assert_eq!(detected.primary.family, omniprog_core::ChipFamily::SpiNand);
    assert_eq!(detected.primary.candidates.len(), 1);
    assert_eq!(detected.primary.candidates[0].id, nand.id);
}

#[test]
fn auto_detection_keeps_no_candidate_for_unknown_or_blank_ids() {
    let db = ChipDatabase::bundled().unwrap();

    let mut device = spi_nor_chip(64 * 1024, 4096, false);
    device.jedec_id = Some([0x12, 0x34, 0x56]);
    let mock = MockProgrammer::for_chip(&device).unwrap();
    let mut session = ProgrammerSession::new(Box::new(mock));
    let detected = session.detect_auto(&db).unwrap();
    assert_eq!(detected.probes.len(), 2);
    assert!(detected.primary.candidates.is_empty());
    assert!(
        detected
            .primary
            .notes
            .iter()
            .any(|note| note.contains("NOR ID 12 34 56") && note.contains("NAND ID 12 34 56"))
    );

    let mut blank = spi_nor_chip(64 * 1024, 4096, false);
    blank.jedec_id = None;
    let mock = MockProgrammer::for_chip(&blank).unwrap();
    let mut session = ProgrammerSession::new(Box::new(mock));
    let detected = session.detect_auto(&db).unwrap();
    assert!(detected.primary.candidates.is_empty());
    assert!(
        detected
            .primary
            .notes
            .iter()
            .any(|note| note.contains("未检测到 SPI NOR 或 SPI NAND"))
    );
}

#[test]
fn preview_warns_about_unaligned_erase() {
    let chip = spi_nor_chip(64 * 1024, 4096, false);
    let mock = MockProgrammer::for_chip(&chip).unwrap();
    let session = ProgrammerSession::new(Box::new(mock));
    let preview = session
        .preview(&chip, PlanMode::Erase, ByteRange::new(100, 10), false, true)
        .unwrap();
    assert_eq!(preview.affected_units, 1);
    assert_eq!(preview.unit_bytes, 4096);
    assert!(!preview.notes.is_empty());
}

#[test]
fn security_register_reads_follow_chip_profile() {
    let db = ChipDatabase::bundled().unwrap();
    for algorithm in [3u8, 5u8, 6u8, 0x11u8] {
        let chip = db
            .chips()
            .iter()
            .find(|c| {
                c.family == omniprog_core::ChipFamily::SpiNor
                    && c.raw_algorithm == algorithm
                    && omniprog_core::security::security_register_profile(c).is_some()
            })
            .cloned()
            .unwrap_or_else(|| {
                let mut chip = db
                    .chips()
                    .iter()
                    .find(|c| c.family == omniprog_core::ChipFamily::SpiNor)
                    .cloned()
                    .unwrap();
                chip.raw_algorithm = algorithm;
                chip
            });
        let profile = omniprog_core::security::security_register_profile(&chip).unwrap();
        assert_eq!(profile.algorithm, algorithm);
        assert!(!profile.registers.is_empty());
        let mut mock = MockProgrammer::for_chip(&chip).unwrap();
        mock.fill_pattern();
        let expected = mock.as_spi_nor().unwrap().security.clone();
        let mut session = ProgrammerSession::new(Box::new(mock));
        for (index, reg) in profile.registers.iter().enumerate() {
            let got = session.read_security_register(&chip, index).unwrap();
            assert_eq!(got.index, index);
            assert_eq!(got.number, reg.number);
            assert_eq!(got.address, reg.address);
            assert_eq!(got.data.len(), reg.size);
            assert_eq!(
                got.data, expected[index],
                "algorithm {algorithm:#x} reg {index}"
            );
        }
        assert!(
            session
                .read_security_register(&chip, profile.registers.len())
                .is_err()
        );
    }
}

#[test]
fn security_register_requires_known_profile() {
    let chip = spi_nor_chip(64 * 1024, 4096, false);
    assert!(omniprog_core::security::security_register_profile(&chip).is_none());
    let mock = MockProgrammer::for_chip(&chip).unwrap();
    let mut session = ProgrammerSession::new(Box::new(mock));
    assert!(matches!(
        session.read_security_register(&chip, 0),
        Err(Error::Unsupported(_))
    ));
    assert!(matches!(
        session.write_security_register(&chip, 0, &[0xAA; 256]),
        Err(Error::Unsupported(_))
    ));
}

#[test]
fn security_register_write_and_erase_follow_chip_profile() {
    let db = ChipDatabase::bundled().unwrap();
    for algorithm in [1u8, 2, 3, 4, 5, 6, 0x11] {
        let mut chip = db
            .chips()
            .iter()
            .filter(|c| {
                c.family == omniprog_core::ChipFamily::SpiNor
                    && matches!(c.geometry, omniprog_core::ChipGeometry::SpiNor { .. })
            })
            .min_by_key(|c| c.size_bytes)
            .cloned()
            .unwrap();
        chip.raw_algorithm = algorithm;
        let profile = omniprog_core::security::security_register_profile(&chip).unwrap();
        let mock = MockProgrammer::for_chip(&chip).unwrap();
        let mut session = ProgrammerSession::new(Box::new(mock));
        for (index, reg) in profile.registers.iter().enumerate() {
            let payload: Vec<u8> = (0..reg.size)
                .map(|i| ((i as u8).wrapping_mul(37)) ^ 0xA5)
                .collect();
            let written = session
                .write_security_register(&chip, index, &payload)
                .unwrap();
            assert_eq!(written.data, payload);
            let got = session.read_security_register(&chip, index).unwrap();
            assert_eq!(got.data, payload, "algorithm {algorithm:#x} reg {index}");
            if profile.opcodes.erase != 0 {
                session.erase_security_register(&chip, index).unwrap();
                let erased = session.read_security_register(&chip, index).unwrap();
                assert_eq!(
                    erased.data,
                    vec![0xFF; reg.size],
                    "erase algorithm {algorithm:#x} reg {index}"
                );
            } else {
                assert!(matches!(
                    session.erase_security_register(&chip, index),
                    Err(Error::Unsupported(_))
                ));
            }
        }
        let reg = &profile.registers[0];
        assert!(matches!(
            session.write_security_register(&chip, 0, &vec![0x00; reg.size - 1]),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            session.write_security_register(&chip, profile.registers.len(), &[]),
            Err(Error::InvalidArgument(_))
        ));
    }
}

#[test]
fn differential_write_after_erase_skips_ff_target_bytes() {
    let chip = spi_nor_chip(4096, 4096, false);
    let mut mock = MockProgrammer::for_chip(&chip).unwrap();
    mock.as_spi_nor_mut().unwrap().memory = vec![0x00; 4096];
    let mut session = ProgrammerSession::new(Box::new(mock));
    let layout = ImageLayout::for_chip(&chip).unwrap();
    let mut buffers = DualBuffer::new(layout).unwrap();

    session
        .erase(
            &chip,
            ByteRange::full(chip.size_bytes),
            OperationOptions::default(),
            &mut noop,
        )
        .into_result()
        .unwrap();

    // After erase the chip is all 0xFF, so a target made of FF bytes is
    // skipped by differential write (the role formerly covered by Skip FF).
    buffers
        .write_buffer_mut()
        .write_range(0, &[0x55, 0xFF])
        .unwrap();
    let options = OperationOptions {
        write_mode: WriteMode::Differential,
        ..Default::default()
    };
    let outcome = session.write_differential_realtime(
        &chip,
        ByteRange::full(chip.size_bytes),
        &mut buffers,
        options,
        &mut noop,
    );
    let report = outcome.into_result().unwrap();
    assert_eq!(report.bytes_erased, 0);
    assert!(report.bytes_written > 0);
    let mut actual = DualBuffer::new(ImageLayout::for_chip(&chip).unwrap()).unwrap();
    read_all(&mut session, &chip, &mut actual);
    assert_eq!(actual.read_buffer().main()[0], 0x55);
    assert!(
        actual.read_buffer().main()[1..]
            .iter()
            .all(|byte| *byte == 0xFF),
        "0xFF target bytes after erase must not be programmed/erased"
    );
}

#[test]
fn chip_id_check_handles_match_mismatch_and_unsupported_families() {
    // Matching SPI NOR and SPI NAND IDs are accepted.
    let nor = spi_nor_chip(64 * 1024, 4096, false);
    let mock = MockProgrammer::for_chip(&nor).unwrap();
    let mut session = ProgrammerSession::new(Box::new(mock));
    let check = session.verify_chip_id(&nor).unwrap();
    assert!(check.checked);
    assert_eq!(check.expected, Some([0xEF, 0x40, 0x15]));
    assert_eq!(check.actual, check.expected);

    let nand = spi_nand_chip(4, 4);
    let mock = MockProgrammer::for_chip(&nand).unwrap();
    let mut session = ProgrammerSession::new(Box::new(mock));
    let check = session.verify_chip_id(&nand).unwrap();
    assert!(check.checked);
    assert_eq!(check.actual, nand.jedec_id);

    // Device reporting another ID is rejected before any destructive step.
    let mut mock = MockProgrammer::for_chip(&nor).unwrap();
    mock.as_spi_nor_mut().unwrap().chip.jedec_id = Some([0x12, 0x34, 0x56]);
    let mut session = ProgrammerSession::new(Box::new(mock));
    let err = session.verify_chip_id(&nor).unwrap_err();
    assert!(matches!(err, Error::ChipMismatch(_)));
    let message = err.to_string();
    assert!(message.contains("EF 40 15"), "{message}");
    assert!(message.contains("12 34 56"), "{message}");

    // I2C/Microwire have no standard 0x9F ID: report skipped, not failure.
    let i2c = i2c_chip(4096, 16);
    let mock = MockProgrammer::for_chip(&i2c).unwrap();
    let mut session = ProgrammerSession::new(Box::new(mock));
    let check = session.verify_chip_id(&i2c).unwrap();
    assert!(!check.checked);
    assert!(check.note.is_some());

    // Chips without an expected database ID also skip instead of guessing.
    let mut database_missing = nor.clone();
    database_missing.jedec_id = None;
    let mock = MockProgrammer::for_chip(&nor).unwrap();
    let mut session = ProgrammerSession::new(Box::new(mock));
    let check = session.verify_chip_id(&database_missing).unwrap();
    assert!(!check.checked);
    assert!(check.note.is_some());
}

#[test]
fn differential_write_requires_read_baseline_and_skips_identical_buffers() {
    let chip = spi_nor_chip(64 * 1024, 4096, false);
    let mut mock = MockProgrammer::for_chip(&chip).unwrap();
    mock.fill_pattern();
    let mut session = ProgrammerSession::new(Box::new(mock));
    let layout = ImageLayout::for_chip(&chip).unwrap();
    let mut buffers = DualBuffer::new(layout).unwrap();
    let options = OperationOptions {
        write_mode: WriteMode::Differential,
        ..Default::default()
    };

    // Without a chip read covering the target range, differential mode refuses.
    let outcome = session.write(&chip, ByteRange::new(0, 64), &buffers, options, &mut noop);
    assert!(matches!(outcome.result, Err(Error::InvalidArgument(_))));
    assert!(!outcome.report.partial);

    read_all(&mut session, &chip, &mut buffers);
    buffers.copy_read_to_write();
    let mut progress_calls = 0usize;
    let mut progress = |_p: omniprog_core::Progress| progress_calls += 1;
    let outcome = session.write(
        &chip,
        ByteRange::full(chip.size_bytes),
        &buffers,
        options,
        &mut progress,
    );
    let report = outcome.into_result().unwrap();
    assert_eq!(report.bytes_read, 0);
    assert_eq!(report.bytes_written, 0);
    assert_eq!(report.bytes_erased, 0);
    assert_eq!(progress_calls, 0);
    assert!(
        report
            .notes
            .iter()
            .any(|note| note.contains("没有需要写入的差异"))
    );
}

#[test]
fn differential_write_nor_erases_when_bits_must_change_0_to_1() {
    let chip = spi_nor_chip(64 * 1024, 4096, false);
    let mut mock = MockProgrammer::for_chip(&chip).unwrap();
    mock.fill_pattern();
    let mut session = ProgrammerSession::new(Box::new(mock));
    let layout = ImageLayout::for_chip(&chip).unwrap();
    let mut buffers = DualBuffer::new(layout).unwrap();
    read_all(&mut session, &chip, &mut buffers);
    buffers.copy_read_to_write();

    let old = buffers.write_buffer().get(0, 1).unwrap()[0];
    assert_ne!(old, 0xFF);
    // Setting bits back to 1 (e.g. restoring 0xFF over 0x11) requires erasing
    // the affected erase unit before programming.
    buffers.write_buffer_mut().write_range(0, &[0xFF]).unwrap();
    let expected = buffers.write_buffer().main().to_vec();

    let outcome = session.write(
        &chip,
        ByteRange::full(chip.size_bytes),
        &buffers,
        OperationOptions {
            write_mode: WriteMode::Differential,
            verify: true,
            ..Default::default()
        },
        &mut noop,
    );
    let report = outcome.into_result().unwrap();
    assert!(report.verified);
    assert!(report.bytes_erased >= 4096);
    assert_eq!(report.verify_crc32, Some(omniprog_core::crc32(&expected)));

    let mut actual = DualBuffer::new(layout).unwrap();
    read_all(&mut session, &chip, &mut actual);
    assert_eq!(actual.read_buffer().main(), expected.as_slice());
}

#[test]
fn differential_write_nor_only_touches_changed_units() {
    let chip = spi_nor_chip(64 * 1024, 4096, false);
    let mut mock = MockProgrammer::for_chip(&chip).unwrap();
    mock.fill_pattern();
    let mut session = ProgrammerSession::new(Box::new(mock));
    let layout = ImageLayout::for_chip(&chip).unwrap();
    let mut buffers = DualBuffer::new(layout).unwrap();
    read_all(&mut session, &chip, &mut buffers);
    buffers.copy_read_to_write();

    // Unit 0: clear one set bit -> literal write programs it without erase.
    let clear_offset_0 = buffers
        .write_buffer()
        .main()
        .iter()
        .position(|b| *b != 0)
        .expect("pattern has a non-zero byte") as u64;
    let old0 = buffers.write_buffer().get(clear_offset_0, 1).unwrap()[0];
    buffers
        .write_buffer_mut()
        .write_range(clear_offset_0, &[old0 & (old0 - 1)])
        .unwrap();
    // Unit 9: clear one set bit -> only 1->0, no erase needed.
    let clear_offset = 0x9000
        + buffers
            .write_buffer()
            .main()
            .get(0x9000..0xA000)
            .unwrap()
            .iter()
            .position(|b| *b != 0)
            .expect("pattern has a non-zero byte") as u64;
    let old = buffers.write_buffer().get(clear_offset, 1).unwrap()[0];
    buffers
        .write_buffer_mut()
        .write_range(clear_offset, &[old & (old - 1)])
        .unwrap();

    let diff = buffers.diff(ByteRange::full(chip.size_bytes)).unwrap();
    assert_eq!(diff.changed_bytes, 2);
    assert_eq!(diff.changed.len(), 2);

    let options = OperationOptions {
        write_mode: WriteMode::Differential,
        ..Default::default()
    };
    let outcome = session.write(
        &chip,
        ByteRange::full(chip.size_bytes),
        &buffers,
        options,
        &mut noop,
    );
    let report = outcome.into_result().unwrap();
    assert!(report.verified);
    assert_eq!(report.bytes_erased, 0, "write must not erase first");
    assert!(report.backup.is_none(), "write must not read a backup");
    assert!(
        report.bytes_read < 32 * 1024,
        "differential write must not read the whole chip: {}",
        report.bytes_read
    );

    let mut actual = DualBuffer::new(layout).unwrap();
    read_all(&mut session, &chip, &mut actual);
    assert_eq!(actual.read_buffer().main(), buffers.write_buffer().main());
}

struct RecordingProgrammer {
    inner: MockProgrammer,
    spi_log: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl Programmer for RecordingProgrammer {
    fn info(&self) -> &ProgrammerInfo {
        self.inner.info()
    }

    fn spi_transfer(&mut self, write: &[u8], read_len: usize) -> omniprog_core::Result<Vec<u8>> {
        self.spi_log.lock().unwrap().push(write.to_vec());
        self.inner.spi_transfer(write, read_len)
    }

    fn now(&mut self) -> std::time::Duration {
        self.inner.now()
    }

    fn delay(&mut self, duration: std::time::Duration) {
        self.inner.delay(duration);
    }

    fn stats(&self) -> BusStats {
        self.inner.stats()
    }

    fn reset_stats(&mut self) {
        self.inner.reset_stats();
    }
}

fn raw_erase_commands(log: &[Vec<u8>]) -> Vec<(u8, Option<u64>)> {
    log.iter()
        .filter_map(|transaction| {
            let opcode = *transaction.first()?;
            if !matches!(opcode, 0x20 | 0x52 | 0xD8 | 0xC7 | 0x60 | 0x62) {
                return None;
            }
            let address = if matches!(opcode, 0xC7 | 0x60 | 0x62) || transaction.len() < 4 {
                None
            } else {
                Some(
                    (u64::from(transaction[1]) << 16)
                        | (u64::from(transaction[2]) << 8)
                        | u64::from(transaction[3]),
                )
            };
            Some((opcode, address))
        })
        .collect()
}

fn raw_page_programs(log: &[Vec<u8>]) -> Vec<(u64, usize)> {
    log.iter()
        .filter_map(|transaction| {
            if transaction.first() != Some(&0x02) || transaction.len() < 5 {
                return None;
            }
            let address = (u64::from(transaction[1]) << 16)
                | (u64::from(transaction[2]) << 8)
                | u64::from(transaction[3]);
            Some((address, transaction.len() - 4))
        })
        .collect()
}

#[test]
fn full_write_skip_blank_skips_all_ff_pages_when_enabled() {
    let chip = spi_nor_chip(64 * 1024, 4096, false);
    let range = ByteRange::new(0, 0x1000); // 16 pages
    for (skip_blank, expected_pages, expected_written, expected_skipped) in [
        (false, 16usize, 4096u64, 0u64),
        (true, 2usize, 512u64, 14u64),
    ] {
        let mut mock = MockProgrammer::for_chip(&chip).unwrap();
        mock.as_spi_nor_mut().unwrap().memory = vec![0xFF; chip.size_bytes as usize];
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut session = ProgrammerSession::new(Box::new(RecordingProgrammer {
            inner: mock,
            spi_log: Arc::clone(&log),
        }));
        let layout = ImageLayout::for_chip(&chip).unwrap();
        let mut buffers = DualBuffer::new(layout).unwrap();
        buffers
            .write_buffer_mut()
            .write_range(0, &[0x12, 0x34])
            .unwrap();
        buffers
            .write_buffer_mut()
            .write_range(0x200, &[0x56])
            .unwrap();

        let outcome = session.write(
            &chip,
            range,
            &buffers,
            OperationOptions {
                verify: false,
                write_mode: WriteMode::Full,
                skip_blank,
                ..Default::default()
            },
            &mut noop,
        );
        let report = outcome.into_result().unwrap();
        assert_eq!(report.bytes_written, expected_written);
        assert_eq!(report.bytes_erased, 0);
        assert_eq!(report.bytes_read, 0);
        assert_eq!(report.skipped_blank_pages, expected_skipped);
        assert_eq!(report.skipped_blank_bytes, expected_skipped * 256);
        assert!(raw_erase_commands(&log.lock().unwrap()).is_empty());
        let programs = raw_page_programs(&log.lock().unwrap());
        assert_eq!(programs.len(), expected_pages);
        if skip_blank {
            assert_eq!(programs, vec![(0, 256), (0x200, 256)]);
            assert!(report.notes.iter().any(|note| {
                note.starts_with("跳空写入：")
                    && note.contains("跳过 14 个全 FF 页")
                    && note.contains("直接编程 2 页")
            }));
        } else {
            assert!(report.notes.iter().all(|note| !note.starts_with("跳空")));
        }

        let mut actual = DualBuffer::new(ImageLayout::for_chip(&chip).unwrap()).unwrap();
        read_all(&mut session, &chip, &mut actual);
        let mut expected = vec![0xFF; chip.size_bytes as usize];
        expected[0] = 0x12;
        expected[1] = 0x34;
        expected[0x200] = 0x56;
        assert_eq!(actual.read_buffer().main(), expected.as_slice());
    }
}

#[test]
fn raw_skip_blank_with_differential_does_not_auto_blank_check_or_rmw() {
    let chip = spi_nor_chip(64 * 1024, 4096, false);
    let mut mock = MockProgrammer::for_chip(&chip).unwrap();
    mock.as_spi_nor_mut().unwrap().memory = vec![0xFF; chip.size_bytes as usize];
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut session = ProgrammerSession::new(Box::new(RecordingProgrammer {
        inner: mock,
        spi_log: Arc::clone(&log),
    }));
    let layout = ImageLayout::for_chip(&chip).unwrap();
    let mut buffers = DualBuffer::new(layout).unwrap();
    // No pre-read: combined skip-blank must not require a read baseline or
    // perform an automatic blank check/RMW.
    let range = ByteRange::new(0, 0x2000); // 32 pages
    buffers
        .write_buffer_mut()
        .write_range(5, &[0x00, 0x22])
        .unwrap();
    buffers
        .write_buffer_mut()
        .write_range(0x1105, &[0x00, 0x2A])
        .unwrap();
    let outcome = session.write_differential_auto(
        &chip,
        range,
        &mut buffers,
        OperationOptions {
            verify: false,
            write_mode: WriteMode::Differential,
            skip_blank: true,
            ..Default::default()
        },
        &mut noop,
    );
    let report = outcome.into_result().unwrap();
    assert_eq!(report.differential_mode, None);
    assert_eq!(report.bytes_read, 0);
    assert_eq!(report.bytes_erased, 0);
    assert_eq!(report.bytes_written, 512);
    assert_eq!(report.skipped_blank_pages, 30);
    assert_eq!(report.skipped_blank_bytes, 30 * 256);
    assert!(raw_erase_commands(&log.lock().unwrap()).is_empty());
    assert_eq!(
        raw_page_programs(&log.lock().unwrap()),
        vec![(0, 256), (0x1100, 256)]
    );
    assert!(report.notes.iter().any(|note| {
        note.starts_with("跳空+差分：") && note.contains("不会自动查空")
    }));
    assert!(
        report
            .notes
            .iter()
            .any(|note| note.starts_with("跳空写入：") && note.contains("跳过 30 个全 FF 页"))
    );

    let mut actual = DualBuffer::new(ImageLayout::for_chip(&chip).unwrap()).unwrap();
    read_all(&mut session, &chip, &mut actual);
    let mut expected = vec![0xFF; chip.size_bytes as usize];
    expected[5] = 0x00;
    expected[6] = 0x22;
    expected[0x1105] = 0x00;
    expected[0x1106] = 0x2A;
    assert_eq!(actual.read_buffer().main(), expected.as_slice());
}

#[test]
fn high_level_skip_blank_with_differential_skips_without_auto_blank_check() {
    let chip = spi_nor_chip(64 * 1024, 4096, false);
    let range = ByteRange::new(0, 0x2000); // 32 pages
    let mut mock = HighLevelMock::new(&chip, ChipFamily::SpiNor, vec![0xEF, 0x40, 0x15])
        .with_partial_erase()
        .with_fast_verify()
        .with_fast_blank_check();
    mock.memory = vec![0xFF; chip.size_bytes as usize];
    let reads = Arc::clone(&mock.read_calls);
    let fast_verify = Arc::clone(&mock.fast_verify_calls);
    let fast_blank = Arc::clone(&mock.fast_blank_check_calls);
    let mut session = ProgrammerSession::new(Box::new(mock));
    let layout = ImageLayout::for_chip(&chip).unwrap();
    let mut buffers = DualBuffer::new(layout).unwrap();
    buffers
        .write_buffer_mut()
        .write_range(0, &[0x12, 0x34])
        .unwrap();
    buffers
        .write_buffer_mut()
        .write_range(0x1105, &[0x00, 0x22])
        .unwrap();

    let outcome = session.write_differential_auto(
        &chip,
        range,
        &mut buffers,
        OperationOptions {
            verify: true,
            fast_verify: true,
            write_mode: WriteMode::Differential,
            skip_blank: true,
            ..Default::default()
        },
        &mut noop,
    );
    let report = outcome.into_result().unwrap();
    assert_eq!(
        fast_blank.load(Ordering::SeqCst),
        0,
        "skip-blank + differential must not blank-check automatically"
    );
    assert_eq!(
        reads.load(Ordering::SeqCst),
        0,
        "direct skip-blank and fast verify must not stream USB reads"
    );
    assert_eq!(fast_verify.load(Ordering::SeqCst), 1);
    assert_eq!(report.differential_mode, None);
    assert_eq!(report.bytes_erased, 0);
    assert_eq!(report.bytes_written, 512);
    assert_eq!(report.skipped_blank_pages, 30);
    assert_eq!(report.skipped_blank_bytes, 30 * 256);
    assert!(report.verified);
    assert_eq!(
        report.verify_crc32,
        Some(omniprog_core::crc32(
            buffers
                .write_buffer()
                .get(range.offset, range.len as usize)
                .unwrap()
        ))
    );
    assert!(report.notes.iter().any(|note| {
        note.starts_with("跳空+差分：") && note.contains("不会自动查空")
    }));
    assert!(
        report
            .notes
            .iter()
            .any(|note| note.starts_with("跳空写入：") && note.contains("跳过 30 个全 FF 页"))
    );

    let expected = {
        let mut expected = vec![0xFF; chip.size_bytes as usize];
        expected[0] = 0x12;
        expected[1] = 0x34;
        expected[0x1105] = 0x00;
        expected[0x1106] = 0x22;
        expected
    };
    let mut actual = DualBuffer::new(ImageLayout::for_chip(&chip).unwrap()).unwrap();
    read_all(&mut session, &chip, &mut actual);
    assert_eq!(actual.read_buffer().main(), expected.as_slice());
}

#[test]
fn skip_blank_full_with_verify_detects_nonblank_skipped_chip() {
    let chip = spi_nor_chip(4096, 4096, false);
    let mut mock = MockProgrammer::for_chip(&chip).unwrap();
    mock.as_spi_nor_mut().unwrap().memory = vec![0xAA; 4096];
    let mut session = ProgrammerSession::new(Box::new(mock));
    let layout = ImageLayout::for_chip(&chip).unwrap();
    let buffers = DualBuffer::new(layout).unwrap();
    let outcome = session.write(
        &chip,
        ByteRange::full(chip.size_bytes),
        &buffers,
        OperationOptions {
            verify: true,
            write_mode: WriteMode::Full,
            skip_blank: true,
            ..Default::default()
        },
        &mut noop,
    );
    assert!(matches!(
        outcome.result,
        Err(Error::VerifyMismatch {
            offset: 0,
            expected: 0xFF,
            actual: 0xAA
        })
    ));
    assert_eq!(outcome.report.bytes_written, 0);
    assert_eq!(outcome.report.bytes_erased, 0);
    assert_eq!(outcome.report.skipped_blank_pages, 16);
    assert!(!outcome.report.verified);
}

#[test]
fn skip_blank_is_rejected_for_non_spi_nor() {
    let chip = i2c_chip(4096, 16);
    let mock = MockProgrammer::for_chip(&chip).unwrap();
    let mut session = ProgrammerSession::new(Box::new(mock));
    let layout = ImageLayout::for_chip(&chip).unwrap();
    let buffers = DualBuffer::new(layout).unwrap();
    let outcome = session.write(
        &chip,
        ByteRange::new(0, 64),
        &buffers,
        OperationOptions {
            verify: false,
            write_mode: WriteMode::Full,
            skip_blank: true,
            ..Default::default()
        },
        &mut noop,
    );
    assert!(matches!(outcome.result, Err(Error::Unsupported(_))));
    assert_eq!(outcome.report.bytes_written, 0);
}

#[test]
fn raw_differential_rmw_erases_only_units_needing_0_to_1_and_restores_outside() {
    let chip = spi_nor_chip(64 * 1024, 4096, false);
    let target = ByteRange::new(0x100, 0x1006); // 0x100..0x1106 spans units 0 and 1
    let mut expected = vec![0xAAu8; chip.size_bytes as usize];
    expected[0x100] = 0xFF; // 0 -> 1 in unit 0 forces erase
    expected[0x1005] = 0x00; // 1 -> 0 in unit 1 needs no erase

    for (pre_read, expected_mode) in [
        (
            Some(ByteRange::full(chip.size_bytes)),
            DifferentialMode::FullRange,
        ),
        (Some(target), DifferentialMode::FullRange),
        (None, DifferentialMode::Realtime),
    ] {
        let mut mock = MockProgrammer::for_chip(&chip).unwrap();
        mock.as_spi_nor_mut().unwrap().memory = vec![0xAA; chip.size_bytes as usize];
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut session = ProgrammerSession::new(Box::new(RecordingProgrammer {
            inner: mock,
            spi_log: Arc::clone(&log),
        }));
        let layout = ImageLayout::for_chip(&chip).unwrap();
        let mut buffers = DualBuffer::new(layout).unwrap();
        if let Some(read_range) = pre_read {
            session
                .read(&chip, read_range, &mut buffers, &mut noop)
                .into_result()
                .unwrap();
        }
        buffers
            .write_buffer_mut()
            .write_range(0x100, &[0xFF])
            .unwrap();
        buffers
            .write_buffer_mut()
            .write_range(0x1005, &[0x00])
            .unwrap();

        let outcome = session.write_differential_auto(
            &chip,
            target,
            &mut buffers,
            OperationOptions {
                verify: true,
                fast_verify: false,
                ..Default::default()
            },
            &mut noop,
        );
        let report = outcome.into_result().unwrap();
        assert_eq!(report.differential_mode, Some(expected_mode));
        assert!(report.verified);
        assert_eq!(report.bytes_erased, 4096);
        assert_eq!(
            raw_erase_commands(&log.lock().unwrap()),
            vec![(0x20, Some(0))],
            "only the unit that needs 0->1 must be erased"
        );

        let mut actual = DualBuffer::new(ImageLayout::for_chip(&chip).unwrap()).unwrap();
        read_all(&mut session, &chip, &mut actual);
        assert_eq!(
            actual.read_buffer().main(),
            expected.as_slice(),
            "RMW must restore bytes outside the target range inside erased units"
        );
    }
}

#[test]
fn pm25lq512b_whole_chip_erase_uses_chip_erase_and_upper_half_uses_32k_block() {
    let db = ChipDatabase::bundled().unwrap();
    let chip = db
        .by_jedec([0x7F, 0x9D, 0x20])
        .into_iter()
        .find(|c| c.family == ChipFamily::SpiNor && c.name.eq_ignore_ascii_case("Pm25LQ512B"))
        .cloned()
        .expect("Pm25LQ512B in bundled database");
    assert_eq!(chip.size_bytes, 65536);

    // Whole-chip erase must take the dedicated chip-erase path (like
    // NeoProgrammer) rather than a single 0xD8 block command.
    let mut mock = MockProgrammer::for_chip(&chip).unwrap();
    mock.fill_pattern();
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut session = ProgrammerSession::new(Box::new(RecordingProgrammer {
        inner: mock,
        spi_log: Arc::clone(&log),
    }));
    let outcome = session.erase(
        &chip,
        ByteRange::full(chip.size_bytes),
        OperationOptions::default(),
        &mut noop,
    );
    let report = outcome.into_result().unwrap();
    assert_eq!(report.bytes_erased, chip.size_bytes);
    let commands = raw_erase_commands(&log.lock().unwrap());
    assert!(
        commands.contains(&(0xC7, None)),
        "whole-chip erase must issue 0xC7: {commands:?}"
    );
    assert!(
        !commands
            .iter()
            .any(|(opcode, _)| matches!(opcode, 0x20 | 0x52 | 0xD8)),
        "whole-chip erase must not fall back to block erase: {commands:?}"
    );
    let mut after = DualBuffer::new(ImageLayout::for_chip(&chip).unwrap()).unwrap();
    read_all(&mut session, &chip, &mut after);
    assert!(after.read_buffer().main().iter().all(|b| *b == 0xFF));

    // Partial erase of the upper 32 KiB must send 0xD8 at 0x8000 and leave
    // the lower 32 KiB intact.
    let mut mock = MockProgrammer::for_chip(&chip).unwrap();
    mock.fill_pattern();
    let lower_before = mock.as_spi_nor().unwrap().memory[..0x8000].to_vec();
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut session = ProgrammerSession::new(Box::new(RecordingProgrammer {
        inner: mock,
        spi_log: Arc::clone(&log),
    }));
    let upper = ByteRange::new(0x8000, 0x8000);
    session
        .erase(&chip, upper, OperationOptions::default(), &mut noop)
        .into_result()
        .unwrap();
    assert_eq!(
        raw_erase_commands(&log.lock().unwrap()),
        vec![(0xD8, Some(0x8000))]
    );
    let mut after = DualBuffer::new(ImageLayout::for_chip(&chip).unwrap()).unwrap();
    read_all(&mut session, &chip, &mut after);
    assert_eq!(
        &after.read_buffer().main()[..0x8000],
        lower_before.as_slice()
    );
    assert!(
        after.read_buffer().main()[0x8000..]
            .iter()
            .all(|b| *b == 0xFF)
    );
}

#[test]
fn whole_chip_erase_falls_back_to_blocks_when_chip_erase_is_ignored() {
    let chip = spi_nor_chip(64 * 1024, 32768, false);
    let mut mock = MockProgrammer::for_chip(&chip).unwrap();
    mock.fill_pattern();
    mock.as_spi_nor_mut().unwrap().ignore_chip_erase = true;
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut session = ProgrammerSession::new(Box::new(RecordingProgrammer {
        inner: mock,
        spi_log: Arc::clone(&log),
    }));
    session
        .erase(
            &chip,
            ByteRange::full(chip.size_bytes),
            OperationOptions::default(),
            &mut noop,
        )
        .into_result()
        .unwrap();
    let commands = raw_erase_commands(&log.lock().unwrap());
    assert!(commands.contains(&(0x62, None)), "{commands:?}");
    assert!(commands.contains(&(0x60, None)), "{commands:?}");
    assert!(commands.contains(&(0xC7, None)), "{commands:?}");
    assert!(
        commands.contains(&(0x52, Some(0))) && commands.contains(&(0x52, Some(0x8000))),
        "ignored chip erase must fall back to block erase: {commands:?}"
    );
    let mut after = DualBuffer::new(ImageLayout::for_chip(&chip).unwrap()).unwrap();
    read_all(&mut session, &chip, &mut after);
    assert!(after.read_buffer().main().iter().all(|b| *b == 0xFF));
}

#[test]
fn public_overlay_selects_chip_specific_block_erase_opcode() {
    let db = ChipDatabase::bundled().unwrap();
    let chip = db
        .search("A25L032", Some(ChipFamily::SpiNor))
        .into_iter()
        .find(|c| c.jedec_id == Some([0x37, 0x30, 0x16]) && c.size_bytes == 4 * 1024 * 1024)
        .cloned()
        .expect("AMIC A25L032 in public overlay");
    let mut mock = MockProgrammer::for_chip(&chip).unwrap();
    mock.fill_pattern();
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut session = ProgrammerSession::new(Box::new(RecordingProgrammer {
        inner: mock,
        spi_log: Arc::clone(&log),
    }));
    let target = ByteRange::new(0x10000, 0x10000);
    session
        .erase(&chip, target, OperationOptions::default(), &mut noop)
        .into_result()
        .unwrap();
    assert_eq!(
        raw_erase_commands(&log.lock().unwrap()),
        vec![(0x52, Some(0x10000))],
        "A25L032 uses 0x52 for 64 KiB block erase, not 0xD8"
    );
}

#[test]
fn graded_boot_block_layout_erases_exact_small_block() {
    let db = ChipDatabase::bundled().unwrap();
    let chip = db
        .search("EN25B10T", Some(ChipFamily::SpiNor))
        .into_iter()
        .find(|c| c.jedec_id == Some([0x1C, 0x20, 0x11]) && c.size_bytes == 131072)
        .cloned()
        .expect("EON EN25B10T in public overlay");
    let mut mock = MockProgrammer::for_chip(&chip).unwrap();
    mock.fill_pattern();
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut session = ProgrammerSession::new(Box::new(RecordingProgrammer {
        inner: mock,
        spi_log: Arc::clone(&log),
    }));
    let target = ByteRange::new(0x1F000, 0x1000);
    session
        .erase(&chip, target, OperationOptions::default(), &mut noop)
        .into_result()
        .unwrap();
    assert_eq!(
        raw_erase_commands(&log.lock().unwrap()),
        vec![(0xD8, Some(0x1F000))],
        "graded layout must erase the exact last 4 KiB boot block"
    );
    let mut after = DualBuffer::new(ImageLayout::for_chip(&chip).unwrap()).unwrap();
    read_all(&mut session, &chip, &mut after);
    let data = after.read_buffer().main();
    assert!(data[0x1F000..].iter().all(|b| *b == 0xFF));
    assert!(
        data[..0x1F000].iter().any(|b| *b != 0xFF),
        "erasing one boot block must not wipe the rest of the chip"
    );
}

#[test]
fn pm25lq512b_pattern_fill_ff_whole_chip_uses_chip_erase_and_verifies() {
    let db = ChipDatabase::bundled().unwrap();
    let chip = db
        .by_jedec([0x7F, 0x9D, 0x20])
        .into_iter()
        .find(|c| c.family == ChipFamily::SpiNor && c.name.eq_ignore_ascii_case("Pm25LQ512B"))
        .cloned()
        .expect("Pm25LQ512B in bundled database");
    let mut mock = MockProgrammer::for_chip(&chip).unwrap();
    mock.fill_pattern();
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut session = ProgrammerSession::new(Box::new(RecordingProgrammer {
        inner: mock,
        spi_log: Arc::clone(&log),
    }));
    let outcome = session.pattern_fill(
        &chip,
        ByteRange::full(chip.size_bytes),
        &[0xFF],
        OperationOptions {
            verify: true,
            ..Default::default()
        },
        &mut noop,
    );
    let report = outcome.into_result().unwrap();
    assert!(report.verified);
    assert_eq!(
        raw_erase_commands(&log.lock().unwrap()),
        vec![(0xD8, Some(0)), (0xD8, Some(0x8000))],
        "32 KiB erase units must be erased individually at 0 and 0x8000"
    );
    let mut after = DualBuffer::new(ImageLayout::for_chip(&chip).unwrap()).unwrap();
    read_all(&mut session, &chip, &mut after);
    assert!(after.read_buffer().main().iter().all(|b| *b == 0xFF));
}

#[test]
fn differential_write_i2c_only_touches_changed_pages() {
    let chip = i2c_chip(64 * 1024, 64);
    let mut mock = MockProgrammer::for_chip(&chip).unwrap();
    mock.fill_pattern();
    let mut session = ProgrammerSession::new(Box::new(mock));
    let layout = ImageLayout::for_chip(&chip).unwrap();
    let mut buffers = DualBuffer::new(layout).unwrap();
    read_all(&mut session, &chip, &mut buffers);
    buffers.copy_read_to_write();

    let a = ByteRange::new(0x1000 + 5, 3);
    let b = ByteRange::new(0xE000 + 17, 1);
    let old_a = buffers
        .write_buffer()
        .get(a.offset, a.len as usize)
        .unwrap()
        .iter()
        .map(|byte| byte ^ 0x01)
        .collect::<Vec<_>>();
    let old_b = buffers
        .write_buffer()
        .get(b.offset, b.len as usize)
        .unwrap()
        .iter()
        .map(|byte| byte ^ 0x01)
        .collect::<Vec<_>>();
    buffers
        .write_buffer_mut()
        .write_range(a.offset, &old_a)
        .unwrap();
    buffers
        .write_buffer_mut()
        .write_range(b.offset, &old_b)
        .unwrap();

    let options = OperationOptions {
        write_mode: WriteMode::Differential,
        ..Default::default()
    };
    let outcome = session.write(
        &chip,
        ByteRange::full(chip.size_bytes),
        &buffers,
        options,
        &mut noop,
    );
    let report = outcome.into_result().unwrap();
    assert!(report.verified);
    assert_eq!(
        report.bytes_written,
        a.len + b.len,
        "only the changed byte runs are written"
    );
    assert!(
        report.bytes_read < 4096,
        "differential write must only read the changed pages: {}",
        report.bytes_read
    );

    let mut actual = DualBuffer::new(layout).unwrap();
    read_all(&mut session, &chip, &mut actual);
    assert_eq!(actual.read_buffer().main(), buffers.write_buffer().main());
}

#[test]
fn differential_write_microwire_touches_only_changed_words() {
    let chip = microwire_chip(2048, 16, 10);
    let mut mock = MockProgrammer::for_chip(&chip).unwrap();
    mock.fill_pattern();
    let mut session = ProgrammerSession::new(Box::new(mock));
    let layout = ImageLayout::for_chip(&chip).unwrap();
    let mut buffers = DualBuffer::new(layout).unwrap();
    read_all(&mut session, &chip, &mut buffers);
    buffers.copy_read_to_write();

    for offset in [0x101u64, 0x201u64] {
        let old = buffers.write_buffer().get(offset, 1).unwrap()[0];
        buffers
            .write_buffer_mut()
            .write_range(offset, &[old ^ 0x01])
            .unwrap();
    }
    let options = OperationOptions {
        write_mode: WriteMode::Differential,
        ..Default::default()
    };
    let outcome = session.write(
        &chip,
        ByteRange::full(chip.size_bytes),
        &buffers,
        options,
        &mut noop,
    );
    let report = outcome.into_result().unwrap();
    assert!(report.verified);
    assert_eq!(
        report.bytes_written, 4,
        "two changed 16-bit words must be written"
    );
    assert!(
        report.bytes_read < 64,
        "differential write must only read the changed words: {}",
        report.bytes_read
    );

    let mut actual = DualBuffer::new(layout).unwrap();
    read_all(&mut session, &chip, &mut actual);
    assert_eq!(actual.read_buffer().main(), buffers.write_buffer().main());
}

#[test]
fn realtime_page_by_page_differential_preserves_preloaded_target() {
    let chip = spi_nor_chip(64 * 1024, 4096, false);
    let mut mock = MockProgrammer::for_chip(&chip).unwrap();
    mock.as_spi_nor_mut().unwrap().memory = vec![0xAA; 64 * 1024];
    let mut session = ProgrammerSession::new(Box::new(mock));
    let layout = ImageLayout::for_chip(&chip).unwrap();
    let mut buffers = DualBuffer::new(layout).unwrap();

    // Target image is loaded into the write buffer before any chip read.
    let page = 256u64;
    let patch_a = 0x1000u64 + 5;
    let patch_b = 0x9000u64 + 17;
    buffers
        .write_buffer_mut()
        .write_range(patch_a, &[0x00, 0x22, 0x0A])
        .unwrap();
    buffers
        .write_buffer_mut()
        .write_range(patch_b, &[0x00, 0x2A])
        .unwrap();

    let options = OperationOptions {
        write_mode: WriteMode::Differential,
        ..Default::default()
    };
    let mut changed_pages = 0usize;
    let mut write_read_total = 0u64;
    for page_index in 0..(chip.size_bytes / page) {
        let chunk = ByteRange::new(page_index * page, page);
        session
            .read(&chip, chunk, &mut buffers, &mut noop)
            .into_result()
            .unwrap();
        // The app's read sync fills only untouched bytes, so target patches survive.
        let synced = buffers.sync_read_to_write_unedited_range(chunk).unwrap();
        if chunk.offset == 0x1000 {
            assert_eq!(
                buffers.write_buffer().get(patch_a, 3).unwrap(),
                &[0x00, 0x22, 0x0A]
            );
        }
        if chunk.offset == 0x9000 {
            assert_eq!(
                buffers.write_buffer().get(patch_b, 2).unwrap(),
                &[0x00, 0x2A]
            );
        }
        let diff = buffers.diff(chunk).unwrap();
        let outcome = session.write(&chip, chunk, &buffers, options, &mut noop);
        let report = outcome.into_result().unwrap();
        write_read_total += report.bytes_read;
        let mutated = report.bytes_written > 0 || report.bytes_erased > 0 || report.partial;
        if diff.is_empty() {
            assert_eq!(synced, vec![chunk]);
            assert_eq!(report.bytes_written, 0);
            assert_eq!(report.bytes_erased, 0);
            assert!(!mutated);
        } else {
            changed_pages += 1;
            assert!(report.verified);
            assert!(mutated);
            buffers.invalidate_read(chunk);
        }
    }
    assert_eq!(changed_pages, 2);
    assert!(
        write_read_total < chip.size_bytes,
        "differential writes should not read the whole chip: {write_read_total}"
    );

    let mut actual = DualBuffer::new(layout).unwrap();
    read_all(&mut session, &chip, &mut actual);
    assert_eq!(actual.read_buffer().main(), buffers.write_buffer().main());
    assert_eq!(
        actual.read_buffer().get(patch_a, 3).unwrap(),
        &[0x00, 0x22, 0x0A]
    );
    assert_eq!(actual.read_buffer().get(patch_b, 2).unwrap(), &[0x00, 0x2A]);
}

#[test]
fn differential_segments_follow_erase_units_and_blocks() {
    let nor = spi_nor_chip(64 * 1024, 4096, false);
    let segments = differential_segments(&nor, ByteRange::new(0x800, 0x3000)).unwrap();
    assert_eq!(
        segments,
        vec![
            ByteRange::new(0x800, 0x800),
            ByteRange::new(0x1000, 0x1000),
            ByteRange::new(0x2000, 0x1000),
            ByteRange::new(0x3000, 0x800),
        ]
    );

    let nand = spi_nand_chip(4, 4);
    let block = 2048 * 4;
    let segments = differential_segments(&nand, ByteRange::new(100, block * 2)).unwrap();
    assert_eq!(
        segments,
        vec![
            ByteRange::new(100, block - 100),
            ByteRange::new(block, block),
            ByteRange::new(block * 2, 100),
        ]
    );

    let eeprom = i2c_chip(64 * 1024, 64);
    let range = ByteRange::new(0x123, 0x456);
    assert_eq!(differential_segments(&eeprom, range).unwrap(), vec![range]);
}

#[test]
fn realtime_differential_write_segments_by_erase_unit() {
    let chip = spi_nor_chip(64 * 1024, 4096, false);
    let mut mock = MockProgrammer::for_chip(&chip).unwrap();
    mock.as_spi_nor_mut().unwrap().memory = vec![0xAA; 64 * 1024];
    let mut session = ProgrammerSession::new(Box::new(mock));
    let layout = ImageLayout::for_chip(&chip).unwrap();
    let mut buffers = DualBuffer::new(layout).unwrap();
    let patch_a = 0x1000u64 + 5;
    let patch_b = 0x9000u64 + 17;
    buffers
        .write_buffer_mut()
        .write_range(patch_a, &[0x00, 0x22, 0x0A])
        .unwrap();
    buffers
        .write_buffer_mut()
        .write_range(patch_b, &[0x00, 0x2A])
        .unwrap();
    let options = OperationOptions {
        write_mode: WriteMode::Differential,
        ..Default::default()
    };
    let outcome = session.write_differential_realtime(
        &chip,
        ByteRange::full(chip.size_bytes),
        &mut buffers,
        options,
        &mut noop,
    );
    let report = outcome.into_result().unwrap();
    assert!(report.verified);
    assert_eq!(report.bytes_erased, 0, "write must not erase first");
    let realtime_note = report
        .notes
        .iter()
        .find(|note| note.contains("实时差分"))
        .expect("realtime summary note");
    assert!(realtime_note.contains("16 段"), "{realtime_note}");
    assert!(realtime_note.contains("2 段有差异"), "{realtime_note}");
    assert!(realtime_note.contains("14 段一致跳过"), "{realtime_note}");

    assert!(buffers.read_buffer().covers(ByteRange::new(0x2000, 0x1000)));
    assert!(!buffers.read_buffer().covers(ByteRange::new(0x1000, 0x1000)));
    assert!(buffers.read_buffer().covers(ByteRange::new(0x8000, 0x1000)));
    assert!(!buffers.read_buffer().covers(ByteRange::new(0x9000, 0x1000)));

    let mut actual = DualBuffer::new(ImageLayout::for_chip(&chip).unwrap()).unwrap();
    read_all(&mut session, &chip, &mut actual);
    assert_eq!(actual.read_buffer().main(), buffers.write_buffer().main());
    assert_eq!(
        actual.read_buffer().get(patch_a, 3).unwrap(),
        &[0x00, 0x22, 0x0A]
    );
    assert_eq!(actual.read_buffer().get(patch_b, 2).unwrap(), &[0x00, 0x2A]);
}

#[test]
fn realtime_differential_progress_keeps_local_done_total_and_global_offset() {
    let chip = spi_nor_chip(64 * 1024, 4096, false);
    let mut mock = MockProgrammer::for_chip(&chip).unwrap();
    mock.as_spi_nor_mut().unwrap().memory = vec![0xAA; 64 * 1024];
    let mut session = ProgrammerSession::new(Box::new(mock));
    let layout = ImageLayout::for_chip(&chip).unwrap();
    let mut buffers = DualBuffer::new(layout).unwrap();
    buffers
        .write_buffer_mut()
        .write_range(0x1000 + 5, &[0x55, 0x22, 0x0A])
        .unwrap();
    let options = OperationOptions {
        verify: false,
        write_mode: WriteMode::Differential,
        ..Default::default()
    };
    let mut events = Vec::new();
    let outcome = session.write_differential_realtime(
        &chip,
        ByteRange::full(chip.size_bytes),
        &mut buffers,
        options,
        &mut |event| events.push(event),
    );
    outcome.into_result().unwrap();

    assert!(
        events.iter().any(|p| p.phase == Phase::Reading
            && p.total == 4096
            && p.done <= p.total
            && p.offset
                .is_some_and(|offset| (0x1000..=0x2000).contains(&offset))),
        "segment read progress should keep local done/total while offset maps the whole chip: {:?}",
        events
    );
    assert!(
        events
            .iter()
            .any(|p| matches!(p.phase, Phase::Erasing | Phase::Programming)
                && p.total > 0
                && p.total <= 4096),
        "RMW erase/program progress should stay local to the segment work: {:?}",
        events
    );
    assert!(
        events.iter().all(|p| p.total != chip.size_bytes),
        "small-bar done/total must not be replaced by overall chip length: {:?}",
        events
    );
}

#[test]
fn auto_differential_reuses_covered_baseline_for_partial_patch() {
    let chip = spi_nor_chip(64 * 1024, 4096, false);
    let mut mock = MockProgrammer::for_chip(&chip).unwrap();
    mock.as_spi_nor_mut().unwrap().memory = vec![0xAA; 64 * 1024];
    let mut session = ProgrammerSession::new(Box::new(mock));
    let layout = ImageLayout::for_chip(&chip).unwrap();
    let mut buffers = DualBuffer::new(layout).unwrap();
    let range = ByteRange::full(chip.size_bytes);

    // Full chip read establishes the baseline; manual read does not copy it
    // into the write buffer, which still starts as all 0xFF.
    read_all(&mut session, &chip, &mut buffers);
    let patch = ByteRange::new(0x1005, 3);
    buffers
        .write_buffer_mut()
        .write_range(patch.offset, &[0x00, 0x22, 0x0A])
        .unwrap();

    assert_eq!(
        DifferentialMode::select(&buffers, range),
        DifferentialMode::FullRange
    );
    let pending = buffers.diff_pending(range).unwrap();
    assert_eq!(pending.changed, vec![patch]);
    assert_eq!(pending.changed_bytes, patch.len);

    let outcome = session.write_differential_auto(
        &chip,
        range,
        &mut buffers,
        OperationOptions::default(),
        &mut noop,
    );
    let report = outcome.into_result().unwrap();
    assert_eq!(report.differential_mode, Some(DifferentialMode::FullRange));
    assert!(report.verified);
    assert_eq!(report.bytes_erased, 0);
    assert!(
        report.bytes_read < chip.size_bytes,
        "full differential must only read affected RMW/verify units: {}",
        report.bytes_read
    );
    assert_eq!(
        buffers
            .write_buffer()
            .get(patch.offset, patch.len as usize)
            .unwrap(),
        &[0x00, 0x22, 0x0A]
    );
    assert!(
        buffers
            .write_buffer()
            .main()
            .iter()
            .enumerate()
            .all(|(index, byte)| {
                let offset = index as u64;
                if patch.contains(offset) {
                    true
                } else {
                    *byte == 0xAA
                }
            }),
        "untouched write bytes must adopt the chip-read baseline"
    );

    let mut actual = DualBuffer::new(layout).unwrap();
    read_all(&mut session, &chip, &mut actual);
    assert_eq!(actual.read_buffer().main(), buffers.write_buffer().main());
}

#[test]
fn auto_differential_selects_realtime_without_read_coverage() {
    let chip = spi_nor_chip(64 * 1024, 4096, false);
    let mut mock = MockProgrammer::for_chip(&chip).unwrap();
    mock.as_spi_nor_mut().unwrap().memory = vec![0xAA; 64 * 1024];
    let mut session = ProgrammerSession::new(Box::new(mock));
    let layout = ImageLayout::for_chip(&chip).unwrap();
    let mut buffers = DualBuffer::new(layout).unwrap();
    let range = ByteRange::full(chip.size_bytes);
    let patch_a = 0x1000u64 + 5;
    let patch_b = 0x9000u64 + 17;
    buffers
        .write_buffer_mut()
        .write_range(patch_a, &[0x00, 0x22])
        .unwrap();
    buffers
        .write_buffer_mut()
        .write_range(patch_b, &[0x22, 0x0A])
        .unwrap();

    assert_eq!(
        DifferentialMode::select(&buffers, range),
        DifferentialMode::Realtime
    );
    let outcome = session.write_differential_auto(
        &chip,
        range,
        &mut buffers,
        OperationOptions::default(),
        &mut noop,
    );
    let report = outcome.into_result().unwrap();
    assert_eq!(report.differential_mode, Some(DifferentialMode::Realtime));
    assert!(report.verified);
    assert_eq!(report.bytes_erased, 0);
    assert!(
        report
            .notes
            .iter()
            .any(|note| note.contains("实时差分") && note.contains("16 段"))
    );
    assert!(buffers.read_buffer().covers(ByteRange::new(0x2000, 0x1000)));
    assert!(!buffers.read_buffer().covers(ByteRange::new(0x1000, 0x1000)));
    assert!(buffers.read_buffer().covers(ByteRange::new(0x8000, 0x1000)));
    assert!(!buffers.read_buffer().covers(ByteRange::new(0x9000, 0x1000)));

    let mut actual = DualBuffer::new(layout).unwrap();
    read_all(&mut session, &chip, &mut actual);
    assert_eq!(actual.read_buffer().main(), buffers.write_buffer().main());
    assert_eq!(actual.read_buffer().get(patch_a, 2).unwrap(), &[0x00, 0x22]);
    assert_eq!(actual.read_buffer().get(patch_b, 2).unwrap(), &[0x22, 0x0A]);
}

#[test]
fn differential_write_nand_only_rewrites_changed_blocks() {
    let chip = spi_nand_chip(4, 4);
    let mut mock = MockProgrammer::for_chip(&chip).unwrap();
    mock.fill_pattern();
    let mut session = ProgrammerSession::new(Box::new(mock));
    let layout = ImageLayout::for_chip(&chip).unwrap();
    let mut buffers = DualBuffer::new(layout).unwrap();
    read_all(&mut session, &chip, &mut buffers);
    buffers.copy_read_to_write();

    let block_size = 2048 * 4;
    let target = block_size + 100;
    let old = buffers.write_buffer().get(target, 1).unwrap()[0];
    buffers
        .write_buffer_mut()
        .write_range(target, &[old ^ 0x01])
        .unwrap();
    let options = OperationOptions {
        write_mode: WriteMode::Differential,
        ..Default::default()
    };
    let outcome = session.write(
        &chip,
        ByteRange::full(chip.size_bytes),
        &buffers,
        options,
        &mut noop,
    );
    let report = outcome.into_result().unwrap();
    assert!(report.verified);
    assert_eq!(report.bytes_erased, 0, "write must not erase first");
    assert!(
        report.bytes_read < chip.size_bytes - block_size,
        "differential write must not read all NAND blocks: {}",
        report.bytes_read
    );

    let mut actual = DualBuffer::new(layout).unwrap();
    read_all(&mut session, &chip, &mut actual);
    assert_eq!(actual.read_buffer().main(), buffers.write_buffer().main());
}

/// Minimal high-level programmer (XTW-5 style) that executes operations on
/// an in-memory chip without exposing raw bus transactions.
struct HighLevelMock {
    info: ProgrammerInfo,
    family: ChipFamily,
    id: Vec<u8>,
    memory: Vec<u8>,
    partial_erase: bool,
    fast_verify_supported: bool,
    fast_blank_check_supported: bool,
    fast_pattern_check_supported: bool,
    read_calls: Arc<AtomicUsize>,
    fast_verify_calls: Arc<AtomicUsize>,
    fast_blank_check_calls: Arc<AtomicUsize>,
    fast_pattern_check_calls: Arc<AtomicUsize>,
    channel_enabled: bool,
    channel_setting: SpiChannelSetting,
    channel_active: usize,
    channel_memories: Option<[Vec<u8>; 2]>,
}

impl HighLevelMock {
    fn new(chip: &ChipSpec, family: ChipFamily, id: Vec<u8>) -> Self {
        Self {
            info: ProgrammerInfo {
                id: "high-level-mock".into(),
                name: "High-level Mock".into(),
                detail: "in-memory".into(),
                capabilities: ProgrammerCapabilities {
                    spi: false,
                    i2c: false,
                    microwire: false,
                    max_spi_hz: 0,
                    i2c_ack_polling: false,
                },
            },
            family,
            id,
            memory: vec![0xAA; chip.size_bytes as usize],
            partial_erase: false,
            fast_verify_supported: false,
            fast_blank_check_supported: false,
            fast_pattern_check_supported: false,
            read_calls: Arc::new(AtomicUsize::new(0)),
            fast_verify_calls: Arc::new(AtomicUsize::new(0)),
            fast_blank_check_calls: Arc::new(AtomicUsize::new(0)),
            fast_pattern_check_calls: Arc::new(AtomicUsize::new(0)),
            channel_enabled: false,
            channel_setting: SpiChannelSetting::Auto,
            channel_active: 0,
            channel_memories: None,
        }
    }

    fn with_channels(mut self, first: Vec<u8>, second: Vec<u8>) -> Self {
        self.channel_enabled = true;
        self.channel_setting = SpiChannelSetting::Auto;
        self.channel_active = 0;
        self.channel_memories = Some([first, second]);
        self
    }

    fn active_memory(&self) -> &Vec<u8> {
        match &self.channel_memories {
            Some(memories) => &memories[self.channel_active],
            None => &self.memory,
        }
    }

    fn active_memory_mut(&mut self) -> &mut Vec<u8> {
        match &mut self.channel_memories {
            Some(memories) => &mut memories[self.channel_active],
            None => &mut self.memory,
        }
    }

    fn with_partial_erase(mut self) -> Self {
        self.partial_erase = true;
        self
    }

    fn with_fast_verify(mut self) -> Self {
        self.fast_verify_supported = true;
        self
    }

    fn with_fast_blank_check(mut self) -> Self {
        self.fast_blank_check_supported = true;
        self
    }

    fn with_fast_pattern_check(mut self) -> Self {
        self.fast_pattern_check_supported = true;
        self
    }
}

impl Programmer for HighLevelMock {
    fn info(&self) -> &ProgrammerInfo {
        &self.info
    }

    fn supports_memory_ops(&self) -> bool {
        true
    }

    fn supports_partial_erase(&self, chip: &ChipSpec) -> bool {
        self.partial_erase && matches!(chip.geometry, omniprog_core::ChipGeometry::SpiNor { .. })
    }

    fn supports_spi_channel_selection(&self) -> bool {
        self.channel_enabled
    }

    fn spi_channel_state(&self) -> Option<SpiChannelState> {
        self.channel_enabled.then_some(SpiChannelState {
            setting: self.channel_setting,
            active: self.channel_active as u8,
            available: [true, true],
            boost_capable: self.channel_active == 0,
        })
    }

    fn set_spi_channel(&mut self, setting: SpiChannelSetting) -> Result<(), Error> {
        if !self.channel_enabled {
            return Err(Error::Unsupported(
                "high-level mock has no SPI channel selection".into(),
            ));
        }
        match setting {
            SpiChannelSetting::Auto => self.channel_active = 0,
            SpiChannelSetting::Fixed(channel) if channel <= 1 => {
                self.channel_active = usize::from(channel);
            }
            SpiChannelSetting::Fixed(channel) => {
                return Err(Error::InvalidArgument(format!(
                    "invalid high-level mock channel {channel}"
                )));
            }
        }
        self.channel_setting = setting;
        Ok(())
    }

    fn supports_fast_verify(&self) -> bool {
        self.fast_verify_supported
    }

    fn supports_fast_verify_chip(&self, _chip: &ChipSpec) -> bool {
        self.fast_verify_supported
    }

    fn verify_memory_crc32(
        &mut self,
        _chip: &ChipSpec,
        range: ByteRange,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<u32, Error> {
        cancel.check()?;
        self.fast_verify_calls.fetch_add(1, Ordering::SeqCst);
        let start = range.offset as usize;
        let end = start + range.len as usize;
        let data = self.active_memory().get(start..end).ok_or_else(|| {
            Error::InvalidArgument("high-level mock fast verify out of range".into())
        })?;
        progress(Progress::new(Phase::Verifying, range.len, range.len));
        Ok(omniprog_core::crc32(data))
    }

    fn supports_fast_blank_check(&self) -> bool {
        self.fast_blank_check_supported
    }

    fn supports_fast_blank_check_chip(&self, _chip: &ChipSpec) -> bool {
        self.fast_blank_check_supported
    }

    fn blank_check_memory(
        &mut self,
        _chip: &ChipSpec,
        range: ByteRange,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<FastBlankCheckResult, Error> {
        cancel.check()?;
        self.fast_blank_check_calls.fetch_add(1, Ordering::SeqCst);
        let start = range.offset as usize;
        let end = start + range.len as usize;
        let data = self.active_memory().get(start..end).ok_or_else(|| {
            Error::InvalidArgument("high-level mock fast blank check out of range".into())
        })?;
        if let Some(index) = data.iter().position(|&byte| byte != 0xFF) {
            progress(Progress::new(
                Phase::BlankChecking,
                index as u64 + 1,
                range.len,
            ));
            return Ok(FastBlankCheckResult {
                blank: false,
                first_non_ff: Some(range.offset + index as u64),
            });
        }
        progress(Progress::new(Phase::BlankChecking, range.len, range.len));
        Ok(FastBlankCheckResult {
            blank: true,
            first_non_ff: None,
        })
    }

    fn supports_fast_pattern_check(&self) -> bool {
        self.fast_pattern_check_supported
    }

    fn supports_fast_pattern_check_chip(&self, _chip: &ChipSpec) -> bool {
        self.fast_pattern_check_supported
    }

    fn check_memory_pattern(
        &mut self,
        _chip: &ChipSpec,
        range: ByteRange,
        pattern: MemoryPattern,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<MemoryPatternCheckResult, Error> {
        cancel.check()?;
        self.fast_pattern_check_calls.fetch_add(1, Ordering::SeqCst);
        let start = range.offset as usize;
        let end = start + range.len as usize;
        let data = self.active_memory().get(start..end).ok_or_else(|| {
            Error::InvalidArgument("high-level mock fast pattern check out of range".into())
        })?;
        if let Some(index) = data
            .iter()
            .enumerate()
            .position(|(index, &byte)| byte != pattern.byte_at(index as u64))
        {
            progress(Progress::new(
                Phase::BlankChecking,
                index as u64 + 1,
                range.len,
            ));
            return Ok(MemoryPatternCheckResult {
                matched: false,
                first_mismatch: Some(range.offset + index as u64),
            });
        }
        progress(Progress::new(Phase::BlankChecking, range.len, range.len));
        Ok(MemoryPatternCheckResult {
            matched: true,
            first_mismatch: None,
        })
    }

    fn detect_memory(&mut self) -> Result<MemoryDetection, Error> {
        Ok(MemoryDetection {
            family: self.family,
            id: Some(self.id.clone()),
            notes: Vec::new(),
        })
    }

    fn read_memory(
        &mut self,
        _chip: &ChipSpec,
        range: ByteRange,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<Vec<u8>, Error> {
        cancel.check()?;
        self.read_calls.fetch_add(1, Ordering::SeqCst);
        let start = range.offset as usize;
        let end = start + range.len as usize;
        let data = self
            .active_memory()
            .get(start..end)
            .ok_or_else(|| Error::InvalidArgument("high-level mock read out of range".into()))?
            .to_vec();
        progress(Progress::new(Phase::Reading, range.len, range.len));
        Ok(data)
    }

    fn write_memory(
        &mut self,
        chip: &ChipSpec,
        range: ByteRange,
        data: &[u8],
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<(), Error> {
        cancel.check()?;
        if data.len() as u64 != range.len {
            return Err(Error::InvalidArgument(
                "high-level mock write length mismatch".into(),
            ));
        }
        let start = range.offset as usize;
        let end = start + data.len();
        let memory = self.active_memory_mut();
        if end > memory.len() {
            return Err(Error::InvalidArgument(
                "high-level mock write out of range".into(),
            ));
        }
        for (index, byte) in data.iter().enumerate() {
            if chip.family == ChipFamily::SpiNor {
                memory[start + index] &= *byte;
            } else {
                memory[start + index] = *byte;
            }
        }
        progress(Progress::new(Phase::Programming, range.len, range.len));
        Ok(())
    }

    fn erase_memory(
        &mut self,
        chip: &ChipSpec,
        range: ByteRange,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<(), Error> {
        cancel.check()?;
        if range.offset == 0 && range.len == chip.size_bytes {
            self.active_memory_mut().fill(0xFF);
            progress(Progress::new(
                Phase::Erasing,
                chip.size_bytes,
                chip.size_bytes,
            ));
            return Ok(());
        }
        if !self.partial_erase {
            return Err(Error::Unsupported(
                "high-level mock supports whole-chip erase only".into(),
            ));
        }
        let Some(erase_map) = chip.erase_map() else {
            return Err(Error::Unsupported(
                "high-level mock partial erase requires SPI NOR".into(),
            ));
        };
        let units = erase_map.units_intersecting(range);
        let total: u64 = units.iter().map(|unit| unit.len).sum();
        let memory = self.active_memory_mut();
        for unit in &units {
            let start = unit.offset as usize;
            let end = start + unit.len as usize;
            if end > memory.len() {
                return Err(Error::InvalidArgument(
                    "high-level mock erase out of range".into(),
                ));
            }
            memory[start..end].fill(0xFF);
        }
        progress(Progress::new(Phase::Erasing, total, total));
        Ok(())
    }

    fn now(&mut self) -> std::time::Duration {
        std::time::Duration::ZERO
    }

    fn delay(&mut self, _duration: std::time::Duration) {}
}

#[test]
fn high_level_differential_write_does_baseline_rmw_erases_and_restores() {
    let chip = spi_nor_chip(64 * 1024, 4096, false);
    let layout = ImageLayout::for_chip(&chip).unwrap();
    let options = OperationOptions {
        verify: true,
        write_mode: WriteMode::Differential,
        ..Default::default()
    };

    // 0x11 -> 0xFF requires 0->1 bits: erase only the affected 4 KiB unit,
    // restore all other bytes in that unit from the baseline, then verify.
    let mut mock =
        HighLevelMock::new(&chip, ChipFamily::SpiNor, vec![0xEF, 0x40, 0x15]).with_partial_erase();
    mock.memory = vec![0x11; chip.size_bytes as usize];
    let mut session = ProgrammerSession::new(Box::new(mock));
    let mut buffers = DualBuffer::new(layout).unwrap();
    buffers
        .write_buffer_mut()
        .write_range(0x1005, &[0xFF, 0x00])
        .unwrap();
    let outcome = session.write_differential_realtime(
        &chip,
        ByteRange::full(chip.size_bytes),
        &mut buffers,
        options,
        &mut noop,
    );
    let report = outcome.into_result().unwrap();
    assert!(report.verified);
    assert_eq!(report.bytes_erased, 4096);
    assert_eq!(report.bytes_written, 4096);
    let actual = {
        let mut actual = DualBuffer::new(ImageLayout::for_chip(&chip).unwrap()).unwrap();
        read_all(&mut session, &chip, &mut actual);
        actual
    };
    assert_eq!(actual.read_buffer().get(0x1005, 2).unwrap(), &[0xFF, 0x00]);
    for (index, byte) in actual.read_buffer().main().iter().enumerate() {
        let offset = index as u64;
        if offset == 0x1005 || offset == 0x1006 {
            continue;
        }
        assert_eq!(*byte, 0x11, "byte at 0x{offset:X} must be restored");
    }

    // 0x11 -> 0x00 is a plain bit-clear: no erase, program only the changed page.
    let mut mock2 =
        HighLevelMock::new(&chip, ChipFamily::SpiNor, vec![0xEF, 0x40, 0x15]).with_partial_erase();
    mock2.memory = vec![0x11; chip.size_bytes as usize];
    let mut session2 = ProgrammerSession::new(Box::new(mock2));
    let mut buffers2 = DualBuffer::new(ImageLayout::for_chip(&chip).unwrap()).unwrap();
    buffers2
        .write_buffer_mut()
        .write_range(0x1005, &[0x00])
        .unwrap();
    let outcome2 = session2.write_differential_realtime(
        &chip,
        ByteRange::full(chip.size_bytes),
        &mut buffers2,
        options,
        &mut noop,
    );
    let report2 = outcome2.into_result().unwrap();
    assert!(report2.verified);
    assert_eq!(report2.bytes_erased, 0);
    assert_eq!(report2.bytes_written, 256);
    let actual2 = {
        let mut actual = DualBuffer::new(ImageLayout::for_chip(&chip).unwrap()).unwrap();
        read_all(&mut session2, &chip, &mut actual);
        actual
    };
    assert_eq!(actual2.read_buffer().get(0x1005, 1).unwrap(), &[0x00]);
    assert!(
        actual2
            .read_buffer()
            .main()
            .iter()
            .enumerate()
            .all(|(index, byte)| index as u64 == 0x1005 || *byte == 0x11)
    );
}

#[test]
fn high_level_erase_preserve_outside_restores_other_bytes() {
    let chip = spi_nor_chip(64 * 1024, 4096, false);
    let layout = ImageLayout::for_chip(&chip).unwrap();
    let mut mock =
        HighLevelMock::new(&chip, ChipFamily::SpiNor, vec![0xEF, 0x40, 0x15]).with_partial_erase();
    mock.memory = vec![0x11; chip.size_bytes as usize];
    let mut session = ProgrammerSession::new(Box::new(mock));
    let target = ByteRange::new(0x234, 0x100);
    let outcome = session.erase(&chip, target, OperationOptions::default(), &mut noop);
    let report = outcome.into_result().expect("high-level RMW erase");
    assert!(report.bytes_read >= 0x1000);
    assert!(report.bytes_written > 0);
    let mut actual = DualBuffer::new(layout).unwrap();
    read_all(&mut session, &chip, &mut actual);
    for index in 0..chip.size_bytes {
        let expected = if index >= target.offset && index < target.offset + target.len {
            0xFF
        } else {
            0x11
        };
        assert_eq!(
            actual.read_buffer().get(index, 1).unwrap()[0],
            expected,
            "byte at 0x{index:X}"
        );
    }
}

#[test]
fn fast_blank_check_uses_firmware_scan_without_usb_readback() {
    let chip = spi_nor_chip(64 * 1024, 4096, false);
    let range = ByteRange::full(chip.size_bytes);

    let mut blank = HighLevelMock::new(&chip, ChipFamily::SpiNor, vec![0xEF, 0x40, 0x15])
        .with_fast_blank_check();
    blank.memory = vec![0xFF; chip.size_bytes as usize];
    let blank_reads = Arc::clone(&blank.read_calls);
    let blank_fast = Arc::clone(&blank.fast_blank_check_calls);
    let mut session = ProgrammerSession::new(Box::new(blank));
    let outcome = session.blank_check(&chip, range, &mut noop);
    let report = outcome.into_result().unwrap();
    assert!(report.verified);
    assert_eq!(report.bytes_read, chip.size_bytes);
    assert_eq!(blank_fast.load(Ordering::SeqCst), 1);
    assert_eq!(
        blank_reads.load(Ordering::SeqCst),
        0,
        "fast blank check must not stream USB data"
    );
    assert!(report.notes.iter().any(|note| {
        note.starts_with("快速查空通过") && note.contains("无 USB 数据回传")
    }));

    let mut image = vec![0xFF; chip.size_bytes as usize];
    image[0x1234] = 0x7E;
    let mut dirty = HighLevelMock::new(&chip, ChipFamily::SpiNor, vec![0xEF, 0x40, 0x15])
        .with_fast_blank_check();
    dirty.memory = image;
    let dirty_reads = Arc::clone(&dirty.read_calls);
    let dirty_fast = Arc::clone(&dirty.fast_blank_check_calls);
    let mut session = ProgrammerSession::new(Box::new(dirty));
    let outcome = session.blank_check(&chip, range, &mut noop);
    assert!(matches!(
        &outcome.result,
        Err(Error::BlankCheckFailed { address }) if *address == 0x1234
    ));
    assert!(!outcome.report.verified);
    assert_eq!(dirty_fast.load(Ordering::SeqCst), 1);
    assert_eq!(
        dirty_reads.load(Ordering::SeqCst),
        0,
        "fast blank mismatch must not fall back to USB readback"
    );
    assert!(
        outcome
            .report
            .notes
            .iter()
            .any(|note| { note.starts_with("快速查空失败") && note.contains("0x1234") })
    );

    // Non-standard lengths are handled by the same firmware direct scan.
    let mut partial = HighLevelMock::new(&chip, ChipFamily::SpiNor, vec![0xEF, 0x40, 0x15])
        .with_fast_blank_check();
    partial.memory = vec![0xFF; chip.size_bytes as usize];
    let partial_reads = Arc::clone(&partial.read_calls);
    let partial_fast = Arc::clone(&partial.fast_blank_check_calls);
    let mut session = ProgrammerSession::new(Box::new(partial));
    let outcome = session.blank_check(&chip, ByteRange::new(0, 100), &mut noop);
    assert!(outcome.into_result().unwrap().verified);
    assert_eq!(partial_fast.load(Ordering::SeqCst), 1);
    assert_eq!(partial_reads.load(Ordering::SeqCst), 0);

    // Programmers/firmware without the blank-check command keep the legacy
    // USB readback byte scan.
    let mut fallback = HighLevelMock::new(&chip, ChipFamily::SpiNor, vec![0xEF, 0x40, 0x15]);
    fallback.memory = vec![0xFF; chip.size_bytes as usize];
    let fallback_reads = Arc::clone(&fallback.read_calls);
    let fallback_fast = Arc::clone(&fallback.fast_blank_check_calls);
    let mut session = ProgrammerSession::new(Box::new(fallback));
    let outcome = session.blank_check(&chip, range, &mut noop);
    assert!(outcome.into_result().unwrap().verified);
    assert_eq!(fallback_fast.load(Ordering::SeqCst), 0);
    assert!(fallback_reads.load(Ordering::SeqCst) > 0);
}

#[test]
fn pattern_check_supports_bytes_and_dwords_with_fast_or_slow_paths() {
    let chip = spi_nor_chip(64 * 1024, 4096, false);
    let range = ByteRange::new(0x1000, 0x2000);
    let pattern = MemoryPattern::Dword(0x1234_5678);
    let image: Vec<u8> = (0..chip.size_bytes)
        .map(|index| pattern.byte_at(index))
        .collect();

    let mut fast = HighLevelMock::new(&chip, ChipFamily::SpiNor, vec![0xEF, 0x40, 0x19])
        .with_fast_pattern_check();
    fast.memory = image.clone();
    let fast_calls = Arc::clone(&fast.fast_pattern_check_calls);
    let fast_reads = Arc::clone(&fast.read_calls);
    let mut session = ProgrammerSession::new(Box::new(fast));
    let outcome = session.pattern_check(&chip, range, pattern, &mut noop);
    let report = outcome.into_result().unwrap();
    assert!(report.verified);
    assert_eq!(report.bytes_read, range.len);
    assert_eq!(fast_calls.load(Ordering::SeqCst), 1);
    assert_eq!(fast_reads.load(Ordering::SeqCst), 0);
    assert!(report.notes.iter().any(|note| {
        note.starts_with("快速图案检查通过") && note.contains("0x12345678")
    }));

    let mut mismatch = HighLevelMock::new(&chip, ChipFamily::SpiNor, vec![0xEF, 0x40, 0x19])
        .with_fast_pattern_check();
    let mut bad = image.clone();
    bad[0x1003] ^= 0x01;
    mismatch.memory = bad;
    let mismatch_calls = Arc::clone(&mismatch.fast_pattern_check_calls);
    let mismatch_reads = Arc::clone(&mismatch.read_calls);
    let mut session = ProgrammerSession::new(Box::new(mismatch));
    let outcome = session.pattern_check(&chip, range, pattern, &mut noop);
    assert!(matches!(
        &outcome.result,
        Err(Error::PatternCheckFailed { address, expected })
            if *address == 0x1003 && expected == "0x12345678"
    ));
    assert!(!outcome.report.verified);
    assert_eq!(mismatch_calls.load(Ordering::SeqCst), 1);
    assert_eq!(mismatch_reads.load(Ordering::SeqCst), 0);
    assert!(
        outcome
            .report
            .notes
            .iter()
            .any(|note| note.starts_with("快速图案检查失败") && note.contains("0x1003"))
    );

    // Fallback path reads via USB and applies little-endian DWORD alignment
    // relative to the range start.
    let mut slow = HighLevelMock::new(&chip, ChipFamily::SpiNor, vec![0xEF, 0x40, 0x19]);
    slow.memory = image;
    let slow_calls = Arc::clone(&slow.fast_pattern_check_calls);
    let slow_reads = Arc::clone(&slow.read_calls);
    let mut session = ProgrammerSession::new(Box::new(slow));
    let outcome = session.pattern_check(&chip, range, pattern, &mut noop);
    assert!(outcome.into_result().unwrap().verified);
    assert_eq!(slow_calls.load(Ordering::SeqCst), 0);
    assert_eq!(slow_reads.load(Ordering::SeqCst), 1);

    let byte_pattern = MemoryPattern::Byte(0xA5);
    let byte_range = ByteRange::new(0, 100);
    let mut bytes = HighLevelMock::new(&chip, ChipFamily::SpiNor, vec![0xEF, 0x40, 0x19])
        .with_fast_pattern_check();
    bytes.memory = vec![0xA5; chip.size_bytes as usize];
    bytes.memory[77] = 0x5A;
    let mut session = ProgrammerSession::new(Box::new(bytes));
    let outcome = session.pattern_check(&chip, byte_range, byte_pattern, &mut noop);
    assert!(matches!(
        &outcome.result,
        Err(Error::PatternCheckFailed { address, .. }) if *address == 77
    ));

    let invalid = HighLevelMock::new(&chip, ChipFamily::SpiNor, vec![0xEF, 0x40, 0x19])
        .with_fast_pattern_check();
    let invalid_calls = Arc::clone(&invalid.fast_pattern_check_calls);
    let mut session = ProgrammerSession::new(Box::new(invalid));
    let outcome = session.pattern_check(&chip, ByteRange::new(0, 6), pattern, &mut noop);
    assert!(matches!(outcome.result, Err(Error::InvalidArgument(_))));
    assert_eq!(invalid_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn production_copy_copies_between_channels_with_rmw_and_restores_channel() {
    let chip = spi_nor_chip(64 * 1024, 4096, false);
    let mut destination_chip = chip.clone();
    destination_chip.id += 1;
    destination_chip.name = "DEST25Q512".into();
    destination_chip.manufacturer = "DEST".into();
    destination_chip.jedec_id = Some([0xC8, 0x40, 0x15]);
    let source = vec![0xAAu8; chip.size_bytes as usize];
    let mut destination = source.clone();
    // One byte requires a 0->1 transition, forcing RMW to erase/restore just
    // that 4 KiB unit instead of erasing the entire chip.
    destination[0x2000] = 0x00;

    let mock = HighLevelMock::new(&chip, ChipFamily::SpiNor, vec![0xEF, 0x40, 0x15])
        .with_partial_erase()
        .with_fast_verify()
        .with_channels(source.clone(), destination);
    mock.fast_verify_calls.store(0, Ordering::SeqCst);
    let fast_verify_calls = Arc::clone(&mock.fast_verify_calls);
    let mut session = ProgrammerSession::new(Box::new(mock));
    let mut phases = Vec::new();
    let mut progress = |p: Progress| phases.push(p.phase);
    let outcome = session.production_copy(&chip, &destination_chip, 0, 1, true, &mut progress);
    let report = outcome.into_result().expect("production copy");
    assert!(report.verified);
    assert!(
        report
            .notes
            .iter()
            .any(|note| note.contains("DEST25Q512") && note.contains("MOCK25Q"))
    );
    assert_eq!(report.bytes_erased, 4096);
    assert!(report.bytes_written >= 4096);
    assert_eq!(fast_verify_calls.load(Ordering::SeqCst), 1);
    assert!(phases.iter().all(|phase| *phase == Phase::Copying));
    let state = session.spi_channel_state().unwrap();
    assert_eq!(state.setting, SpiChannelSetting::Auto);
    assert_eq!(state.active, 0);

    // Select the destination channel and read it back; it must match source.
    session
        .set_spi_channel(SpiChannelSetting::Fixed(1))
        .unwrap();
    let mut buffers = DualBuffer::new(ImageLayout::for_chip(&chip).unwrap()).unwrap();
    read_all(&mut session, &chip, &mut buffers);
    assert_eq!(buffers.read_buffer().main(), source.as_slice());

    // Reverse copy and verify Fixed-channel restoration as well.
    let reverse_source = vec![0x5Au8; chip.size_bytes as usize];
    let reverse_destination = vec![0xFFu8; chip.size_bytes as usize];
    let reverse_mock = HighLevelMock::new(&chip, ChipFamily::SpiNor, vec![0xEF, 0x40, 0x15])
        .with_partial_erase()
        .with_channels(reverse_destination, reverse_source.clone());
    let mut reverse_session = ProgrammerSession::new(Box::new(reverse_mock));
    reverse_session
        .set_spi_channel(SpiChannelSetting::Fixed(1))
        .unwrap();
    let outcome = reverse_session.production_copy(&chip, &chip, 1, 0, false, &mut noop);
    let report = outcome.into_result().expect("reverse production copy");
    assert!(!report.verified);
    assert_eq!(report.bytes_written, chip.size_bytes);
    assert_eq!(report.bytes_erased, 0);
    let state = reverse_session.spi_channel_state().unwrap();
    assert_eq!(state.setting, SpiChannelSetting::Fixed(1));
    assert_eq!(state.active, 1);
    reverse_session
        .set_spi_channel(SpiChannelSetting::Fixed(0))
        .unwrap();
    let mut buffers = DualBuffer::new(ImageLayout::for_chip(&chip).unwrap()).unwrap();
    read_all(&mut reverse_session, &chip, &mut buffers);
    assert_eq!(buffers.read_buffer().main(), reverse_source.as_slice());

    // Different capacities must be rejected explicitly before any copy.
    let bigger_chip = spi_nor_chip(128 * 1024, 4096, false);
    let mismatch_mock = HighLevelMock::new(&chip, ChipFamily::SpiNor, vec![0xEF, 0x40, 0x15])
        .with_partial_erase()
        .with_channels(vec![0u8; 64 * 1024], vec![0u8; 64 * 1024]);
    let mut mismatch_session = ProgrammerSession::new(Box::new(mismatch_mock));
    let outcome = mismatch_session.production_copy(&chip, &bigger_chip, 0, 1, false, &mut noop);
    assert!(matches!(outcome.result, Err(Error::InvalidArgument(_))));
}

#[test]
fn realtime_differential_fast_verify_runs_once_after_all_rmw_segments() {
    let chip = spi_nor_chip(64 * 1024, 4096, false);
    let layout = ImageLayout::for_chip(&chip).unwrap();
    let options = OperationOptions {
        verify: true,
        fast_verify: true,
        write_mode: WriteMode::Differential,
        ..Default::default()
    };
    let mut mock = HighLevelMock::new(&chip, ChipFamily::SpiNor, vec![0xEF, 0x40, 0x15])
        .with_partial_erase()
        .with_fast_verify();
    mock.memory = vec![0x11; chip.size_bytes as usize];
    let fast_calls = Arc::clone(&mock.fast_verify_calls);
    let mut session = ProgrammerSession::new(Box::new(mock));
    let mut buffers = DualBuffer::new(layout).unwrap();
    // Two changed units in separate realtime segments: one needs erase, one is
    // a plain bit-clear.
    buffers
        .write_buffer_mut()
        .write_range(0x1005, &[0xFF])
        .unwrap();
    buffers
        .write_buffer_mut()
        .write_range(0x9005, &[0x00])
        .unwrap();

    let outcome = session.write_differential_realtime(
        &chip,
        ByteRange::full(chip.size_bytes),
        &mut buffers,
        options,
        &mut noop,
    );
    let report = outcome.into_result().unwrap();
    assert!(report.verified);
    assert_eq!(
        fast_calls.load(Ordering::SeqCst),
        1,
        "realtime RMW must run one whole-range on-chip verify, not one per segment"
    );
    assert_eq!(report.bytes_erased, 4096);
    assert_eq!(report.bytes_written, 4096 + 256);
    assert_eq!(
        report.verify_crc32,
        buffers
            .write_buffer()
            .crc32_range(ByteRange::full(chip.size_bytes))
            .ok()
    );
    assert!(
        report
            .notes
            .iter()
            .any(|note| note.starts_with("实时差分：") && note.contains("2 段有差异"))
    );
}

#[test]
fn high_level_programmer_routes_detect_read_write_erase_and_verify() {
    let db = ChipDatabase::bundled().unwrap();
    let unique = db
        .chips()
        .iter()
        .find(|c| {
            c.family == ChipFamily::SpiNor
                && c.jedec_id.is_some_and(|id| {
                    db.by_jedec(id)
                        .iter()
                        .filter(|x| x.family == ChipFamily::SpiNor)
                        .count()
                        == 1
                })
        })
        .cloned()
        .expect("a uniquely identifiable SPI NOR in the bundled database");
    let chip = spi_nor_chip(64 * 1024, 4096, false);
    let id = unique.jedec_id.unwrap().to_vec();
    let mut session = ProgrammerSession::new(Box::new(HighLevelMock::new(
        &chip,
        ChipFamily::SpiNor,
        id.clone(),
    )));

    let detected = session.detect_auto(&db).unwrap();
    assert_eq!(detected.probes.len(), 1);
    assert_eq!(detected.primary.family, ChipFamily::SpiNor);
    assert_eq!(detected.primary.id.as_deref(), Some(id.as_slice()));
    assert_eq!(detected.primary.candidates.len(), 1);

    let mut expected = chip.clone();
    expected.jedec_id = Some([id[0], id[1], id[2]]);
    let check = session.verify_chip_id(&expected).unwrap();
    assert!(check.checked);
    assert_eq!(check.actual, Some([id[0], id[1], id[2]]));
    let mut wrong = expected.clone();
    wrong.jedec_id = Some([id[0] ^ 0xFF, id[1], id[2]]);
    assert!(matches!(
        session.verify_chip_id(&wrong),
        Err(Error::ChipMismatch(_))
    ));

    let layout = ImageLayout::for_chip(&chip).unwrap();
    let mut buffers = DualBuffer::new(layout).unwrap();
    let full = ByteRange::full(chip.size_bytes);
    let erase = session.erase(&chip, full, OperationOptions::default(), &mut noop);
    let report = erase.into_result().unwrap();
    assert_eq!(report.bytes_erased, chip.size_bytes);

    let blank = session.blank_check(&chip, full, &mut noop);
    assert!(blank.result.is_ok());
    assert!(blank.report.verified);

    let pattern: Vec<u8> = (0..chip.size_bytes)
        .map(|i| (i as u8).wrapping_mul(37))
        .collect();
    buffers.write_buffer_mut().write_range(0, &pattern).unwrap();
    let write = session.write(
        &chip,
        full,
        &buffers,
        OperationOptions {
            verify: true,
            ..Default::default()
        },
        &mut noop,
    );
    let report = write.into_result().unwrap();
    assert_eq!(report.bytes_written, chip.size_bytes);
    assert_eq!(report.bytes_erased, 0);
    assert!(report.verified);

    let mut actual = DualBuffer::new(layout).unwrap();
    read_all(&mut session, &chip, &mut actual);
    assert_eq!(actual.read_buffer().main(), pattern.as_slice());

    actual.copy_read_to_write();
    let verify = session.verify(&chip, full, &actual, &mut noop);
    let report = verify.into_result().unwrap();
    let result = report.verify_result.unwrap();
    assert!(result.passed());
    assert_eq!(
        result.read_buffer,
        BufferVerifyStatus::Match {
            checked_bytes: chip.size_bytes
        }
    );
    assert_eq!(
        result.write_buffer,
        BufferVerifyStatus::Match {
            checked_bytes: chip.size_bytes
        }
    );

    let partial = session.erase(
        &chip,
        ByteRange::new(0, 4096),
        OperationOptions::default(),
        &mut noop,
    );
    assert!(matches!(partial.result, Err(Error::Unsupported(_))));
}

#[test]
fn full_high_level_differential_rmw_erases_and_restores_baseline() {
    let chip = spi_nor_chip(64 * 1024, 4096, false);
    let layout = ImageLayout::for_chip(&chip).unwrap();
    let options = OperationOptions {
        verify: true,
        write_mode: WriteMode::Differential,
        ..Default::default()
    };
    let mut mock =
        HighLevelMock::new(&chip, ChipFamily::SpiNor, vec![0xEF, 0x40, 0x15]).with_partial_erase();
    mock.memory = vec![0xAD; chip.size_bytes as usize];
    let mut session = ProgrammerSession::new(Box::new(mock));
    let mut buffers = DualBuffer::new(layout).unwrap();
    read_all(&mut session, &chip, &mut buffers);
    buffers
        .write_buffer_mut()
        .write_range(0x10, &[0x5A])
        .unwrap();
    buffers
        .write_buffer_mut()
        .write_range(0x1100, &[0x5A, 0x00])
        .unwrap();
    let mut events = Vec::new();
    let outcome = {
        let mut capture = |progress: Progress| events.push(progress);
        session.write_differential_auto(
            &chip,
            ByteRange::full(chip.size_bytes),
            &mut buffers,
            options,
            &mut capture,
        )
    };
    let report = outcome.into_result().unwrap();
    assert!(report.verified);
    assert_eq!(report.differential_mode, Some(DifferentialMode::FullRange));
    assert_eq!(report.bytes_erased, 8192);
    assert_eq!(report.bytes_written, 8192);
    assert!(!events.is_empty(), "RMW should emit progress events");
    for event in &events {
        let offset = event.offset.expect("progress offset");
        let segment = event.segment.expect("RMW segment highlight");
        assert_eq!(segment.len, 4096, "highlight should be one erase unit");
        assert_eq!(segment.offset % 4096, 0);
        assert!(offset <= chip.size_bytes);
        assert!(
            segment.offset < 0x2000,
            "affected units are within the first two 4 KiB units"
        );
    }
    assert!(
        report
            .notes
            .iter()
            .any(|note| note.contains("全量差分：3 字节不同（2 段）"))
    );
    let actual = {
        let mut actual = DualBuffer::new(ImageLayout::for_chip(&chip).unwrap()).unwrap();
        read_all(&mut session, &chip, &mut actual);
        actual
    };
    assert_eq!(actual.read_buffer().get(0x10, 1).unwrap(), &[0x5A]);
    assert_eq!(actual.read_buffer().get(0x11, 1).unwrap(), &[0xAD]);
    assert_eq!(actual.read_buffer().get(0x1100, 2).unwrap(), &[0x5A, 0x00]);
    assert_eq!(actual.read_buffer().get(0x1102, 1).unwrap(), &[0xAD]);
    assert_eq!(actual.read_buffer().get(0x2000, 1).unwrap(), &[0xAD]);
}

#[test]
fn fast_verify_uses_mcu_crc_without_usb_fallback() {
    let chip = spi_nor_chip(64 * 1024, 4096, false);
    let layout = ImageLayout::for_chip(&chip).unwrap();
    let mut buffers = DualBuffer::new(layout).unwrap();
    let full = ByteRange::full(chip.size_bytes);
    let pattern: Vec<u8> = (0..chip.size_bytes)
        .map(|i| (i as u8).wrapping_mul(37) ^ 0x5A)
        .collect();
    buffers.write_buffer_mut().write_range(0, &pattern).unwrap();

    let reads = Arc::new(AtomicUsize::new(0));
    let fast = Arc::new(AtomicUsize::new(0));
    let mut mock =
        HighLevelMock::new(&chip, ChipFamily::SpiNor, vec![0x20, 0x40, 0x18]).with_fast_verify();
    mock.read_calls = Arc::clone(&reads);
    mock.fast_verify_calls = Arc::clone(&fast);
    let mut session = ProgrammerSession::new(Box::new(mock));
    let erased = session
        .erase(&chip, full, OperationOptions::default(), &mut noop)
        .into_result()
        .unwrap();
    assert_eq!(erased.bytes_erased, chip.size_bytes);

    let outcome = session.write(
        &chip,
        full,
        &buffers,
        OperationOptions {
            verify: true,
            fast_verify: true,
            ..Default::default()
        },
        &mut noop,
    );
    let report = outcome.into_result().unwrap();
    assert!(report.verified);
    assert_eq!(report.verify_crc32, Some(omniprog_core::crc32(&pattern)));
    assert!(report.notes.iter().any(|n| n.starts_with("快速校验通过")));
    assert_eq!(fast.load(Ordering::SeqCst), 1);
    assert_eq!(
        reads.load(Ordering::SeqCst),
        0,
        "fast post-write verify must not stream USB data"
    );

    let verified = session.verify_with_options(&chip, full, &buffers, true, &mut noop);
    let report = verified.into_result().unwrap();
    assert!(report.verified);
    assert_eq!(report.verify_crc32, Some(omniprog_core::crc32(&pattern)));
    let result = report.verify_result.unwrap();
    assert_eq!(
        result.write_buffer,
        BufferVerifyStatus::Match {
            checked_bytes: chip.size_bytes
        }
    );
    assert_eq!(result.read_buffer, BufferVerifyStatus::NotCovered);
    assert_eq!(fast.load(Ordering::SeqCst), 2);
    assert_eq!(
        reads.load(Ordering::SeqCst),
        0,
        "fast verify must not fall back on match"
    );

    // A CRC mismatch is reported directly with both CRC32 values and must not
    // fall back to a legacy USB readback.
    let mut other = pattern.clone();
    other[0x123] ^= 0xFF;
    buffers
        .write_buffer_mut()
        .write_range(0x123, &other[0x123..0x124])
        .unwrap();
    let other_crc = omniprog_core::crc32(&other);
    let chip_crc = omniprog_core::crc32(&pattern);
    let mismatch = session.verify_with_options(&chip, full, &buffers, true, &mut noop);
    let report = mismatch.report;
    assert!(matches!(
        mismatch.result,
        Err(Error::VerifyCrcMismatch { expected, actual })
            if expected == other_crc && actual == chip_crc
    ));
    assert!(!report.verified);
    assert_eq!(report.verify_crc32, Some(chip_crc));
    assert!(report.notes.iter().any(|n| {
        n.starts_with("快速校验 CRC32 不一致")
            && n.contains("检查连接")
            && n.contains("手动慢速校验")
    }));
    let result = report.verify_result.unwrap();
    assert_eq!(
        result.write_buffer,
        BufferVerifyStatus::CrcMismatch {
            checked_bytes: chip.size_bytes,
            expected_crc32: other_crc,
            actual_crc32: chip_crc,
        }
    );
    assert_eq!(
        reads.load(Ordering::SeqCst),
        0,
        "CRC mismatch must be reported directly without USB readback"
    );
    assert_eq!(fast.load(Ordering::SeqCst), 3);

    // Unsupported programmer rejects fast_verify before modifying the chip.
    let mut plain = HighLevelMock::new(&chip, ChipFamily::SpiNor, vec![0x20, 0x40, 0x18]);
    plain.memory.fill(0xFF);
    let mut plain_session = ProgrammerSession::new(Box::new(plain));
    let outcome = plain_session.write(
        &chip,
        full,
        &buffers,
        OperationOptions {
            verify: true,
            fast_verify: true,
            ..Default::default()
        },
        &mut noop,
    );
    assert!(matches!(outcome.result, Err(Error::Unsupported(_))));
    assert_eq!(outcome.report.bytes_written, 0);
}

#[test]
fn raw_skip_blank_erase_erases_only_nonblank_units() {
    let chip = spi_nor_chip(64 * 1024, 4096, false);
    let mut mock = MockProgrammer::for_chip(&chip).unwrap();
    let mut memory = vec![0xFFu8; chip.size_bytes as usize];
    memory[0x4000..0x4004].copy_from_slice(&[0x11, 0x22, 0x33, 0x44]);
    memory[0x8000..0x8004].copy_from_slice(&[0x55, 0x66, 0x77, 0x88]);
    mock.as_spi_nor_mut().unwrap().memory = memory;
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut session = ProgrammerSession::new(Box::new(RecordingProgrammer {
        inner: mock,
        spi_log: Arc::clone(&log),
    }));
    let outcome = session.erase(
        &chip,
        ByteRange::full(chip.size_bytes),
        OperationOptions {
            verify: false,
            preserve_outside: true,
            skip_blank: true,
            ..Default::default()
        },
        &mut noop,
    );
    let report = outcome.into_result().unwrap();
    assert_eq!(report.bytes_read, chip.size_bytes);
    assert_eq!(report.bytes_erased, 8192);
    assert_eq!(report.bytes_written, 0);
    assert_eq!(report.skipped_blank_erase_units, 14);
    assert_eq!(report.skipped_blank_erase_bytes, 14 * 4096);
    assert_eq!(
        raw_erase_commands(&log.lock().unwrap()),
        vec![(0x20, Some(0x4000)), (0x20, Some(0x8000))]
    );
    assert!(report.notes.iter().any(|note| {
        note.starts_with("跳空擦除：")
            && note.contains("跳过 14 个空白擦除单元")
            && note.contains("擦除 2 个非空擦除单元")
    }));
    assert!(
        session
            .blank_check(&chip, ByteRange::full(chip.size_bytes), &mut noop)
            .result
            .is_ok()
    );
}

#[test]
fn skip_blank_erase_on_blank_chip_is_a_noop_after_reading() {
    let chip = spi_nor_chip(16 * 1024, 4096, false);
    let mut mock = MockProgrammer::for_chip(&chip).unwrap();
    mock.as_spi_nor_mut().unwrap().memory = vec![0xFF; chip.size_bytes as usize];
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut session = ProgrammerSession::new(Box::new(RecordingProgrammer {
        inner: mock,
        spi_log: Arc::clone(&log),
    }));
    let outcome = session.erase(
        &chip,
        ByteRange::full(chip.size_bytes),
        OperationOptions {
            verify: false,
            preserve_outside: true,
            skip_blank: true,
            ..Default::default()
        },
        &mut noop,
    );
    let report = outcome.into_result().unwrap();
    assert_eq!(report.bytes_read, chip.size_bytes);
    assert_eq!(report.bytes_erased, 0);
    assert_eq!(report.bytes_written, 0);
    assert_eq!(report.skipped_blank_erase_units, 4);
    assert_eq!(report.skipped_blank_erase_bytes, chip.size_bytes);
    assert!(raw_erase_commands(&log.lock().unwrap()).is_empty());
    assert!(report.notes.iter().any(|note| {
        note.starts_with("跳空擦除：")
            && note.contains("目标范围已经全为 0xFF")
            && note.contains("跳过 4 个空白擦除单元")
    }));
}

#[test]
fn raw_skip_blank_erase_partial_range_preserves_outside_bytes() {
    let chip = spi_nor_chip(16 * 1024, 4096, false);
    let target = ByteRange::new(0x100, 0x1000); // 0x100..0x1100 spans units 0 and 1
    // Unit 0 contains data at 0x0 and is blank in the target slice; unit 1
    // has one non-blank byte inside the target and data outside it.
    // preserve_outside must keep unit 0 intact and restore unit 1 outside bytes.
    let mut memory = vec![0xFFu8; chip.size_bytes as usize];
    memory[0] = 0xAA;
    memory[0x1050] = 0x00;
    memory[0x1500] = 0x55;
    let mut mock = MockProgrammer::for_chip(&chip).unwrap();
    mock.as_spi_nor_mut().unwrap().memory = memory;
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut session = ProgrammerSession::new(Box::new(RecordingProgrammer {
        inner: mock,
        spi_log: Arc::clone(&log),
    }));
    let outcome = session.erase(
        &chip,
        target,
        OperationOptions {
            verify: false,
            preserve_outside: true,
            skip_blank: true,
            ..Default::default()
        },
        &mut noop,
    );
    let report = outcome.into_result().unwrap();
    assert_eq!(report.bytes_erased, 4096);
    assert_eq!(report.bytes_written, 256);
    assert_eq!(report.skipped_blank_erase_units, 1);
    assert_eq!(report.skipped_blank_erase_bytes, 4096);
    assert_eq!(
        raw_erase_commands(&log.lock().unwrap()),
        vec![(0x20, Some(0x1000))]
    );
    let mut buffers = DualBuffer::new(ImageLayout::for_chip(&chip).unwrap()).unwrap();
    read_all(&mut session, &chip, &mut buffers);
    let actual = buffers.read_buffer().main();
    assert_eq!(actual[0], 0xAA, "outside data in skipped unit survives");
    assert_eq!(
        actual[0x1500], 0x55,
        "outside data in erased unit is restored"
    );
    assert_eq!(actual[0x1050], 0xFF);
    assert!(actual[0x100..0x1100].iter().all(|byte| *byte == 0xFF));
}

#[test]
fn skip_blank_erase_is_rejected_for_non_spi_nor() {
    let chip = i2c_chip(4096, 16);
    let mock = MockProgrammer::for_chip(&chip).unwrap();
    let mut session = ProgrammerSession::new(Box::new(mock));
    let outcome = session.erase(
        &chip,
        ByteRange::new(0, 64),
        OperationOptions {
            verify: false,
            skip_blank: true,
            ..Default::default()
        },
        &mut noop,
    );
    assert!(matches!(outcome.result, Err(Error::Unsupported(_))));
    assert_eq!(outcome.report.bytes_read, 0);
    assert_eq!(outcome.report.bytes_erased, 0);
}

#[test]
fn high_level_skip_blank_erase_skips_blank_units_and_reads_first() {
    let chip = spi_nor_chip(64 * 1024, 4096, false);
    let mut mock =
        HighLevelMock::new(&chip, ChipFamily::SpiNor, vec![0xEF, 0x40, 0x15]).with_partial_erase();
    mock.memory = vec![0xFF; chip.size_bytes as usize];
    mock.memory[0x5000..0x5004].copy_from_slice(&[0x11, 0x22, 0x33, 0x44]);
    let reads = Arc::clone(&mock.read_calls);
    let mut session = ProgrammerSession::new(Box::new(mock));
    let outcome = session.erase(
        &chip,
        ByteRange::full(chip.size_bytes),
        OperationOptions {
            verify: false,
            preserve_outside: true,
            skip_blank: true,
            ..Default::default()
        },
        &mut noop,
    );
    let report = outcome.into_result().unwrap();
    assert!(
        reads.load(Ordering::SeqCst) >= 1,
        "must read before erasing"
    );
    assert_eq!(report.bytes_read, chip.size_bytes);
    assert_eq!(report.bytes_erased, 4096);
    assert_eq!(report.bytes_written, 0);
    assert_eq!(report.skipped_blank_erase_units, 15);
    assert_eq!(report.skipped_blank_erase_bytes, 15 * 4096);
    assert!(report.notes.iter().any(|note| {
        note.starts_with("跳空擦除：")
            && note.contains("跳过 15 个空白擦除单元")
            && note.contains("擦除 1 个非空擦除单元")
    }));
    let mut buffers = DualBuffer::new(ImageLayout::for_chip(&chip).unwrap()).unwrap();
    read_all(&mut session, &chip, &mut buffers);
    assert!(
        buffers
            .read_buffer()
            .main()
            .iter()
            .all(|byte| *byte == 0xFF)
    );
}

#[test]
fn high_level_skip_blank_erase_partial_range_preserves_outside_bytes() {
    let chip = spi_nor_chip(16 * 1024, 4096, false);
    let mut mock =
        HighLevelMock::new(&chip, ChipFamily::SpiNor, vec![0xEF, 0x40, 0x15]).with_partial_erase();
    mock.memory = vec![0xFF; chip.size_bytes as usize];
    mock.memory[0] = 0xAA;
    mock.memory[0x1050] = 0x00;
    mock.memory[0x1500] = 0x55;
    let reads = Arc::clone(&mock.read_calls);
    let mut session = ProgrammerSession::new(Box::new(mock));
    let outcome = session.erase(
        &chip,
        ByteRange::new(0x100, 0x1000),
        OperationOptions {
            verify: false,
            preserve_outside: true,
            skip_blank: true,
            ..Default::default()
        },
        &mut noop,
    );
    let report = outcome.into_result().unwrap();
    assert!(reads.load(Ordering::SeqCst) >= 1);
    assert_eq!(report.bytes_erased, 4096);
    assert_eq!(report.bytes_written, 256);
    assert_eq!(report.skipped_blank_erase_units, 1);
    assert_eq!(report.skipped_blank_erase_bytes, 4096);
    let mut buffers = DualBuffer::new(ImageLayout::for_chip(&chip).unwrap()).unwrap();
    read_all(&mut session, &chip, &mut buffers);
    let actual = buffers.read_buffer().main();
    assert_eq!(actual[0], 0xAA);
    assert_eq!(actual[0x1500], 0x55);
    assert_eq!(actual[0x1050], 0xFF);
    assert!(actual[0x100..0x1100].iter().all(|byte| *byte == 0xFF));
}

#[test]
fn high_level_skip_blank_erase_without_partial_erase_falls_back_safely() {
    let chip = spi_nor_chip(64 * 1024, 4096, false);
    let mut mock = HighLevelMock::new(&chip, ChipFamily::SpiNor, vec![0xEF, 0x40, 0x15]);
    mock.memory = vec![0xFF; chip.size_bytes as usize];
    mock.memory[0x1000] = 0x00;
    let mut session = ProgrammerSession::new(Box::new(mock));
    let outcome = session.erase(
        &chip,
        ByteRange::full(chip.size_bytes),
        OperationOptions {
            verify: false,
            preserve_outside: true,
            skip_blank: true,
            ..Default::default()
        },
        &mut noop,
    );
    let report = outcome.into_result().unwrap();
    assert_eq!(report.bytes_read, chip.size_bytes);
    assert_eq!(report.bytes_erased, chip.size_bytes);
    assert_eq!(report.skipped_blank_erase_units, 0);
    assert!(report.notes.iter().any(|note| {
        note.starts_with("跳空擦除：")
            && note.contains("检测到 1 个非空擦除单元")
            && note.contains("不支持按擦除单元局部擦除")
    }));
}

struct WritePhaseRecorder {
    inner: MockProgrammer,
    phases: Arc<Mutex<Vec<bool>>>,
}

impl Programmer for WritePhaseRecorder {
    fn info(&self) -> &ProgrammerInfo {
        self.inner.info()
    }

    fn spi_transfer(&mut self, write: &[u8], read_len: usize) -> omniprog_core::Result<Vec<u8>> {
        self.inner.spi_transfer(write, read_len)
    }

    fn now(&mut self) -> std::time::Duration {
        self.inner.now()
    }

    fn delay(&mut self, duration: std::time::Duration) {
        self.inner.delay(duration);
    }

    fn stats(&self) -> BusStats {
        self.inner.stats()
    }

    fn reset_stats(&mut self) {
        self.inner.reset_stats();
    }

    fn set_write_phase(&mut self, active: bool) -> omniprog_core::Result<()> {
        self.phases.lock().unwrap().push(active);
        Ok(())
    }
}

#[test]
fn spi_nor_program_and_erase_toggle_write_phase() {
    let chip = spi_nor_chip(64 * 1024, 4096, false);
    let phases = Arc::new(Mutex::new(Vec::new()));
    let mock = MockProgrammer::for_chip(&chip).unwrap();
    let recorder = WritePhaseRecorder {
        inner: mock,
        phases: Arc::clone(&phases),
    };
    let mut session = ProgrammerSession::new(Box::new(recorder));
    let layout = ImageLayout::for_chip(&chip).unwrap();
    let mut buffers = DualBuffer::new(layout).unwrap();

    let target = ByteRange::new(0x1000, 0x1000);
    buffers
        .write_buffer_mut()
        .write_range(target.offset, &vec![0x00u8; target.len as usize])
        .unwrap();
    let outcome = session.write(
        &chip,
        target,
        &buffers,
        OperationOptions {
            verify: false,
            ..Default::default()
        },
        &mut noop,
    );
    assert!(outcome.result.is_ok(), "{:?}", outcome.result);
    assert_eq!(*phases.lock().unwrap(), vec![true, false]);

    phases.lock().unwrap().clear();
    let outcome = session.erase(&chip, target, OperationOptions::default(), &mut noop);
    assert!(outcome.result.is_ok(), "{:?}", outcome.result);
    assert_eq!(*phases.lock().unwrap(), vec![true, false]);
}
