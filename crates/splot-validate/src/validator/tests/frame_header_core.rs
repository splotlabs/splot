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
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; uvlc(o.seq_id), zeros(6) }
    if o.bounded_tile_config {
        crate::validator::tests::fixtures::tbits! { bits; f(22, 5), bit(0) }
    } else {
        bits.f(0, 5);
    }
    crate::validator::tests::fixtures::tbits! { bits; uvlc(0), uvlc(0), f(0, 3) }
    crate::validator::tests::fixtures::tbits! { bits; bit(u8::from(o.still_picture)) }
    crate::validator::tests::fixtures::tbits! { bits; f(o.max_tlayer_id, 2) }
    crate::validator::tests::fixtures::tbits! { bits; f(o.max_mlayer_id, 3) }
    if o.max_mlayer_id > 0 {
        bits.f(o.max_mlayer_id, ceil_log2_u32(o.max_mlayer_id + 1));
    }
    crate::validator::tests::fixtures::tbits! { bits; bit(1) }
    crate::validator::tests::fixtures::tbits! { bits; f(o.frame_width_bits_minus_1, 4) }
    crate::validator::tests::fixtures::tbits! { bits; f(o.frame_height_bits_minus_1, 4) }
    crate::validator::tests::fixtures::tbits! { bits; f(o.max_frame_width_minus_1, o.frame_width_bits_minus_1 + 1) }
    crate::validator::tests::fixtures::tbits! { bits; f(o.max_frame_height_minus_1, o.frame_height_bits_minus_1 + 1) }
    crate::validator::tests::fixtures::tbits! { bits; zeros(3) }
    if o.max_mlayer_id > 0 {
        bits.bit(0);
    }
    if o.max_tlayer_id > 0 {
        bits.bit(0);
    }
    crate::validator::tests::fixtures::tbits! { bits; zeros(21) }
    crate::validator::tests::fixtures::tbits! { bits; f(o.order_hint_bits_minus_1, 4) }
    crate::validator::tests::fixtures::tbits! { bits; raw("01") }
    crate::validator::tests::fixtures::tbits! { bits; bit(u8::from(o.explicit_ref_frame_map)) }
    crate::validator::tests::fixtures::tbits! { bits; bit(1), f(o.num_ref_frames_minus_1, 4) }
    crate::validator::tests::fixtures::tbits! { bits; f(o.long_term_frame_id_bits, 3) }
    crate::validator::tests::fixtures::tbits! { bits; zeros(16), bit(u8::from(o.enable_bru)) }
    crate::validator::tests::fixtures::tbits! { bits; zeros(4) }
    crate::validator::tests::fixtures::tbits! { bits; bit(u8::from(o.enable_short_refresh_frame_flags)) }
    crate::validator::tests::fixtures::tbits! { bits; raw("11"), zeros(12), bit(1), zeros(10) }
    crate::validator::tests::fixtures::tbits! { bits; bit(u8::from(o.enable_ccso)) }
    if o.enable_ccso {
        bits.bit(0);
    }
    bits.zeros(4);
    if o.bounded_tile_config {
        bits.raw("10");
        extensible_obu_tail(&mut bits);
        return bits.into_bytes();
    }
    crate::validator::tests::fixtures::tbits! { bits; bit(0) }
    crate::validator::tests::fixtures::tbits! { bits; bit(u8::from(o.film_grain_params_present)) }
    extensible_obu_tail(&mut bits);
    bits.into_bytes()
}

pub(in crate::validator::tests) fn td_and_frame_core_seq(o: FrameCoreSeq) -> Vec<u8> {
    obus![
        temporal_delimiter_obu(),
        annex_b_obu(0x04, &frame_core_seq_payload(o))
    ]
}

pub(in crate::validator::tests) fn intra_structure_tail(fb: &mut Bits, col_increment_bits: u32) {
    fb.bit(1);
    for _ in 0..col_increment_bits {
        fb.bit(0);
    }
    crate::validator::tests::fixtures::tbits! { fb; f(100, 9), zeros(5) }
}

