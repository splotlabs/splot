// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(in crate::validator::tests) fn clk_frame_decidable(
    first_tile_group: bool,
    immediate_output: bool,
) -> Vec<u8> {
    let mut fb = Bits::default();
    tbits! { fb; bit(u8::from(first_tile_group)), uvlc(0), uvlc(0), bit(u8::from(immediate_output)), zeros(5) }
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

pub(in crate::validator::tests) fn bridge_obu() -> Vec<u8> {
    let mut fb = Bits::default();
    tbits! { fb; uvlc(0), f(0, 3) }
    annex_b_obu(BRIDGE_HEADER, &fb.into_bytes())
}

pub(in crate::validator::tests) const LEADING_TIP_HEADER: u8 = 13 << 2;
pub(in crate::validator::tests) const REGULAR_TIP_HEADER: u8 = 14 << 2;

#[track_caller]
fn check_no_fu(data: &[u8]) {
    let r = validate(data);
    assert!(
        !r.errors().any(|d| d.rule_id.starts_with("frame-unit/")),
        "unexpected frame-unit error: {r}"
    );
}

fn rtg_flag0() -> Vec<u8> {
    let mut b = Bits::default();
    b.bit(0);
    annex_b_obu(REGULAR_TILE_GROUP_HEADER, &b.into_bytes())
}

#[test]
fn frame_unit_order_cases_1() {
    let base = seg_td_and_seq();
    let f1 = clk_frame_decidable(true, true);
    let f0 = clk_frame_decidable(false, true);
    check_err(&obus![&base, &f0], "frame-unit/first-tile-group-flag");
    for data in [
        obus![&base, &f1],
        obus![&base, &f1, &f1],
        obus![&base, &f1, &f0, &f1, &f0],
        obus![
            td_and_seq_header(0, 0, 0),
            frame_obu_direct_seq_ref(REGULAR_TILE_GROUP_HEADER, 0)
        ],
    ] {
        check_no_fu(&data);
    }
    let seq5 = td_and_frame_core_seq(FrameCoreSeq {
        num_ref_frames_minus_1: 5,
        ..FrameCoreSeq::base()
    });
    check_err(
        &obus![seq5, brt_obu(), brt_obu(), bridge_obu(), td()],
        "frame-unit/buffer-removal-timing-multiplicity",
    );
    check_ok(
        &obus![
            &base,
            brt_obu(),
            brt_obu(),
            annex_b_obu(REGULAR_SEF_HEADER, &[0x80]),
            td()
        ],
        "frame-unit/buffer-removal-timing-multiplicity",
    );
}

#[test]
fn frame_unit_order_batch_1() {
    let seq5 = td_and_frame_core_seq(FrameCoreSeq {
        num_ref_frames_minus_1: 5,
        ..FrameCoreSeq::base()
    });
    check_err(
        &obus![
            &seq5,
            brt_obu(),
            brt_obu(),
            bridge_obu(),
            bridge_obu(),
            td()
        ],
        "frame-unit/buffer-removal-timing-multiplicity",
    );
    check_err(
        &obus![&seq5, bridge_obu(), td()],
        "celu/missing-output-frame-unit",
    );
    let mut b = Bits::default();
    tbits! { b; uvlc(0), f(0, 3) }
    check_err(
        &obus![
            td(),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            annex_b_obu_with_header(&layer_obu_header(19, 0, 0, 0), &b.into_bytes()),
            annex_b_obu_with_header(&layer_obu_header(12, 0, 1, 0), &[0x80]),
            td()
        ],
        "celu/non-output-without-output",
    );
}

#[test]
fn frame_unit_order_cases_2() {
    let base = seg_td_and_seq();
    let f1 = clk_frame_decidable(true, true);
    let sef = annex_b_obu(REGULAR_SEF_HEADER, &[0x80]);
    let ci = content_interpretation_obu(0, 0, None);
    let suffix = annex_b_obu_with_header(
        &layer_obu_header(8, 0, 0, 0),
        &metadata_short_payload(0x80, 0x04, &[]),
    );
    for (data, id) in [
        (
            obus![&base, &suffix, &f1],
            "frame-unit/suffix-metadata-before-coded-frame",
        ),
        (
            obus![&base, &ci, &ci],
            "frame-unit/duplicate-content-interpretation",
        ),
        (
            obus![&base, annex_b_obu(MFH_HEADER, &[0x80]), &ci],
            "frame-unit/region-order",
        ),
        (obus![&base, &sef, rtg_flag0()], "frame-unit/sef-single-obu"),
        (
            obus![&base, &f1, rtg_flag0()],
            "frame-unit/mixed-coded-frame-types",
        ),
    ] {
        check_err(&data, id);
    }
    for data in [
        obus![&base, &sef, annex_b_obu(REGULAR_TILE_GROUP_HEADER, &[])],
        obus![&base, &f1, annex_b_obu(REGULAR_TILE_GROUP_HEADER, &[])],
        obus![&base, annex_b_obu(LEADING_SEF_HEADER, &[0x80]), &sef],
    ] {
        check_no_fu(&data);
    }
}

#[test]
fn frame_unit_order_cases_3() {
    let base = seg_td_and_seq();
    let rtip = annex_b_obu(REGULAR_TIP_HEADER, &[0x80]);
    for data in [
        obus![&base, annex_b_obu(LEADING_TIP_HEADER, &[0x80]), &rtip],
        obus![&base, &rtip, &rtip],
        obus![&base, &rtip, annex_b_obu(REGULAR_SEF_HEADER, &[0x80])],
    ] {
        check_no_fu(&data);
    }
}

#[test]
fn frame_unit_order_batch_2() {
    let base = seg_td_and_seq();
    let sef = annex_b_obu(REGULAR_SEF_HEADER, &[0x80]);
    let ci = content_interpretation_obu(0, 0, None);
    check_no_fu(&obus![
        td_and_frame_core_seq(FrameCoreSeq {
            num_ref_frames_minus_1: 5,
            ..FrameCoreSeq::base()
        }),
        bridge_obu(),
        &sef
    ]);
    check_err(
        &obus![&base, annex_b_obu(REGULAR_TIP_HEADER, &[0x80]), rtg_flag0()],
        "frame-unit/mixed-coded-frame-types",
    );
    let r = validate(&obus![
        &base,
        &sef,
        annex_b_obu_with_header(&layer_obu_header(8, 0, 0, 0), &[]),
        annex_b_obu_with_header(
            &layer_obu_header(8, 0, 0, 0),
            &metadata_short_payload(0x80, 0x04, &[])
        )
    ]);
    assert!(
        !r.diagnostics
            .iter()
            .any(|d| d.rule_id.starts_with("frame-unit/")),
        "{r}"
    );
    check_err(
        &obus![&base, &ci, &sef, &ci],
        "frame-unit/ci-not-in-first-frame-unit",
    );
    let mut ci_b = Bits::default();
    tbits! { ci_b; zeros(9), bit(1) }
    check_err(
        &obus![
            &base,
            &ci,
            &sef,
            annex_b_obu_with_header(&layer_obu_header(24, 1, 0, 0), &ci_b.into_bytes())
        ],
        "frame-unit/ci-not-in-first-frame-unit",
    );
    check_no_fu(&obus![
        &base,
        brt_obu(),
        annex_b_obu_with_header(&layer_obu_header(25, 0, 0, 0), &[0x80]),
        clk_frame_decidable(true, true)
    ]);
}

#[test]
fn frame_unit_order_cases_4() {
    let base = seg_td_and_seq();
    let f1 = clk_frame_decidable(true, true);
    check_no_fu(&obus![
        &base,
        content_interpretation_obu(0, 0, None),
        annex_b_obu(MFH_HEADER, &[0x80]),
        brt_obu(),
        &f1
    ]);
    check_err(
        &obus![&base, &f1, brt_obu(), td()],
        "frame-unit/missing-coded-frame",
    );
    let r = validate(&obus![&base, &f1, brt_obu()]);
    assert_warn(&r, "frame-unit/missing-coded-frame");
    assert_no_err(&r, "frame-unit/missing-coded-frame");
    assert_lacks(
        &validate(&obus![&base, brt_obu(), &f1]),
        "frame-unit/missing-coded-frame",
    );
}

#[test]
fn frame_unit_order_batch_3() {
    check_err(
        &obus![
            td(),
            annex_b_obu_with_header(
                &layer_obu_header(8, 0, 0, 31),
                &metadata_short_payload(0x80, 0x04, &[])
            ),
            annex_b_obu_with_header(&layer_obu_header(16, 0, 0, 31), &[])
        ],
        "obu-order/global-hls-after-metadata-suffix",
    );
    check_sec(
        &obus![
            td_and_seq_header(0, 0, 0),
            frame_obu_direct_seq_ref(CLK_HEADER, 0),
            annex_b_obu_with_header(&layer_obu_header(16, 0, 0, 0), &[])
        ],
        "obu-order/non-global-hls-before-coded-layer",
        "7.3.6",
    );
    check_ok(
        &obus![
            td_and_seq_header(0, 0, 0),
            annex_b_obu_with_header(&layer_obu_header(16, 0, 0, 0), &[]),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ],
        "obu-order/non-global-hls-before-coded-layer",
    );
    check_err(
        &obus![
            td_and_seq_header(0, 1, 1),
            annex_b_obu_with_header(&layer_obu_header(15, 0, 0, 0), &[0x80]),
            annex_b_obu_with_header(&layer_obu_header(15, 0, 0, 1), &[0x80]),
            annex_b_obu_with_header(&layer_obu_header(16, 0, 0, 0), &[])
        ],
        "obu-order/non-global-hls-before-coded-layer",
    );
}
