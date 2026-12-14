// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(in crate::validator::tests) const BRIDGE_HEADER: u8 = 0x4C;
pub(in crate::validator::tests) const RAS_HEADER: u8 = 0x54;

#[derive(Clone, Copy)]
pub(in crate::validator::tests) struct FrameCoreSeq {
    pub(in crate::validator::tests) seq_id: u32,
    pub(in crate::validator::tests) frame_width_bits_minus_1: u32,
    pub(in crate::validator::tests) frame_height_bits_minus_1: u32,
    pub(in crate::validator::tests) max_frame_width_minus_1: u32,
    pub(in crate::validator::tests) max_frame_height_minus_1: u32,
    pub(in crate::validator::tests) order_hint_bits_minus_1: u32,
    pub(in crate::validator::tests) num_ref_frames_minus_1: u32,
    pub(in crate::validator::tests) long_term_frame_id_bits: u32,
    pub(in crate::validator::tests) still_picture: bool,
    pub(in crate::validator::tests) enable_short_refresh_frame_flags: bool,
    pub(in crate::validator::tests) enable_ccso: bool,
    pub(in crate::validator::tests) film_grain_params_present: bool,
    pub(in crate::validator::tests) bounded_tile_config: bool,
    pub(in crate::validator::tests) explicit_ref_frame_map: bool,
    pub(in crate::validator::tests) enable_bru: bool,
    pub(in crate::validator::tests) max_mlayer_id: u32,
    pub(in crate::validator::tests) max_tlayer_id: u32,
}

impl FrameCoreSeq {
    pub(in crate::validator::tests) fn base() -> Self {
        Self {
            seq_id: 0,
            frame_width_bits_minus_1: 7,
            frame_height_bits_minus_1: 7,
            max_frame_width_minus_1: 15,
            max_frame_height_minus_1: 15,
            order_hint_bits_minus_1: 0,
            num_ref_frames_minus_1: 7,
            long_term_frame_id_bits: 0,
            still_picture: false,
            enable_short_refresh_frame_flags: false,
            enable_ccso: false,
            film_grain_params_present: false,
            bounded_tile_config: false,
            explicit_ref_frame_map: false,
            enable_bru: false,
            max_mlayer_id: 0,
            max_tlayer_id: 0,
        }
    }
}

pub(in crate::validator::tests) fn frame_core_seq_payload(o: FrameCoreSeq) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; uvlc(o.seq_id), zeros(6) }
    if o.bounded_tile_config {
        tbits! { b; f(22, 5), bit(0) }
    } else {
        b.f(0, 5);
    }
    tbits! { b; uvlc(0), uvlc(0), f(0, 3), bit(u8::from(o.still_picture)), f(o.max_tlayer_id, 2), f(o.max_mlayer_id, 3) }
    if o.max_mlayer_id > 0 {
        b.f(o.max_mlayer_id, ceil_log2_u32(o.max_mlayer_id + 1));
    }
    tbits! { b; bit(1), f(o.frame_width_bits_minus_1, 4), f(o.frame_height_bits_minus_1, 4),
    f(o.max_frame_width_minus_1, o.frame_width_bits_minus_1 + 1),
    f(o.max_frame_height_minus_1, o.frame_height_bits_minus_1 + 1), zeros(3) }
    if o.max_mlayer_id > 0 {
        b.bit(0);
    }
    if o.max_tlayer_id > 0 {
        b.bit(0);
    }
    tbits! { b; zeros(21), f(o.order_hint_bits_minus_1, 4), raw("01"), bit(u8::from(o.explicit_ref_frame_map)),
    bit(1), f(o.num_ref_frames_minus_1, 4), f(o.long_term_frame_id_bits, 3), zeros(16),
    bit(u8::from(o.enable_bru)), zeros(4), bit(u8::from(o.enable_short_refresh_frame_flags)),
    raw("11"), zeros(12), bit(1), zeros(10), bit(u8::from(o.enable_ccso)) }
    if o.enable_ccso {
        b.bit(0);
    }
    b.zeros(4);
    if o.bounded_tile_config {
        b.raw("10");
    } else {
        tbits! { b; bit(0), bit(u8::from(o.film_grain_params_present)) }
    }
    extensible_obu_tail(&mut b);
    b.into_bytes()
}

pub(in crate::validator::tests) fn td_and_frame_core_seq(o: FrameCoreSeq) -> Vec<u8> {
    obus![td(), annex_b_obu(0x04, &frame_core_seq_payload(o))]
}

pub(in crate::validator::tests) fn intra_structure_tail(fb: &mut Bits, col_increment_bits: u32) {
    fb.bit(1);
    fb.zeros(col_increment_bits as usize);
    tbits! { fb; f(100, 9), zeros(5) }
}