#[test]
fn frame_header_core_batch_1() {
    {
        let data = obus![
            td_and_seq_header(0, 0, 0),
            frame_obu_direct_seq_ref(RAS_HEADER, 0)
        ];
        assert_err(
            &validate(&data),
            "frame-header/ras-requires-long-term-frame-id-bits",
        );
    }
    {
        let mut data = td_and_frame_core_seq(FrameCoreSeq {
            num_ref_frames_minus_1: 5,
            ..FrameCoreSeq::base()
        });
        let mut fb = Bits::default();
        crate::validator::tests::fixtures::tbits! { fb; uvlc(0), f(6, 3), zeros(17) }
        data.extend(annex_b_obu(BRIDGE_HEADER, &fb.into_bytes()));
        assert_err(
            &validate(&data),
            "frame-header/bridge-ref-index-out-of-range",
        );
    }
    {
        let mut data = td_and_frame_core_seq(FrameCoreSeq::base());
        let mut fb = Bits::default();
        crate::validator::tests::fixtures::tbits! { fb; bit(1), uvlc(0), uvlc(0), raw("01") }
        crate::validator::tests::fixtures::tbits! { fb; f(0, 1), f(256 - 1, 8), f(8 - 1, 8) }
        crate::validator::tests::fixtures::tbits! { fb; zeros(3) }
        intra_structure_tail(&mut fb, 1);
        data.extend(annex_b_obu(CLK_HEADER, &fb.into_bytes()));
        assert_err(
            &validate(&data),
            "frame-header/frame-size-exceeds-sequence-max",
        );
    }
    {
        let mut data = td_and_frame_core_seq(FrameCoreSeq::base());
        let mut fb = Bits::default();
        crate::validator::tests::fixtures::tbits! { fb; bit(1), uvlc(0), uvlc(0), raw("01") }
        crate::validator::tests::fixtures::tbits! { fb; f(0, 1), f(16 - 1, 8), f(16 - 1, 8) }
        crate::validator::tests::fixtures::tbits! { fb; zeros(3) }
        intra_structure_tail(&mut fb, 0);
        data.extend(annex_b_obu(CLK_HEADER, &fb.into_bytes()));
        assert_no_err(
            &validate(&data),
            "frame-header/frame-size-exceeds-sequence-max",
        );
    }
    {
        let mut data = td_and_frame_core_seq(FrameCoreSeq {
            bounded_tile_config: true,
            ..FrameCoreSeq::base()
        });
        let mut fb = Bits::default();
        crate::validator::tests::fixtures::tbits! { fb; bit(1), uvlc(0), uvlc(0), raw("01") }
        crate::validator::tests::fixtures::tbits! { fb; f(0, 1), f(256 - 1, 8), f(8 - 1, 8) }
        crate::validator::tests::fixtures::tbits! { fb; zeros(3) }
        intra_structure_tail(&mut fb, 1);
        data.extend(annex_b_obu(CLK_HEADER, &fb.into_bytes()));
        assert_err(
            &validate(&data),
            "frame-header/frame-size-exceeds-sequence-max",
        );
    }
}

pub(in crate::validator::tests) fn frame_with_ccso_plane0(
    ccso_ext_filter: u32,
    ccso_max_band_log2: u32,
) -> Vec<u8> {
    let mut fb = Bits::default();
    crate::validator::tests::fixtures::tbits! { fb; bit(1), uvlc(0), uvlc(0), zeros(6) }
    intra_structure_tail(&mut fb, 0);
    crate::validator::tests::fixtures::tbits! { fb; raw("11"), zeros(5) }
    crate::validator::tests::fixtures::tbits! { fb; f(ccso_ext_filter, 3), bit(0) }
    crate::validator::tests::fixtures::tbits! { fb; f(ccso_max_band_log2, 2) }
    let max_band = 1u32 << ccso_max_band_log2;
    for _ in 0..(3 * 3 * max_band) {
        fb.bit(0);
    }
    fb.zeros(10);
    annex_b_obu(CLK_HEADER, &fb.into_bytes())
}

#[test]
fn frame_header_core_batch_2() {
    {
        let data = obus![
            td_and_frame_core_seq(FrameCoreSeq {
                enable_ccso: true,
                ..FrameCoreSeq::base()
            }),
            frame_with_ccso_plane0(7, 0)
        ];
        assert_err(&validate(&data), "frame-header/ccso-ext-filter-reserved");
    }
    {
        let data = obus![
            td_and_frame_core_seq(FrameCoreSeq {
                enable_ccso: true,
                ..FrameCoreSeq::base()
            }),
            frame_with_ccso_plane0(6, 0)
        ];
        assert_no_err(&validate(&data), "frame-header/ccso-ext-filter-reserved");
    }
    {
        let mut fb = Bits::default();
        crate::validator::tests::fixtures::tbits! { fb; bit(1), uvlc(0), uvlc(0), zeros(6) }
        intra_structure_tail(&mut fb, 0);
        crate::validator::tests::fixtures::tbits! { fb; raw("111"), f(0, 2), f(7, 3) }
        for _ in 0..128 {
            fb.bit(0);
        }
        fb.zeros(10);
        let data = obus![
            td_and_frame_core_seq(FrameCoreSeq {
                enable_ccso: true,
                ..FrameCoreSeq::base()
            }),
            annex_b_obu(CLK_HEADER, &fb.into_bytes())
        ];
        assert_err(&validate(&data), "frame-header/ccso-max-band-out-of-range");
    }
    {
        let data = obus![
            td_and_frame_core_seq(FrameCoreSeq {
                enable_ccso: true,
                ..FrameCoreSeq::base()
            }),
            frame_with_ccso_plane0(0, 3)
        ];
        assert_no_err(&validate(&data), "frame-header/ccso-max-band-out-of-range");
    }
    {
        let data = include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/conformance/vectors/valid/",
            "syn-3frame-padded-filters-422-134x69-10bit-q150.ivf"
        ));
        let report = validate(data);
        assert!(report.errors().next().is_none(), "report was: {report}");
    }
    {
        for data in [
            &include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../tests/conformance/vectors/valid/",
                "syn-warp-globalglobal-mono-176x144-q120.ivf"
            ))[..],
            &include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../tests/conformance/vectors/valid/",
                "syn-warp-globalglobal-420-10bit-176x144-q120.ivf"
            ))[..],
        ] {
            let report = validate(data);
            assert!(report.errors().next().is_none(), "report was: {report}");
        }
    }
}

