// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(crate) fn clk_frame_decidable(first_tg: bool, imm: bool) -> Vec<u8> {
    let mut fb = Bits::default();
    tbits! { fb; bit(u8::from(first_tg)), uvlc(0), uvlc(0), bit(u8::from(imm)), zeros(5) }
    intra_structure_tail(&mut fb, 0);
    fb.zeros(3);
    annex_b_obu(CLK_HEADER, &fb.into_bytes())
}
pub(crate) fn seg_td_and_seq() -> Vec<u8> {
    td_and_frame_core_seq(FrameCoreSeq::base())
}
pub(crate) fn brt_obu() -> Vec<u8> {
    annex_b_obu(BRT_HEADER, &[0x80])
}
pub(crate) fn bridge_obu() -> Vec<u8> {
    bits_obu!(BRIDGE_HEADER; uvlc(0), f(0, 3))
}
pub(crate) const LEADING_TIP_HEADER: u8 = 13 << 2;
pub(crate) const REGULAR_TIP_HEADER: u8 = 14 << 2;

fn rtg0() -> Vec<u8> {
    bits_obu!(REGULAR_TILE_GROUP_HEADER; bit(0))
}
macro_rules! no_fu {
    ($([$($p:expr),+ $(,)?]);+ $(;)?) => {
        $({
            let r = validate(&obus![$($p),+]);
            assert!(!r.errors().any(|d| d.rule_id.starts_with("frame-unit/")), "unexpected frame-unit error: {r}");
        })+
    };
}

#[test]
fn frame_unit_order_cases_1() {
    let (base, f1, f0) = (
        seg_td_and_seq(),
        clk_frame_decidable(true, true),
        clk_frame_decidable(false, true),
    );
    chk!(err "frame-unit/first-tile-group-flag"; &base, &f0);
    no_fu! { [&base, &f1]; [&base, &f1, &f1]; [&base, &f1, &f0, &f1, &f0]; [td_and_seq_header(0, 0, 0), frame_obu_direct_seq_ref(REGULAR_TILE_GROUP_HEADER, 0)]; }
    let seq5 = td_and_frame_core_seq(FrameCoreSeq {
        num_ref_frames_minus_1: 5,
        ..FrameCoreSeq::base()
    });
    chk!(err "frame-unit/buffer-removal-timing-multiplicity"; seq5, brt_obu(), brt_obu(), bridge_obu(), td());
    chk!(ok "frame-unit/buffer-removal-timing-multiplicity"; &base, brt_obu(), brt_obu(), annex_b_obu(REGULAR_SEF_HEADER, &[0x80]), td());
}

#[test]
fn frame_unit_order_batch_1() {
    let seq5 = td_and_frame_core_seq(FrameCoreSeq {
        num_ref_frames_minus_1: 5,
        ..FrameCoreSeq::base()
    });
    chk!(err "frame-unit/buffer-removal-timing-multiplicity"; &seq5, brt_obu(), brt_obu(), bridge_obu(), bridge_obu(), td());
    chk!(err "celu/missing-output-frame-unit"; &seq5, bridge_obu(), td());
    chk!(err "celu/non-output-without-output"; td(), annex_b_obu(0x04, &sequence_header_payload(0, 1)), bits_obu!(layer 19, 0, 0, 0; uvlc(0), f(0, 3)), annex_b_obu_with_header(&layer_obu_header(12, 0, 1, 0), &[0x80]), td());
}

#[test]
fn frame_unit_order_cases_2() {
    let (base, f1, sef, ci, rtip, suffix) = (
        seg_td_and_seq(),
        clk_frame_decidable(true, true),
        annex_b_obu(REGULAR_SEF_HEADER, &[0x80]),
        content_interpretation_obu(0, 0, None),
        annex_b_obu(REGULAR_TIP_HEADER, &[0x80]),
        metadata_short_obu_at(0, 0x80, 0x04, &[]),
    );
    chk_cases! {
        "frame-unit/suffix-metadata-before-coded-frame" => [&base, &suffix, &f1] => true;
        "frame-unit/duplicate-content-interpretation" => [&base, &ci, &ci] => true;
        "frame-unit/region-order" => [&base, annex_b_obu(MFH_HEADER, &[0x80]), &ci] => true;
        "frame-unit/sef-single-obu" => [&base, &sef, rtg0()] => true;
        "frame-unit/mixed-coded-frame-types" => [&base, &f1, rtg0()] => true;
    }
    no_fu! {
        [&base, &sef, annex_b_obu(REGULAR_TILE_GROUP_HEADER, &[])];
        [&base, &f1, annex_b_obu(REGULAR_TILE_GROUP_HEADER, &[])];
        [&base, annex_b_obu(LEADING_SEF_HEADER, &[0x80]), &sef];
        [&base, annex_b_obu(LEADING_TIP_HEADER, &[0x80]), &rtip];
        [&base, &rtip, &rtip];
        [&base, &rtip, &sef];
    }
}

