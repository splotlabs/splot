// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(in crate::validator::tests) fn clk_frame_decidable(
    first_tile_group: bool,
    immediate_output: bool,
) -> Vec<u8> {
    let mut fb = Bits::default();
    crate::validator::tests::fixtures::tbits! { fb; bit(u8::from(first_tile_group)), uvlc(0) }
    crate::validator::tests::fixtures::tbits! { fb; uvlc(0), bit(u8::from(immediate_output)) }
    crate::validator::tests::fixtures::tbits! { fb; zeros(5) }
    intra_structure_tail(&mut fb, 0);
    fb.zeros(3);
    annex_b_obu(CLK_HEADER, &fb.into_bytes())
}

pub(in crate::validator::tests) fn seg_td_and_seq() -> Vec<u8> {
    td_and_frame_core_seq(FrameCoreSeq::base())
}

pub(in crate::validator::tests) fn brt_obu() -> Vec<u8> {
    annex_b_obu(BRT_HEADER, &[0x80])
}

#[test]
fn frame_unit_order_cases_1() {
    {
        let data = obus![seg_td_and_seq(), clk_frame_decidable(false, true)];
        assert_err(&validate(&data), "frame-unit/first-tile-group-flag");
    }
    {
        let data = obus![seg_td_and_seq(), clk_frame_decidable(true, true)];
        let report = validate(&data);
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("frame-unit/")),
            "report was: {report}"
        );
    }
    {
        let data = obus![
            seg_td_and_seq(),
            clk_frame_decidable(true, true),
            clk_frame_decidable(true, true)
        ];
        let report = validate(&data);
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("frame-unit/")),
            "two back-to-back flag-1 units must split silently; report was: {report}"
        );
    }
    {
        let data = obus![
            seg_td_and_seq(),
            clk_frame_decidable(true, true),
            clk_frame_decidable(false, true),
            clk_frame_decidable(true, true),
            clk_frame_decidable(false, true)
        ];
        let report = validate(&data);
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("frame-unit/")),
            "two back-to-back 1-then-0 units must be silent; report was: {report}"
        );
    }
    {
        let data = obus![
            td_and_seq_header(0, 0, 0),
            frame_obu_direct_seq_ref(REGULAR_TILE_GROUP_HEADER, 0)
        ];
        let report = validate(&data);
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("frame-unit/")),
            "an undecidable unit must be silent; report was: {report}"
        );
    }
    {
        let data = obus![
            td_and_frame_core_seq(FrameCoreSeq {
                num_ref_frames_minus_1: 5,
                ..FrameCoreSeq::base()
            }),
            brt_obu(),
            brt_obu(),
            bridge_obu(),
            temporal_delimiter_obu()
        ];
        assert_err(
            &validate(&data),
            "frame-unit/buffer-removal-timing-multiplicity",
        );
    }
    {
        let data = obus![
            seg_td_and_seq(),
            brt_obu(),
            brt_obu(),
            annex_b_obu(REGULAR_SEF_HEADER, &[0x80]),
            temporal_delimiter_obu()
        ];
        assert_no_err(
            &validate(&data),
            "frame-unit/buffer-removal-timing-multiplicity",
        );
    }
}

pub(in crate::validator::tests) fn bridge_obu() -> Vec<u8> {
    let mut fb = Bits::default();
    crate::validator::tests::fixtures::tbits! { fb; uvlc(0), f(0, 3) }
    annex_b_obu(BRIDGE_HEADER, &fb.into_bytes())
}