#[test]
fn validator_flags_frame_size_exceeds_max_when_truncated_inside_deblocking() {
    let seq = FrameCoreSeq {
        order_hint_bits_minus_1: 1,
        ..FrameCoreSeq::base()
    };
    let mut data = td_and_frame_core_seq(seq);
    let mut fb = Bits::default();
    crate::validator::tests::fixtures::tbits! { fb; bit(1), uvlc(0), uvlc(0), raw("01") }
    crate::validator::tests::fixtures::tbits! { fb; f(0, 2), f(256 - 1, 8), f(8 - 1, 8) }
    crate::validator::tests::fixtures::tbits! { fb; zeros(3), raw("10"), f(100, 9), zeros(3) }
    assert_eq!(fb.bit_len(), 40, "the body must end on a byte boundary");
    let payload = fb.into_bytes();
    data.extend(annex_b_obu(CLK_HEADER, &payload));
    let report = validate(&data);
    assert_err(&report, "frame-header/frame-size-exceeds-sequence-max");
    assert_err(&report, "frame-header/truncated-frame-header");
}

#[test]
fn frame_header_core_batch_3() {
    {
        let seq = FrameCoreSeq {
            film_grain_params_present: true,
            ..FrameCoreSeq::base()
        };
        let mut data = td_and_frame_core_seq(seq);
        let mut fb = Bits::default();
        crate::validator::tests::fixtures::tbits! { fb; bit(1), uvlc(0), uvlc(0), bit(1) }
        crate::validator::tests::fixtures::tbits! { fb; zeros(5) }
        intra_structure_tail(&mut fb, 0);
        crate::validator::tests::fixtures::tbits! { fb; zeros(3), bit(1), zeros(11) }
        let total_bits = fb.bit_len();
        let mut payload = fb.into_bytes();
        payload.truncate(total_bits / 8);
        data.extend(annex_b_obu(CLK_HEADER, &payload));
        assert_err(&validate(&data), "frame-header/truncated-frame-header");
    }
    {
        let seq = FrameCoreSeq {
            film_grain_params_present: true,
            ..FrameCoreSeq::base()
        };
        let mut data = td_and_frame_core_seq(seq);
        let mut fb = Bits::default();
        crate::validator::tests::fixtures::tbits! { fb; uvlc(0), uvlc(0), f(0, 3), raw("11") }
        crate::validator::tests::fixtures::tbits! { fb; zeros(11) }
        let total_bits = fb.bit_len();
        let mut payload = fb.into_bytes();
        payload.truncate(total_bits / 8);
        data.extend(annex_b_obu(REGULAR_SEF_HEADER, &payload));
        assert_err(&validate(&data), "frame-header/truncated-frame-header");
    }
}

pub(in crate::validator::tests) fn sef_with_applied_grain(fgm_id: u8) -> Vec<u8> {
    let mut fb = Bits::default();
    crate::validator::tests::fixtures::tbits! { fb; uvlc(0), uvlc(0), f(0, 3), raw("11") }
    crate::validator::tests::fixtures::tbits! { fb; f(u32::from(fgm_id), 3), f(0xABCD, 16) }
    crate::validator::tests::fixtures::tbits! { fb; bit(1) }
    annex_b_obu(REGULAR_SEF_HEADER, &fb.into_bytes())
}