fn clk_size_override(w: u32, h: u32, col_inc: u32) -> Vec<u8> {
    let mut fb = Bits::default();
    tbits! { fb; bit(1), uvlc(0), uvlc(0), raw("01"), f(0, 1), f(w - 1, 8), f(h - 1, 8), zeros(3) }
    intra_structure_tail(&mut fb, col_inc);
    annex_b_obu(CLK_HEADER, &fb.into_bytes())
}

#[test]
fn frame_header_core_batch_1() {
    let mut bridge = Bits::default();
    tbits! { bridge; uvlc(0), f(6, 3), zeros(17) }
    let base = td_and_frame_core_seq(FrameCoreSeq::base());
    let bounded = td_and_frame_core_seq(FrameCoreSeq {
        bounded_tile_config: true,
        ..FrameCoreSeq::base()
    });
    check_cases(&[
        (
            obus![
                td_and_seq_header(0, 0, 0),
                frame_obu_direct_seq_ref(RAS_HEADER, 0)
            ],
            "frame-header/ras-requires-long-term-frame-id-bits",
            true,
        ),
        (
            obus![
                td_and_frame_core_seq(FrameCoreSeq {
                    num_ref_frames_minus_1: 5,
                    ..FrameCoreSeq::base()
                }),
                annex_b_obu(BRIDGE_HEADER, &bridge.into_bytes())
            ],
            "frame-header/bridge-ref-index-out-of-range",
            true,
        ),
        (
            obus![&base, clk_size_override(256, 8, 1)],
            "frame-header/frame-size-exceeds-sequence-max",
            true,
        ),
        (
            obus![&base, clk_size_override(16, 16, 0)],
            "frame-header/frame-size-exceeds-sequence-max",
            false,
        ),
        (
            obus![bounded, clk_size_override(256, 8, 1)],
            "frame-header/frame-size-exceeds-sequence-max",
            true,
        ),
    ]);
}

pub(in crate::validator::tests) fn frame_with_ccso_plane0(
    ccso_ext_filter: u32,
    ccso_max_band_log2: u32,
) -> Vec<u8> {
    let mut fb = Bits::default();
    tbits! { fb; bit(1), uvlc(0), uvlc(0), zeros(6) }
    intra_structure_tail(&mut fb, 0);
    tbits! { fb; raw("11"), zeros(5), f(ccso_ext_filter, 3), bit(0), f(ccso_max_band_log2, 2) }
    fb.zeros((9 * (1usize << ccso_max_band_log2)) + 10);
    annex_b_obu(CLK_HEADER, &fb.into_bytes())
}

#[test]
fn frame_header_core_batch_2() {
    let ccso = td_and_frame_core_seq(FrameCoreSeq {
        enable_ccso: true,
        ..FrameCoreSeq::base()
    });
    let mut bad_band = Bits::default();
    tbits! { bad_band; bit(1), uvlc(0), uvlc(0), zeros(6) }
    intra_structure_tail(&mut bad_band, 0);
    tbits! { bad_band; raw("111"), f(0, 2), f(7, 3), zeros(138) }
    check_cases(&[
        (
            obus![&ccso, frame_with_ccso_plane0(7, 0)],
            "frame-header/ccso-ext-filter-reserved",
            true,
        ),
        (
            obus![&ccso, frame_with_ccso_plane0(6, 0)],
            "frame-header/ccso-ext-filter-reserved",
            false,
        ),
        (
            obus![&ccso, annex_b_obu(CLK_HEADER, &bad_band.into_bytes())],
            "frame-header/ccso-max-band-out-of-range",
            true,
        ),
        (
            obus![&ccso, frame_with_ccso_plane0(0, 3)],
            "frame-header/ccso-max-band-out-of-range",
            false,
        ),
    ]);
    for data in [
        &include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/conformance/vectors/valid/syn-3frame-padded-filters-422-134x69-10bit-q150.ivf"
        ))[..],
        &include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/conformance/vectors/valid/syn-warp-globalglobal-mono-176x144-q120.ivf"
        ))[..],
        &include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/conformance/vectors/valid/syn-warp-globalglobal-420-10bit-176x144-q120.ivf"
        ))[..],
    ] {
        let r = validate(data);
        assert!(r.errors().next().is_none(), "report was: {r}");
    }
}

#[test]
fn validator_flags_frame_size_exceeds_max_when_truncated_inside_deblocking() {
    let seq = FrameCoreSeq {
        order_hint_bits_minus_1: 1,
        ..FrameCoreSeq::base()
    };
    let mut fb = Bits::default();
    tbits! { fb; bit(1), uvlc(0), uvlc(0), raw("01"), f(0, 2), f(255, 8), f(7, 8), zeros(3), raw("10"), f(100, 9), zeros(3) }
    assert_eq!(fb.bit_len(), 40);
    let r = validate(&obus![
        td_and_frame_core_seq(seq),
        annex_b_obu(CLK_HEADER, &fb.into_bytes())
    ]);
    assert_err(&r, "frame-header/frame-size-exceeds-sequence-max");
    assert_err(&r, "frame-header/truncated-frame-header");
}