#[test]
fn frame_unit_order_batch_1() {
    {
        let data = obus![
            td_and_frame_core_seq(FrameCoreSeq {
                num_ref_frames_minus_1: 5,
                ..FrameCoreSeq::base()
            }),
            brt_obu(),
            brt_obu(),
            bridge_obu(),
            bridge_obu(),
            temporal_delimiter_obu()
        ];
        assert_err(
            &validate(&data),
            "frame-unit/buffer-removal-timing-multiplicity",
        );
    }
    {
        let data = obus![
            td_and_frame_core_seq(FrameCoreSeq {
                num_ref_frames_minus_1: 5,
                ..FrameCoreSeq::base()
            }),
            bridge_obu(),
            temporal_delimiter_obu()
        ];
        assert_err(&validate(&data), "celu/missing-output-frame-unit");
    }
    {
        let mut data = temporal_delimiter_obu();
        data.extend(annex_b_obu(0x04, &sequence_header_payload(0, 1)));
        let mut bridge = Bits::default();
        crate::validator::tests::fixtures::tbits! { bridge; uvlc(0), f(0, 3) }
        data.extend(annex_b_obu_with_header(
            &layer_obu_header(19, 0, 0, 0),
            &bridge.into_bytes(),
        ));
        data.extend(annex_b_obu_with_header(
            &layer_obu_header(12, 0, 1, 0),
            &[0x80],
        ));
        data.extend(temporal_delimiter_obu());
        assert_err(&validate(&data), "celu/non-output-without-output");
    }
}

#[test]
fn frame_unit_order_cases_2() {
    {
        let mut data = seg_td_and_seq();
        let suffix_meta = metadata_short_payload(0x80, 0x04, &[]);
        data.extend(annex_b_obu_with_header(
            &layer_obu_header(8, 0, 0, 0),
            &suffix_meta,
        ));
        data.extend(clk_frame_decidable(true, true));
        assert_err(
            &validate(&data),
            "frame-unit/suffix-metadata-before-coded-frame",
        );
    }
    {
        let data = obus![
            seg_td_and_seq(),
            content_interpretation_obu(0, 0, None),
            content_interpretation_obu(0, 0, None)
        ];
        assert_err(
            &validate(&data),
            "frame-unit/duplicate-content-interpretation",
        );
    }
    {
        let data = obus![
            seg_td_and_seq(),
            annex_b_obu(MFH_HEADER, &[0x80]),
            content_interpretation_obu(0, 0, None)
        ];
        assert_err(&validate(&data), "frame-unit/region-order");
    }
    {
        let mut data = seg_td_and_seq();
        data.extend(annex_b_obu(REGULAR_SEF_HEADER, &[0x80]));
        let mut rtg = Bits::default();
        rtg.bit(0);
        data.extend(annex_b_obu(REGULAR_TILE_GROUP_HEADER, &rtg.into_bytes()));
        assert_err(&validate(&data), "frame-unit/sef-single-obu");
    }
    {
        let data = obus![
            seg_td_and_seq(),
            annex_b_obu(REGULAR_SEF_HEADER, &[0x80]),
            annex_b_obu(REGULAR_TILE_GROUP_HEADER, &[])
        ];
        let report = validate(&data);
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("frame-unit/")),
            "an unreadable tile delimiter after a SEF is undecidable and must not fire \
         sef-single-obu; report was: {report}"
        );
    }
    {
        let data = obus![
            seg_td_and_seq(),
            clk_frame_decidable(true, true),
            annex_b_obu(REGULAR_TILE_GROUP_HEADER, &[])
        ];
        let report = validate(&data);
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("frame-unit/")),
            "an unreadable tile delimiter after a different-type coded frame is undecidable \
         and must not fire mixed-coded-frame-types; report was: {report}"
        );
    }
    {
        let data = obus![
            seg_td_and_seq(),
            annex_b_obu(LEADING_SEF_HEADER, &[0x80]),
            annex_b_obu(REGULAR_SEF_HEADER, &[0x80])
        ];
        let report = validate(&data);
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("frame-unit/")),
            "two back-to-back SEF units must split silently; report was: {report}"
        );
    }
    {
        let mut data = seg_td_and_seq();
        data.extend(clk_frame_decidable(true, true));
        let mut rtg = Bits::default();
        rtg.bit(0);
        data.extend(annex_b_obu(REGULAR_TILE_GROUP_HEADER, &rtg.into_bytes()));
        assert_err(&validate(&data), "frame-unit/mixed-coded-frame-types");
    }
}

