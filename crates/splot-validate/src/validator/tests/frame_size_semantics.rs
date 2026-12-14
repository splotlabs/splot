// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(in crate::validator::tests) const OLK_HEADER: u8 = 0x14;
pub(in crate::validator::tests) const RTG_HEADER: u8 = 0x1c;

pub(in crate::validator::tests) fn mfh_obu_with_frame_size(width: u32, height: u32) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; uvlc(0), uvlc(0), bit(1), f(7, 4), f(7, 4), f(width - 1, 8), f(height - 1, 8), zeros(3), bit(1) }
    annex_b_obu(0x0C, &b.into_bytes())
}

pub(in crate::validator::tests) fn mfh_obu_without_frame_size() -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; uvlc(0), uvlc(0), zeros(4), bit(1) }
    annex_b_obu(0x0C, &b.into_bytes())
}

pub(in crate::validator::tests) fn mfh_backed_clk_default_size(col_increment_bits: u32) -> Vec<u8> {
    let mut fb = Bits::default();
    tbits! { fb; bit(1), uvlc(1), zeros(6) }
    intra_structure_tail(&mut fb, col_increment_bits);
    annex_b_obu(CLK_HEADER, &fb.into_bytes())
}

pub(in crate::validator::tests) fn mfh_backed_clk_override_size(
    width: u32,
    height: u32,
    col_increment_bits: u32,
) -> Vec<u8> {
    let mut fb = Bits::default();
    tbits! { fb; bit(1), uvlc(1), raw("01"), f(0, 1), f(width - 1, 8), f(height - 1, 8), zeros(3) }
    intra_structure_tail(&mut fb, col_increment_bits);
    annex_b_obu(CLK_HEADER, &fb.into_bytes())
}

pub(in crate::validator::tests) fn clk_frame_until_tile_info(
    fb: &mut Bits,
    width: u32,
    height: u32,
    bits: (u32, u32),
) {
    tbits! { fb; bit(1), uvlc(0), uvlc(0), raw("01"), f(0, 1), f(width - 1, bits.0), f(height - 1, bits.1), zeros(3) }
}

pub(in crate::validator::tests) fn quant_seg_tail(fb: &mut Bits) {
    tbits! { fb; f(100, 9), zeros(3) }
}

pub(in crate::validator::tests) fn ns_zero(fb: &mut Bits, n: u32) {
    fb.f(0, n.ilog2());
}

#[test]
fn validator_frame_header_copy_record_cleared_by_sef_opening_new_frame() {
    let mut bad = complete_intra_clk_frame_header_body().drain_bits();
    bad[2] ^= 1;
    let r = validate(&obus![
        td_and_frame_core_seq(FrameCoreSeq::base()),
        clk_first_tile_group(),
        conformant_sef_same_triple(),
        clk_non_first_tile_group(&bad)
    ]);
    assert!(
        !r.errors()
            .any(|d| d.rule_id.starts_with("frame-header/copy-bits-")),
        "{r}"
    );
    assert_err(&r, "frame-unit/sef-single-obu");
}

#[test]
fn frame_size_semantics_cases_1() {
    let base = td_and_frame_core_seq(FrameCoreSeq::base());
    let mfh_big = mfh_obu_with_frame_size(256, 8);
    let mfh_ok = mfh_obu_with_frame_size(16, 16);
    let mfh_r = "frame-header/mfh-frame-size-exceeds-sequence-max";
    let frm_r = "frame-header/frame-size-exceeds-sequence-max";
    for (data, want_mfh, want_frm) in [
        (
            obus![&base, &mfh_big, mfh_backed_clk_override_size(16, 16, 0)],
            true,
            false,
        ),
        (
            obus![&base, &mfh_ok, mfh_backed_clk_override_size(16, 16, 0)],
            false,
            false,
        ),
        (
            obus![
                &base,
                mfh_obu_without_frame_size(),
                mfh_backed_clk_override_size(16, 16, 0)
            ],
            false,
            false,
        ),
        (
            obus![&base, &mfh_big, mfh_backed_clk_default_size(1)],
            true,
            false,
        ),
        (
            obus![&base, mfh_backed_clk_override_size(16, 16, 0)],
            false,
            false,
        ),
        (
            obus![&base, &mfh_ok, mfh_backed_clk_default_size(0)],
            false,
            false,
        ),
        (obus![&base, mfh_backed_clk_default_size(1)], false, false),
        (
            obus![&base, &mfh_big, frame_obu_mfh_ref(CLK_HEADER, 1)],
            true,
            false,
        ),
        (
            obus![&base, &mfh_ok, frame_obu_mfh_ref(CLK_HEADER, 1)],
            false,
            false,
        ),
        (
            obus![&base, &mfh_big, mfh_backed_clk_override_size(256, 8, 1)],
            true,
            true,
        ),
    ] {
        let r = validate(&data);
        assert_err_count(&r, mfh_r, usize::from(want_mfh));
        if want_frm {
            assert_err(&r, frm_r);
        } else {
            assert_no_err(&r, frm_r);
        }
    }
}