#[test]
fn frame_header_core_batch_3() {
    let fg = td_and_frame_core_seq(FrameCoreSeq {
        film_grain_params_present: true,
        ..FrameCoreSeq::base()
    });
    let mut clk = Bits::default();
    tbits! { clk; bit(1), uvlc(0), uvlc(0), bit(1), zeros(5) }
    intra_structure_tail(&mut clk, 0);
    tbits! { clk; zeros(3), bit(1), zeros(11) }
    let mut sef = Bits::default();
    tbits! { sef; uvlc(0), uvlc(0), f(0, 3), raw("11"), zeros(11) }
    for (hdr, bits) in [(CLK_HEADER, clk), (REGULAR_SEF_HEADER, sef)] {
        let len = bits.bit_len() / 8;
        let mut p = bits.into_bytes();
        p.truncate(len);
        check_err(
            &obus![&fg, annex_b_obu(hdr, &p)],
            "frame-header/truncated-frame-header",
        );
    }
}

pub(in crate::validator::tests) fn sef_with_applied_grain(fgm_id: u8) -> Vec<u8> {
    let mut fb = Bits::default();
    tbits! { fb; uvlc(0), uvlc(0), f(0, 3), raw("11"), f(u32::from(fgm_id), 3), f(0xABCD, 16), bit(1) }
    annex_b_obu(REGULAR_SEF_HEADER, &fb.into_bytes())
}

#[test]
fn frame_header_core_cases_1() {
    let fg = td_and_frame_core_seq(FrameCoreSeq {
        film_grain_params_present: true,
        ..FrameCoreSeq::base()
    });
    let missing = obus![&fg, sef_with_applied_grain(5)];
    let mut bad_trail = Bits::default();
    tbits! { bad_trail; uvlc(0), uvlc(0), f(0, 3), raw("10"), f(0b101, 3) }
    check_cases(&[
        (
            missing.clone(),
            "frame-header/film-grain-model-unavailable",
            true,
        ),
        (
            obus![
                &fg,
                film_grain_obu_bytes(1 << 5, 0),
                sef_with_applied_grain(5)
            ],
            "frame-header/film-grain-model-unavailable",
            false,
        ),
        (
            obus![
                &fg,
                sef_with_applied_grain(5),
                film_grain_obu_bytes(1 << 5, 0)
            ],
            "frame-header/film-grain-model-unavailable",
            true,
        ),
        (
            obus![
                td_and_frame_core_seq(FrameCoreSeq::base()),
                annex_b_obu(REGULAR_SEF_HEADER, &bad_trail.into_bytes())
            ],
            "frame-header/sef-trailing-bits-invalid",
            true,
        ),
    ]);
    assert_no_err(
        &validate_opts(&missing, &ext_hls_empty()),
        "frame-header/film-grain-model-unavailable",
    );
}

#[test]
fn frame_header_core_batch_4() {
    let fg = td_and_frame_core_seq(FrameCoreSeq {
        film_grain_params_present: true,
        ..FrameCoreSeq::base()
    });
    let mut bad = Bits::default();
    tbits! { bad; uvlc(0), uvlc(0), f(0, 3), raw("11"), zeros(18), bit(1) }
    check_cases(&[
        (
            obus![&fg, annex_b_obu(REGULAR_SEF_HEADER, &bad.into_bytes())],
            "frame-header/sef-trailing-bits-invalid",
            true,
        ),
        (
            obus![
                td_and_frame_core_seq(FrameCoreSeq::base()),
                conformant_sef_same_triple()
            ],
            "frame-header/sef-trailing-bits-invalid",
            false,
        ),
        (
            obus![&fg, sef_with_applied_grain(0)],
            "frame-header/sef-trailing-bits-invalid",
            false,
        ),
    ]);
}

#[test]
fn validator_truncated_frame_header_silent_on_complete_and_coverage_stops() {
    let base = td_and_frame_core_seq(FrameCoreSeq::base());
    let mut fb = Bits::default();
    tbits! { fb; bit(1), uvlc(0), uvlc(0), zeros(6) }
    intra_structure_tail(&mut fb, 0);
    fb.zeros(3);
    let mut ib = Bits::default();
    tbits! { ib; bit(1), uvlc(0), uvlc(0), bit(1), zeros(13) }
    check_ok(
        &obus![&base, annex_b_obu(CLK_HEADER, &fb.into_bytes())],
        "frame-header/truncated-frame-header",
    );
    check_ok(
        &obus![&base, annex_b_obu(RTG_HEADER, &ib.into_bytes())],
        "frame-header/truncated-frame-header",
    );
    let r = validate(&obus![&base, frame_obu_mfh_ref(CLK_HEADER, 1)]);
    assert_no_err(&r, "frame-header/truncated-frame-header");
    assert_err(&r, "hls/unavailable-multi-frame-header");
}