pub(in crate::validator::tests) const LEADING_TIP_HEADER: u8 = 13 << 2;
pub(in crate::validator::tests) const REGULAR_TIP_HEADER: u8 = 14 << 2;

#[test]
fn frame_unit_order_cases_3() {
    {
        let data = obus![
            seg_td_and_seq(),
            annex_b_obu(LEADING_TIP_HEADER, &[0x80]),
            annex_b_obu(REGULAR_TIP_HEADER, &[0x80])
        ];
        let report = validate(&data);
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("frame-unit/")),
            "a different no-delimiter frame type after a completed coded frame must split \
         silently, not fire mixed-coded-frame-types; report was: {report}"
        );
    }
    {
        let data = obus![
            seg_td_and_seq(),
            annex_b_obu(REGULAR_TIP_HEADER, &[0x80]),
            annex_b_obu(REGULAR_TIP_HEADER, &[0x80])
        ];
        let report = validate(&data);
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("frame-unit/")),
            "a same-type no-delimiter continuation is undecidable and must be silent (no \
         mixed-types false positive); report was: {report}"
        );
    }
    {
        let data = obus![
            seg_td_and_seq(),
            annex_b_obu(REGULAR_TIP_HEADER, &[0x80]),
            annex_b_obu(REGULAR_SEF_HEADER, &[0x80])
        ];
        let report = validate(&data);
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("frame-unit/")),
            "a SEF after a completed TIP coded frame must split silently (no \
         sef-single-obu / mixed-coded-frame-types); report was: {report}"
        );
    }
}

#[test]
fn frame_unit_order_batch_2() {
    {
        let data = obus![
            td_and_frame_core_seq(FrameCoreSeq {
                num_ref_frames_minus_1: 5,
                ..FrameCoreSeq::base()
            }),
            bridge_obu(),
            annex_b_obu(REGULAR_SEF_HEADER, &[0x80])
        ];
        let report = validate(&data);
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("frame-unit/")),
            "a SEF after a completed bridge coded frame must split silently (no \
         sef-single-obu / mixed-coded-frame-types); report was: {report}"
        );
    }
    {
        let mut data = seg_td_and_seq();
        data.extend(annex_b_obu(REGULAR_TIP_HEADER, &[0x80]));
        let mut rtg = Bits::default();
        rtg.bit(0);
        data.extend(annex_b_obu(REGULAR_TILE_GROUP_HEADER, &rtg.into_bytes()));
        assert_err(&validate(&data), "frame-unit/mixed-coded-frame-types");
    }
    {
        let mut data = seg_td_and_seq();
        data.extend(annex_b_obu(REGULAR_SEF_HEADER, &[0x80]));
        data.extend(annex_b_obu_with_header(&layer_obu_header(8, 0, 0, 0), &[]));
        let suffix_meta = metadata_short_payload(0x80, 0x04, &[]);
        data.extend(annex_b_obu_with_header(
            &layer_obu_header(8, 0, 0, 0),
            &suffix_meta,
        ));
        let report = validate(&data);
        assert!(
            !report
                .diagnostics
                .iter()
                .any(|d| d.rule_id.starts_with("frame-unit/")),
            "an unreadable-suffix metadata after a coded frame must keep the unit intact \
         (region-blind), not cascade a missing-coded-frame finding; report was: {report}"
        );
    }
    {
        let data = obus![
            seg_td_and_seq(),
            content_interpretation_obu(0, 0, None),
            annex_b_obu(REGULAR_SEF_HEADER, &[0x80]),
            content_interpretation_obu(0, 0, None)
        ];
        assert_err(&validate(&data), "frame-unit/ci-not-in-first-frame-unit");
    }
    {
        let mut data = seg_td_and_seq();
        data.extend(content_interpretation_obu(0, 0, None));
        data.extend(annex_b_obu(REGULAR_SEF_HEADER, &[0x80]));
        let mut ci_bits = Bits::default();
        crate::validator::tests::fixtures::tbits! { ci_bits; zeros(9), bit(1) }
        data.extend(annex_b_obu_with_header(
            &layer_obu_header(24, 1, 0, 0),
            &ci_bits.into_bytes(),
        ));
        assert_err(&validate(&data), "frame-unit/ci-not-in-first-frame-unit");
    }
    {
        let data = obus![
            seg_td_and_seq(),
            brt_obu(),
            annex_b_obu_with_header(&layer_obu_header(25, 0, 0, 0), &[0x80],),
            clk_frame_decidable(true, true)
        ];
        let report = validate(&data);
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("frame-unit/")),
            "padding is position-free; report was: {report}"
        );
    }
}

