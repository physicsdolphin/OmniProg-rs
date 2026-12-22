// SPDX-License-Identifier: GPL-3.0-or-later
use omniprog_core::ByteRange;
use omniprog_core::buffer::DualBuffer;
use omniprog_core::image::ImageLayout;
use omniprog_core::operation::{OperationOptions, ProgrammerSession};
use omniprog_testkit::MockProgrammer;
use omniprog_testkit::samples::spi_nor_chip;
use proptest::prelude::*;

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn arbitrary_nor_write_preserves_everything_outside(
        initial in proptest::collection::vec(any::<u8>(), 16 * 1024),
        offset in 0usize..(16 * 1024),
        len in 1usize..1500,
        data in proptest::collection::vec(any::<u8>(), 1..1500),
    ) {
        let size = 16 * 1024usize;
        let len = len.min(size - offset).min(data.len());
        if len == 0 {
            return Ok(());
        }
        let data = data[..len].to_vec();
        let chip = spi_nor_chip(size as u64, 4096, false);
        let mut mock = MockProgrammer::for_chip(&chip).unwrap();
        mock.as_spi_nor_mut().unwrap().memory = initial.clone();
        let mut session = ProgrammerSession::new(Box::new(mock));
        let layout = ImageLayout::for_chip(&chip).unwrap();
        let mut buffers = DualBuffer::new(layout).unwrap();
        let range = ByteRange::new(offset as u64, len as u64);
        let mut noop = |_p: omniprog_core::Progress| {};
        session
            .read(&chip, ByteRange::new(0, size as u64), &mut buffers, &mut noop)
            .into_result()
            .unwrap();
        buffers.copy_read_to_write();
        buffers.write_buffer_mut().write_range(range.offset, &data).unwrap();
        let options = OperationOptions {
            verify: false,
            ..Default::default()
        };
        let outcome = session.write(&chip, range, &buffers, options, &mut noop);
        prop_assert!(outcome.result.is_ok(), "write failed: {:?}", outcome.result);
        prop_assert_eq!(outcome.report.bytes_erased, 0);
        let mut actual = DualBuffer::new(ImageLayout::for_chip(&chip).unwrap()).unwrap();
        session
            .read(&chip, ByteRange::new(0, size as u64), &mut actual, &mut noop)
            .into_result()
            .unwrap();
        let actual = actual.read_buffer().main();
        let programmed: Vec<u8> = data
            .iter()
            .enumerate()
            .map(|(i, byte)| byte & initial[offset + i])
            .collect();
        prop_assert_eq!(&actual[..offset], &initial[..offset]);
        prop_assert_eq!(&actual[offset..offset + len], &programmed[..]);
        prop_assert_eq!(&actual[offset + len..], &initial[offset + len..]);
    }
}
