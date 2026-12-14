// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(crate) const OLK_HEADER: u8 = 0x14;
pub(crate) const RTG_HEADER: u8 = 0x1c;

pub(crate) fn mfh_obu_with_frame_size(w: u32, h: u32) -> Vec<u8> {
    bits_obu!(0x0C; uvlc(0), uvlc(0), bit(1), f(7, 4), f(7, 4), f(w - 1, 8), f(h - 1, 8), zeros(3), bit(1))
}
pub(crate) fn mfh_obu_without_frame_size() -> Vec<u8> {
    bits_obu!(0x0C; uvlc(0), uvlc(0), zeros(4), bit(1))
}
pub(crate) fn mfh_backed_clk_default_size(col_inc: u32) -> Vec<u8> {
    let mut fb = Bits::default();
    tbits! { fb; bit(1), uvlc(1), zeros(6) }
    intra_structure_tail(&mut fb, col_inc);
    annex_b_obu(CLK_HEADER, &fb.into_bytes())
}
pub(crate) fn mfh_backed_clk_override_size(w: u32, h: u32, col_inc: u32) -> Vec<u8> {
    let mut fb = Bits::default();
    tbits! { fb; bit(1), uvlc(1), raw("01"), f(0, 1), f(w - 1, 8), f(h - 1, 8), zeros(3) }
    intra_structure_tail(&mut fb, col_inc);
    annex_b_obu(CLK_HEADER, &fb.into_bytes())
}
pub(crate) fn clk_frame_until_tile_info(fb: &mut Bits, w: u32, h: u32, bits: (u32, u32)) {
    tbits! { fb; bit(1), uvlc(0), uvlc(0), raw("01"), f(0, 1), f(w - 1, bits.0), f(h - 1, bits.1), zeros(3) }
}
pub(crate) fn quant_seg_tail(fb: &mut Bits) {
    tbits! { fb; f(100, 9), zeros(3) }
}
pub(crate) fn ns_zero(fb: &mut Bits, n: u32) {
    fb.f(0, n.ilog2());
}

#[test]
fn frame_size_semantics_cases_1() {
    let base = td_and_frame_core_seq(FrameCoreSeq::base());
    let mut bad = complete_intra_clk_frame_header_body().drain_bits();
    bad[2] ^= 1;
    let r = validate(&obus![
        &base,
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

    let (big, ok) = (
        mfh_obu_with_frame_size(256, 8),
        mfh_obu_with_frame_size(16, 16),
    );
    let (mfh_r, frm_r) = (
        "frame-header/mfh-frame-size-exceeds-sequence-max",
        "frame-header/frame-size-exceeds-sequence-max",
    );
    macro_rules! mfh_sz {
        ($([$($p:expr),+] => ($wm:expr, $wf:expr);)*) => {
            $({
                let r = validate(&obus![$($p),+]);
                assert_err_count(&r, mfh_r, usize::from($wm));
                if $wf { assert_err(&r, frm_r); } else { assert_no_err(&r, frm_r); }
            })*
        };
    }
    mfh_sz! {
        [&base, &big, mfh_backed_clk_override_size(16, 16, 0)] => (true, false);
        [&base, &ok, mfh_backed_clk_override_size(16, 16, 0)] => (false, false);
        [&base, mfh_obu_without_frame_size(), mfh_backed_clk_override_size(16, 16, 0)] => (false, false);
        [&base, &big, mfh_backed_clk_default_size(1)] => (true, false);
        [&base, mfh_backed_clk_override_size(16, 16, 0)] => (false, false);
        [&base, &ok, mfh_backed_clk_default_size(0)] => (false, false);
        [&base, mfh_backed_clk_default_size(1)] => (false, false);
        [&base, &big, frame_obu_mfh_ref(CLK_HEADER, 1)] => (true, false);
        [&base, &ok, frame_obu_mfh_ref(CLK_HEADER, 1)] => (false, false);
        [&base, &big, mfh_backed_clk_override_size(256, 8, 1)] => (true, true);
    }
}

#[test]
fn frame_size_semantics_batch_1() {
    let mk_rtg = |idx| {
        let mut fb = Bits::default();
        tbits! { fb; bit(1), uvlc(0), uvlc(0), zeros(4), bit(1), f(idx, 3), zeros(3) }
        intra_structure_tail(&mut fb, 0);
        annex_b_obu(RTG_HEADER, &fb.into_bytes())
    };
    let mk_ras = |lt| bits_obu!(RAS_HEADER; bit(1), uvlc(0), uvlc(0), bit(0), f(1, 3), f(lt, 4));
    let mk_olk = |rf| {
        let mut fb = Bits::default();
        tbits! { fb; bit(1), uvlc(0), uvlc(0), zeros(2), f(rf, 8), zeros(3) }
        intra_structure_tail(&mut fb, 0);
        annex_b_obu(OLK_HEADER, &fb.into_bytes())
    };
    let mk_io = |flags, bits| {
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
    chk_cases! {
        "frame-header/frame-to-refresh-out-of-range" => [&s_short, mk_rtg(6)] => true, [&s_short, mk_rtg(5)] => false;
        "frame-header/ref-long-term-id-reserved" => [&s_lt, mk_ras(15)] => true, [&s_lt, mk_ras(14)] => false;
        "frame-header/refresh-frame-flags-zero-on-deferred-output" => [&s_base, mk_olk(0)] => true, [&s_base, mk_olk(1)] => false;
        "frame-header/still-picture-requires-key-frame" => [&s_still, mk_io(1, 8)] => true, [&s_still, annex_b_obu(CLK_HEADER, &clk_still.into_bytes())] => false;
        "frame-header/intra-only-refresh-all-slots" => [&s_ref2, mk_io(0b11, 2)] => true, [&s_ref2, mk_io(0b01, 2)] => false;
    }
}