#[test]
fn frame_unit_order_cases_4() {
    {
        let data = obus![
            seg_td_and_seq(),
            content_interpretation_obu(0, 0, None),
            annex_b_obu(MFH_HEADER, &[0x80]),
            brt_obu(),
            clk_frame_decidable(true, true)
        ];
        let report = validate(&data);
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("frame-unit/")),
            "report was: {report}"
        );
    }
    {
        let data = obus![
            seg_td_and_seq(),
            clk_frame_decidable(true, true),
            brt_obu(),
            temporal_delimiter_obu()
        ];
        assert_err(&validate(&data), "frame-unit/missing-coded-frame");
    }
    {
        let data = obus![seg_td_and_seq(), clk_frame_decidable(true, true), brt_obu()];
        let report = validate(&data);
        assert_warn(&report, "frame-unit/missing-coded-frame");
        assert_no_err(&report, "frame-unit/missing-coded-frame");
    }
    {
        let data = obus![seg_td_and_seq(), brt_obu(), clk_frame_decidable(true, true)];
        assert_lacks(&validate(&data), "frame-unit/missing-coded-frame");
    }
}

#[test]
fn frame_unit_order_batch_3() {
    {
        let mut data = temporal_delimiter_obu();
        let suffix_meta = metadata_short_payload(0x80, 0x04, &[]);
        data.extend(annex_b_obu_with_header(
            &layer_obu_header(8, 0, 0, 31),
            &suffix_meta,
        ));
        data.extend(annex_b_obu_with_header(
            &layer_obu_header(16, 0, 0, 31),
            &[],
        ));
        assert_err(
            &validate(&data),
            "obu-order/global-hls-after-metadata-suffix",
        );
    }
    {
        let data = obus![
            td_and_seq_header(0, 0, 0),
            frame_obu_direct_seq_ref(CLK_HEADER, 0),
            annex_b_obu_with_header(&layer_obu_header(16, 0, 0, 0), &[])
        ];
        assert_err_sec(
            &validate(&data),
            "obu-order/non-global-hls-before-coded-layer",
            "7.3.6",
        );
    }
    {
        let data = obus![
            td_and_seq_header(0, 0, 0),
            annex_b_obu_with_header(&layer_obu_header(16, 0, 0, 0), &[]),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ];
        assert_no_err(
            &validate(&data),
            "obu-order/non-global-hls-before-coded-layer",
        );
    }
    {
        let data = obus![
            td_and_seq_header(0, 1, 1),
            annex_b_obu_with_header(&layer_obu_header(15, 0, 0, 0), &[0x80],),
            annex_b_obu_with_header(&layer_obu_header(15, 0, 0, 1), &[0x80],),
            annex_b_obu_with_header(&layer_obu_header(16, 0, 0, 0), &[])
        ];
        assert_err(
            &validate(&data),
            "obu-order/non-global-hls-before-coded-layer",
        );
    }
}
