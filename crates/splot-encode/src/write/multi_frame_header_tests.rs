// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::write::test_bits::{Bits, reader_at_zero};
use crate::write::test_support::assert_write_roundtrip;
use splot_core::hls::parse_multi_frame_header;
fn parse(bytes: &[u8]) -> MultiFrameHeader {
    parse_multi_frame_header(&mut reader_at_zero(bytes)).unwrap()
}
fn round_trip(mfh: &MultiFrameHeader) {
    assert_write_roundtrip(mfh, write_multi_frame_header, parse_multi_frame_header);
}
#[test]
fn multi_frame_header_round_trips_and_rejects() {
    let mut b = Bits::default();
    crate::write::test_bits::tbits! { b; uvlc(0), uvlc(0), raw("000") }
    let minimal = parse(&b.into_bytes());
    round_trip(&minimal);
    let mut b = Bits::default();
    crate::write::test_bits::tbits! { b; uvlc(16), uvlc(16), raw("000") }
    let oor = parse(&b.into_bytes());
    assert!(!oor.seq_header_id_in_range() && !oor.mfh_id_in_range());
    round_trip(&oor);
    let mut b = Bits::default();
    crate::write::test_bits::tbits! { b; uvlc(1), uvlc(2) }
    b.bit(1);
    crate::write::test_bits::tbits! { b; f(3, 4), f(3, 4), f(15, 4), f(7, 4) }
    b.raw("11010101");
    for _ in 0..8 {
        b.f(0, 3);
    }
    let full = parse(&b.into_bytes());
    round_trip(&full);
    let mut bad_id = minimal;
    bad_id.mfh_id_minus_1 = u32::MAX;
    let mut bad_deblock = minimal;
    bad_deblock.mfh_apply_deblocking_filter[0] = true;
    let mut bad_seg = minimal;
    bad_seg.mfh_allow_seg_info_change = Some(true);
    for bad in [bad_id, bad_deblock, bad_seg] {
        let mut w = BitWriter::new();
        assert!(write_multi_frame_header(&mut w, &bad).is_err());
        assert_eq!(w.bit_len(), 0);
    }
}
