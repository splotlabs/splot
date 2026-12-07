// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

#[test]
fn validator_frame_header_copy_record_cleared_by_sef_opening_new_frame() {
    let mut data = td_and_frame_core_seq(FrameCoreSeq::base());
    data.extend(clk_first_tile_group());
    data.extend(conformant_sef_same_triple());
    let mut mismatched = complete_intra_clk_frame_header_body().drain_bits();
    mismatched[2] ^= 1;
    data.extend(clk_non_first_tile_group(&mismatched));
    let report = validate(&data);
    assert!(
        !report
            .errors()
            .any(|d| d.rule_id.starts_with("frame-header/copy-bits-")),
        "a SEF opening a new coded frame must clear the prior tile frame's record so a \
         later flag-0 tile group does not pair against it; report was: {report}"
    );
    assert_err(&report, "frame-unit/sef-single-obu");
}

pub(in crate::validator::tests) fn mfh_obu_with_frame_size(width: u32, height: u32) -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; uvlc(0), uvlc(0), bit(1), f(8 - 1, 4) }
    crate::validator::tests::fixtures::tbits! { bits; f(8 - 1, 4), f(width - 1, 8) }
    crate::validator::tests::fixtures::tbits! { bits; f(height - 1, 8), zeros(3), bit(1) }
    annex_b_obu(0x0C, &bits.into_bytes())
}

pub(in crate::validator::tests) fn mfh_obu_without_frame_size() -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; uvlc(0), uvlc(0), zeros(4), bit(1) }
    annex_b_obu(0x0C, &bits.into_bytes())
}

pub(in crate::validator::tests) fn mfh_backed_clk_default_size(col_increment_bits: u32) -> Vec<u8> {
    let mut fb = Bits::default();
    crate::validator::tests::fixtures::tbits! { fb; bit(1), uvlc(1), zeros(6) }
    intra_structure_tail(&mut fb, col_increment_bits);
    annex_b_obu(CLK_HEADER, &fb.into_bytes())
}

pub(in crate::validator::tests) fn mfh_backed_clk_override_size(
    width: u32,
    height: u32,
    col_increment_bits: u32,
) -> Vec<u8> {
    let mut fb = Bits::default();
    crate::validator::tests::fixtures::tbits! { fb; bit(1), uvlc(1), raw("01"), f(0, 1) }
    crate::validator::tests::fixtures::tbits! { fb; f(width - 1, 8), f(height - 1, 8) }
    crate::validator::tests::fixtures::tbits! { fb; zeros(3) }
    intra_structure_tail(&mut fb, col_increment_bits);
    annex_b_obu(CLK_HEADER, &fb.into_bytes())
}

#[test]
fn frame_size_semantics_cases_1() {
    {
        let data = obus![
            td_and_frame_core_seq(FrameCoreSeq::base()),
            mfh_obu_with_frame_size(256, 8),
            mfh_backed_clk_override_size(16, 16, 0)
        ];
        let report = validate(&data);
        assert_err(&report, "frame-header/mfh-frame-size-exceeds-sequence-max");
        assert_no_err(&report, "frame-header/frame-size-exceeds-sequence-max");
    }
    {
        let data = obus![
            td_and_frame_core_seq(FrameCoreSeq::base()),
            mfh_obu_with_frame_size(16, 16),
            mfh_backed_clk_override_size(16, 16, 0)
        ];
        let report = validate(&data);
        assert_no_err(&report, "frame-header/mfh-frame-size-exceeds-sequence-max");
        assert_no_err(&report, "frame-header/frame-size-exceeds-sequence-max");
    }
    {
        let data = obus![
            td_and_frame_core_seq(FrameCoreSeq::base()),
            mfh_obu_without_frame_size(),
            mfh_backed_clk_override_size(16, 16, 0)
        ];
        assert_no_err(
            &validate(&data),
            "frame-header/mfh-frame-size-exceeds-sequence-max",
        );
    }
    {
        let data = obus![
            td_and_frame_core_seq(FrameCoreSeq::base()),
            mfh_obu_with_frame_size(256, 8),
            mfh_backed_clk_default_size(1)
        ];
        let report = validate(&data);
        assert_err_count(
            &report,
            "frame-header/mfh-frame-size-exceeds-sequence-max",
            1,
        );
        assert_no_err(&report, "frame-header/frame-size-exceeds-sequence-max");
    }
    {
        let data = obus![
            td_and_frame_core_seq(FrameCoreSeq::base()),
            mfh_backed_clk_override_size(16, 16, 0)
        ];
        assert_no_err(
            &validate(&data),
            "frame-header/mfh-frame-size-exceeds-sequence-max",
        );
    }
    {
        let data = obus![
            td_and_frame_core_seq(FrameCoreSeq::base()),
            mfh_obu_with_frame_size(16, 16),
            mfh_backed_clk_default_size(0)
        ];
        assert_no_err(
            &validate(&data),
            "frame-header/frame-size-exceeds-sequence-max",
        );
    }
    {
        let data = obus![
            td_and_frame_core_seq(FrameCoreSeq::base()),
            mfh_backed_clk_default_size(1)
        ];
        assert_no_err(
            &validate(&data),
            "frame-header/frame-size-exceeds-sequence-max",
        );
    }
    {
        let data = obus![
            td_and_frame_core_seq(FrameCoreSeq::base()),
            mfh_obu_with_frame_size(256, 8),
            frame_obu_mfh_ref(CLK_HEADER, 1)
        ];
        assert_err(
            &validate(&data),
            "frame-header/mfh-frame-size-exceeds-sequence-max",
        );
    }
    {
        let data = obus![
            td_and_frame_core_seq(FrameCoreSeq::base()),
            mfh_obu_with_frame_size(16, 16),
            frame_obu_mfh_ref(CLK_HEADER, 1)
        ];
        assert_no_err(
            &validate(&data),
            "frame-header/mfh-frame-size-exceeds-sequence-max",
        );
    }
    {
        let data = obus![
            td_and_frame_core_seq(FrameCoreSeq::base()),
            mfh_obu_with_frame_size(256, 8),
            mfh_backed_clk_override_size(256, 8, 1)
        ];
        let report = validate(&data);
        assert_err(&report, "frame-header/mfh-frame-size-exceeds-sequence-max");
        assert_err(&report, "frame-header/frame-size-exceeds-sequence-max");
    }
}