#[test]
fn a_duplicate_content_interpretation_is_an_error_at_its_second_obu() {
    let (base, ci) = (seg_td_and_seq(), content_interpretation_obu(0, 0, None));
    let report = validate(&obus![&base, &ci, &ci, clk_frame_decidable(true, true)]);
    let found: Vec<_> = report
        .diagnostics
        .iter()
        .filter(|d| d.rule_id == "frame-unit/duplicate-content-interpretation")
        .map(|d| (d.severity, d.byte_offset.map(ByteOffset::get)))
        .collect();
    let second = (base.len() + ci.len() + 1) as u64;
    assert_eq!(found, [(Severity::Error, Some(second))]);
}

#[test]
fn frame_unit_order_batch_2() {
    let (base, sef, ci) = (
        seg_td_and_seq(),
        annex_b_obu(REGULAR_SEF_HEADER, &[0x80]),
        content_interpretation_obu(0, 0, None),
    );
    no_fu! {
        [td_and_frame_core_seq(FrameCoreSeq { num_ref_frames_minus_1: 5, ..FrameCoreSeq::base() }), bridge_obu(), &sef];
        [&base, brt_obu(), annex_b_obu_with_header(&layer_obu_header(25, 0, 0, 0), &[0x80]), clk_frame_decidable(true, true)];
    }
    chk!(err "frame-unit/mixed-coded-frame-types"; &base, annex_b_obu(REGULAR_TIP_HEADER, &[0x80]), rtg0());
    let r = validate(&obus![
        &base,
        &sef,
        annex_b_obu_with_header(&layer_obu_header(8, 0, 0, 0), &[]),
        metadata_short_obu_at(0, 0x80, 0x04, &[])
    ]);
    assert!(
        !r.diagnostics
            .iter()
            .any(|d| d.rule_id.starts_with("frame-unit/")),
        "{r}"
    );
    chk!(err "frame-unit/ci-not-in-first-frame-unit"; &base, &ci, &sef, &ci);
    chk!(err "frame-unit/ci-not-in-first-frame-unit"; &base, &ci, &sef, bits_obu!(layer 24, 1, 0, 0; zeros(9), bit(1)));
}

#[test]
fn frame_unit_order_cases_4() {
    let (base, f1) = (seg_td_and_seq(), clk_frame_decidable(true, true));
    no_fu! { [&base, content_interpretation_obu(0, 0, None), annex_b_obu(MFH_HEADER, &[0x80]), brt_obu(), &f1]; }
    chk!(err "frame-unit/missing-coded-frame"; &base, &f1, brt_obu(), td());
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
    let lcr0 = annex_b_obu_with_header(&layer_obu_header(16, 0, 0, 0), &[]);
    chk!(err "obu-order/global-hls-after-metadata-suffix"; td(), metadata_short_obu_at(31, 0x80, 0x04, &[]), annex_b_obu_with_header(&layer_obu_header(16, 0, 0, 31), &[]));
    chk!(sec "obu-order/non-global-hls-before-coded-layer", "7.3.6"; td_and_seq_header(0, 0, 0), frame_obu_direct_seq_ref(CLK_HEADER, 0), &lcr0);
    chk!(ok "obu-order/non-global-hls-before-coded-layer"; td_and_seq_header(0, 0, 0), &lcr0, frame_obu_direct_seq_ref(CLK_HEADER, 0));
    chk!(err "obu-order/non-global-hls-before-coded-layer"; td_and_seq_header(0, 1, 1), annex_b_obu_with_header(&layer_obu_header(15, 0, 0, 0), &[0x80]), annex_b_obu_with_header(&layer_obu_header(15, 0, 0, 1), &[0x80]), &lcr0);
}