#[test]
fn frame_header_core_cases_1() {
    {
        let seq = FrameCoreSeq {
            film_grain_params_present: true,
            ..FrameCoreSeq::base()
        };
        let data = obus![td_and_frame_core_seq(seq), sef_with_applied_grain(5)];
        assert_err(
            &validate(&data),
            "frame-header/film-grain-model-unavailable",
        );
    }
    {
        let seq = FrameCoreSeq {
            film_grain_params_present: true,
            ..FrameCoreSeq::base()
        };
        let data = obus![
            td_and_frame_core_seq(seq),
            film_grain_obu_bytes(1 << 5, 0),
            sef_with_applied_grain(5)
        ];
        assert_no_err(
            &validate(&data),
            "frame-header/film-grain-model-unavailable",
        );
    }
    {
        let seq = FrameCoreSeq {
            film_grain_params_present: true,
            ..FrameCoreSeq::base()
        };
        let data = obus![
            td_and_frame_core_seq(seq),
            sef_with_applied_grain(5),
            film_grain_obu_bytes(1 << 5, 0)
        ];
        assert_err(
            &validate(&data),
            "frame-header/film-grain-model-unavailable",
        );
    }
    {
        let seq = FrameCoreSeq {
            film_grain_params_present: true,
            ..FrameCoreSeq::base()
        };
        let data = obus![td_and_frame_core_seq(seq), sef_with_applied_grain(5)];
        let options = ext_hls_empty();
        assert_no_err(
            &validate_opts(&data, &options),
            "frame-header/film-grain-model-unavailable",
        );
    }
    {
        let mut data = td_and_frame_core_seq(FrameCoreSeq::base());
        let mut fb = Bits::default();
        crate::validator::tests::fixtures::tbits! { fb; uvlc(0), uvlc(0), f(0, 3), raw("10") }
        crate::validator::tests::fixtures::tbits! { fb; f(0b101, 3) }
        data.extend(annex_b_obu(REGULAR_SEF_HEADER, &fb.into_bytes()));
        assert_err(&validate(&data), "frame-header/sef-trailing-bits-invalid");
    }
}

#[test]
fn frame_header_core_batch_4() {
    {
        let seq = FrameCoreSeq {
            film_grain_params_present: true,
            ..FrameCoreSeq::base()
        };
        let mut data = td_and_frame_core_seq(seq);
        let mut fb = Bits::default();
        crate::validator::tests::fixtures::tbits! { fb; uvlc(0), uvlc(0), f(0, 3), raw("11") }
        crate::validator::tests::fixtures::tbits! { fb; zeros(18), bit(1) }
        data.extend(annex_b_obu(REGULAR_SEF_HEADER, &fb.into_bytes()));
        assert_err(&validate(&data), "frame-header/sef-trailing-bits-invalid");
    }
    {
        let grain_free = obus![
            td_and_frame_core_seq(FrameCoreSeq::base()),
            conformant_sef_same_triple()
        ];
        assert_no_err(
            &validate(&grain_free),
            "frame-header/sef-trailing-bits-invalid",
        );
        let seq = FrameCoreSeq {
            film_grain_params_present: true,
            ..FrameCoreSeq::base()
        };
        let with_grain = obus![td_and_frame_core_seq(seq), sef_with_applied_grain(0)];
        assert_no_err(
            &validate(&with_grain),
            "frame-header/sef-trailing-bits-invalid",
        );
    }
}

#[test]
fn validator_truncated_frame_header_silent_on_complete_and_coverage_stops() {
    let mut complete = td_and_frame_core_seq(FrameCoreSeq::base());
    let mut fb = Bits::default();
    crate::validator::tests::fixtures::tbits! { fb; bit(1), uvlc(0), uvlc(0), zeros(6) }
    intra_structure_tail(&mut fb, 0);
    fb.zeros(3);
    complete.extend(annex_b_obu(CLK_HEADER, &fb.into_bytes()));
    assert_no_err(&validate(&complete), "frame-header/truncated-frame-header");
    let mut inter = td_and_frame_core_seq(FrameCoreSeq::base());
    let mut ib = Bits::default();
    crate::validator::tests::fixtures::tbits! { ib; bit(1), uvlc(0), uvlc(0), bit(1) }
    crate::validator::tests::fixtures::tbits! { ib; zeros(13) }
    inter.extend(annex_b_obu(RTG_HEADER, &ib.into_bytes()));
    assert_no_err(&validate(&inter), "frame-header/truncated-frame-header");
    let mfh = obus![
        td_and_frame_core_seq(FrameCoreSeq::base()),
        frame_obu_mfh_ref(CLK_HEADER, 1)
    ];
    let mfh_report = validate(&mfh);
    assert_no_err(&mfh_report, "frame-header/truncated-frame-header");
    assert_err(&mfh_report, "hls/unavailable-multi-frame-header");
}