pub(in crate::validator::tests) const OLK_HEADER: u8 = 0x14;
pub(in crate::validator::tests) const RTG_HEADER: u8 = 0x1c;

#[test]
fn frame_size_semantics_batch_1() {
    {
        let mut data = td_and_frame_core_seq(FrameCoreSeq {
            num_ref_frames_minus_1: 5,
            enable_short_refresh_frame_flags: true,
            ..FrameCoreSeq::base()
        });
        let mut fb = Bits::default();
        crate::validator::tests::fixtures::tbits! { fb; bit(1), uvlc(0), uvlc(0), zeros(4) }
        crate::validator::tests::fixtures::tbits! { fb; bit(1), f(6, 3), zeros(3) }
        intra_structure_tail(&mut fb, 0);
        data.extend(annex_b_obu(RTG_HEADER, &fb.into_bytes()));
        assert_err(
            &validate(&data),
            "frame-header/frame-to-refresh-out-of-range",
        );
    }
    {
        let mut data = td_and_frame_core_seq(FrameCoreSeq {
            long_term_frame_id_bits: 4,
            ..FrameCoreSeq::base()
        });
        let mut fb = Bits::default();
        crate::validator::tests::fixtures::tbits! { fb; bit(1), uvlc(0), uvlc(0), bit(0) }
        crate::validator::tests::fixtures::tbits! { fb; f(1, 3), f(15, 4) }
        data.extend(annex_b_obu(RAS_HEADER, &fb.into_bytes()));
        assert_err(&validate(&data), "frame-header/ref-long-term-id-reserved");
    }
    {
        let mut data = td_and_frame_core_seq(FrameCoreSeq::base());
        let mut fb = Bits::default();
        crate::validator::tests::fixtures::tbits! { fb; bit(1), uvlc(0), uvlc(0), zeros(13) }
        intra_structure_tail(&mut fb, 0);
        data.extend(annex_b_obu(OLK_HEADER, &fb.into_bytes()));
        assert_err(
            &validate(&data),
            "frame-header/refresh-frame-flags-zero-on-deferred-output",
        );
    }
    {
        let mut data = td_and_frame_core_seq(FrameCoreSeq {
            still_picture: true,
            ..FrameCoreSeq::base()
        });
        let mut fb = Bits::default();
        crate::validator::tests::fixtures::tbits! { fb; bit(1), uvlc(0), uvlc(0), raw("01") }
        crate::validator::tests::fixtures::tbits! { fb; zeros(2), f(1, 8), zeros(3) }
        intra_structure_tail(&mut fb, 0);
        data.extend(annex_b_obu(RTG_HEADER, &fb.into_bytes()));
        assert_err(
            &validate(&data),
            "frame-header/still-picture-requires-key-frame",
        );
    }
    {
        let mut data = td_and_frame_core_seq(FrameCoreSeq {
            num_ref_frames_minus_1: 1,
            ..FrameCoreSeq::base()
        });
        let mut fb = Bits::default();
        crate::validator::tests::fixtures::tbits! { fb; bit(1), uvlc(0), uvlc(0), raw("01") }
        crate::validator::tests::fixtures::tbits! { fb; zeros(2), f(0b11, 2), zeros(3) }
        intra_structure_tail(&mut fb, 0);
        data.extend(annex_b_obu(RTG_HEADER, &fb.into_bytes()));
        assert_err(
            &validate(&data),
            "frame-header/intra-only-refresh-all-slots",
        );
    }
    {
        let mut data = td_and_frame_core_seq(FrameCoreSeq {
            num_ref_frames_minus_1: 5,
            enable_short_refresh_frame_flags: true,
            ..FrameCoreSeq::base()
        });
        let mut fb = Bits::default();
        crate::validator::tests::fixtures::tbits! { fb; bit(1), uvlc(0), uvlc(0), zeros(4) }
        crate::validator::tests::fixtures::tbits! { fb; bit(1), f(5, 3), zeros(3) }
        intra_structure_tail(&mut fb, 0);
        data.extend(annex_b_obu(RTG_HEADER, &fb.into_bytes()));
        assert_no_err(
            &validate(&data),
            "frame-header/frame-to-refresh-out-of-range",
        );
    }
    {
        let mut data = td_and_frame_core_seq(FrameCoreSeq {
            long_term_frame_id_bits: 4,
            ..FrameCoreSeq::base()
        });
        let mut fb = Bits::default();
        crate::validator::tests::fixtures::tbits! { fb; bit(1), uvlc(0), uvlc(0), bit(0) }
        crate::validator::tests::fixtures::tbits! { fb; f(1, 3), f(14, 4) }
        data.extend(annex_b_obu(RAS_HEADER, &fb.into_bytes()));
        assert_no_err(&validate(&data), "frame-header/ref-long-term-id-reserved");
    }
    {
        let mut data = td_and_frame_core_seq(FrameCoreSeq::base());
        let mut fb = Bits::default();
        crate::validator::tests::fixtures::tbits! { fb; bit(1), uvlc(0), uvlc(0), zeros(2) }
        crate::validator::tests::fixtures::tbits! { fb; f(1, 8), zeros(3) }
        intra_structure_tail(&mut fb, 0);
        data.extend(annex_b_obu(OLK_HEADER, &fb.into_bytes()));
        assert_no_err(
            &validate(&data),
            "frame-header/refresh-frame-flags-zero-on-deferred-output",
        );
    }
    {
        let mut data = td_and_frame_core_seq(FrameCoreSeq {
            still_picture: true,
            ..FrameCoreSeq::base()
        });
        let mut fb = Bits::default();
        crate::validator::tests::fixtures::tbits! { fb; bit(1), uvlc(0), uvlc(0), bit(1) }
        crate::validator::tests::fixtures::tbits! { fb; zeros(5) }
        intra_structure_tail(&mut fb, 0);
        data.extend(annex_b_obu(CLK_HEADER, &fb.into_bytes()));
        assert_no_err(
            &validate(&data),
            "frame-header/still-picture-requires-key-frame",
        );
    }
    {
        let mut data = td_and_frame_core_seq(FrameCoreSeq {
            num_ref_frames_minus_1: 1,
            ..FrameCoreSeq::base()
        });
        let mut fb = Bits::default();
        crate::validator::tests::fixtures::tbits! { fb; bit(1), uvlc(0), uvlc(0), raw("01") }
        crate::validator::tests::fixtures::tbits! { fb; zeros(2), f(0b01, 2), zeros(3) }
        intra_structure_tail(&mut fb, 0);
        data.extend(annex_b_obu(RTG_HEADER, &fb.into_bytes()));
        assert_no_err(
            &validate(&data),
            "frame-header/intra-only-refresh-all-slots",
        );
    }
}

pub(in crate::validator::tests) fn clk_frame_until_tile_info(
    fb: &mut Bits,
    width: u32,
    height: u32,
    bits: (u32, u32),
) {
    crate::validator::tests::fixtures::tbits! { fb; bit(1), uvlc(0), uvlc(0), raw("01") }
    crate::validator::tests::fixtures::tbits! { fb; f(0, 1), f(width - 1, bits.0) }
    crate::validator::tests::fixtures::tbits! { fb; f(height - 1, bits.1), zeros(3) }
}

pub(in crate::validator::tests) fn quant_seg_tail(fb: &mut Bits) {
    crate::validator::tests::fixtures::tbits! { fb; f(100, 9), zeros(3) }
}

pub(in crate::validator::tests) fn ns_zero(fb: &mut Bits, n: u32) {
    let w = 32 - n.leading_zeros();
    fb.f(0, w - 1);
}
