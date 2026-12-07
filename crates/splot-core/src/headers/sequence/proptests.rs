// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use proptest::prelude::*;

proptest! {
    #[test]
    fn parse_sequence_header_general_never_panics(
        data in proptest::collection::vec(any::<u8>(), 0..128),
    ) {
        let mut reader = BitReader::new(&data, ByteOffset::new(0));
        let _ = parse_sequence_header_general(&mut reader);
    }
    #[test]
    fn parse_sequence_header_never_panics(
        data in proptest::collection::vec(any::<u8>(), 0..256),
    ) {
        let mut reader = BitReader::new(&data, ByteOffset::new(0));
        let _ = parse_sequence_header(&mut reader);
    }
    #[test]
    fn parse_timing_info_never_panics(
        data in proptest::collection::vec(any::<u8>(), 0..64),
    ) {
        let mut reader = BitReader::new(&data, ByteOffset::new(0));
        let _ = parse_timing_info(&mut reader);
    }
}