#[test]
fn frame_size_semantics_batch_1() {
    let mk_rtg_refresh = |idx| {
        let mut fb = Bits::default();
        tbits! { fb; bit(1), uvlc(0), uvlc(0), zeros(4), bit(1), f(idx, 3), zeros(3) }
        intra_structure_tail(&mut fb, 0);
        annex_b_obu(RTG_HEADER, &fb.into_bytes())
    };
    let mk_ras_lt = |lt| {
        let mut fb = Bits::default();
        tbits! { fb; bit(1), uvlc(0), uvlc(0), bit(0), f(1, 3), f(lt, 4) }
        annex_b_obu(RAS_HEADER, &fb.into_bytes())
    };
    let mk_olk = |refresh| {
        let mut fb = Bits::default();
        tbits! { fb; bit(1), uvlc(0), uvlc(0), zeros(2), f(refresh, 8), zeros(3) }
        intra_structure_tail(&mut fb, 0);
        annex_b_obu(OLK_HEADER, &fb.into_bytes())
    };
    let mk_intra_only = |flags, bits| {
        let mut fb = Bits::default();
        tbits! { fb; bit(1), uvlc(0), uvlc(0), raw("01"), zeros(2), f(flags, bits), zeros(3) }
        intra_structure_tail(&mut fb, 0);
        annex_b_obu(RTG_HEADER, &fb.into_bytes())
    };
    let mut clk_still = Bits::default();
    tbits! { clk_still; bit(1), uvlc(0), uvlc(0), bit(1), zeros(5) }
    intra_structure_tail(&mut clk_still, 0);

    let s_short = td_and_frame_core_seq(FrameCoreSeq {
        num_ref_frames_minus_1: 5,
        enable_short_refresh_frame_flags: true,
        ..FrameCoreSeq::base()
    });
    let s_lt = td_and_frame_core_seq(FrameCoreSeq {
        long_term_frame_id_bits: 4,
        ..FrameCoreSeq::base()
    });
    let s_base = td_and_frame_core_seq(FrameCoreSeq::base());
    let s_still = td_and_frame_core_seq(FrameCoreSeq {
        still_picture: true,
        ..FrameCoreSeq::base()
    });
    let s_ref2 = td_and_frame_core_seq(FrameCoreSeq {
        num_ref_frames_minus_1: 1,
        ..FrameCoreSeq::base()
    });

    check_cases(&[
        (
            obus![&s_short, mk_rtg_refresh(6)],
            "frame-header/frame-to-refresh-out-of-range",
            true,
        ),
        (
            obus![&s_short, mk_rtg_refresh(5)],
            "frame-header/frame-to-refresh-out-of-range",
            false,
        ),
        (
            obus![&s_lt, mk_ras_lt(15)],
            "frame-header/ref-long-term-id-reserved",
            true,
        ),
        (
            obus![&s_lt, mk_ras_lt(14)],
            "frame-header/ref-long-term-id-reserved",
            false,
        ),
        (
            obus![&s_base, mk_olk(0)],
            "frame-header/refresh-frame-flags-zero-on-deferred-output",
            true,
        ),
        (
            obus![&s_base, mk_olk(1)],
            "frame-header/refresh-frame-flags-zero-on-deferred-output",
            false,
        ),
        (
            obus![&s_still, mk_intra_only(1, 8)],
            "frame-header/still-picture-requires-key-frame",
            true,
        ),
        (
            obus![&s_still, annex_b_obu(CLK_HEADER, &clk_still.into_bytes())],
            "frame-header/still-picture-requires-key-frame",
            false,
        ),
        (
            obus![&s_ref2, mk_intra_only(0b11, 2)],
            "frame-header/intra-only-refresh-all-slots",
            true,
        ),
        (
            obus![&s_ref2, mk_intra_only(0b01, 2)],
            "frame-header/intra-only-refresh-all-slots",
            false,
        ),
    ]);
}
