// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

#[derive(Clone, Copy)]
pub(crate) struct CiTiming {
    pub(crate) display_tick: u32,
    pub(crate) time_scale: u32,
    pub(crate) equal_picture_interval: bool,
    pub(crate) num_ticks_minus_1: u32,
}

pub(crate) const BASE_TIMING: CiTiming = CiTiming {
    display_tick: 1000,
    time_scale: 30000,
    equal_picture_interval: true,
    num_ticks_minus_1: 1,
};

pub(crate) fn content_interpretation_obu(m: u8, rsv: u32, timing: Option<CiTiming>) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; zeros(5), bit(u8::from(timing.is_some())), f(rsv, 2) }
    if let Some(t) = timing {
        tbits! { b; f(t.display_tick, 32), f(t.time_scale, 32), bit(u8::from(t.equal_picture_interval)) }
        if t.equal_picture_interval {
            b.uvlc(t.num_ticks_minus_1);
        }
    }
    b.raw("01");
    annex_b_obu_with_header(&layer_obu_header(24, 0, m, 0), &b.into_bytes())
}
pub(crate) fn stream_with_two_ci_layers(a: Option<CiTiming>, b: Option<CiTiming>) -> Vec<u8> {
    obus![
        td(),
        annex_b_obu(0x04, &sequence_header_payload(0, 1)),
        content_interpretation_obu(0, 0, a),
        content_interpretation_obu(1, 0, b)
    ]
}
pub(crate) fn stream_with_timing_mismatch_across_temporal_units() -> Vec<u8> {
    obus![
        td(),
        annex_b_obu(0x04, &sequence_header_payload(0, 1)),
        content_interpretation_obu(0, 0, Some(BASE_TIMING)),
        td(),
        content_interpretation_obu(
            1,
            0,
            Some(CiTiming {
                time_scale: 60000,
                ..BASE_TIMING
            })
        )
    ]
}
pub(crate) fn content_interpretation_chroma_obu(top: u32, bottom: u32) -> Vec<u8> {
    bits_obu!(layer 24, 0, 0, 0; f(2, 2), raw("01"), zeros(4), uvlc(top), uvlc(bottom), raw("01"))
}
pub(crate) fn content_interpretation_aspect_obu(idc: u32) -> Vec<u8> {
    bits_obu!(layer 24, 0, 0, 0; zeros(4), bit(1), zeros(3), f(idc, 8), raw("01"))
}
pub(crate) fn content_interpretation_color_obu(color_idc: u32) -> Vec<u8> {
    assert!(color_idc < 4);
    content_interpretation_color_custom_obu(color_idc, None, false)
}

#[test]
fn content_interpretation_timing_cases_2() {
    let r = validate(&stream_with_two_ci_layers(
        Some(BASE_TIMING),
        Some(BASE_TIMING),
    ));
    assert!(
        !r.errors()
            .any(|d| d.rule_id.starts_with("sequence-header/timing-"))
            && conformant_apart_from_header_only_celu(&r),
        "{r}"
    );
    chk_cases! {
        "sequence-header/timing-display-tick-mismatch" => [stream_with_two_ci_layers(Some(BASE_TIMING), Some(CiTiming { display_tick: 2000, ..BASE_TIMING }))] => true;
        "sequence-header/timing-time-scale-mismatch" => [stream_with_two_ci_layers(Some(BASE_TIMING), Some(CiTiming { time_scale: 60000, ..BASE_TIMING }))] => true;
        "sequence-header/timing-equal-picture-interval-mismatch" => [stream_with_two_ci_layers(Some(BASE_TIMING), Some(CiTiming { equal_picture_interval: false, ..BASE_TIMING }))] => true;
        "sequence-header/timing-num-ticks-mismatch" => [stream_with_two_ci_layers(Some(BASE_TIMING), Some(CiTiming { num_ticks_minus_1: 4, ..BASE_TIMING }))] => true;
    }
    let s = annex_b_obu(0x04, &sequence_header_payload(0, 1));
    let ci_b = content_interpretation_obu(0, 0, Some(BASE_TIMING));
    let ci_o = content_interpretation_obu(
        0,
        0,
        Some(CiTiming {
            time_scale: 24000,
            ..BASE_TIMING
        }),
    );
    let (clk, rtg) = (
        clk_frame_for_xlayer(0, 0),
        frame_obu_direct_seq_ref(0x1C, 0),
    );
    let (rep, first_celu) = (
        "content-interpretation/repeated-ci-not-identical",
        "celu/content-interpretation-not-in-first-celu",
    );
    let not_first = obus![td(), &s, &clk, td(), &s, &ci_b, &rtg];
    let base0 = obus![td(), annex_b_obu(0x04, &sequence_header_payload(0, 0))];
    assert!(
        !validate(&obus![
            stream_with_timing_mismatch_across_temporal_units(),
            annex_b_obu(0x10, &[])
        ])
        .errors()
        .any(|d| d.rule_id.starts_with("sequence-header/timing-"))
    );
    chk_cases! {
        "sequence-header/timing-time-scale-mismatch" => [stream_with_timing_mismatch_across_temporal_units()] => true;
        rep => [td(), &s, &ci_b, &ci_o] => true, [td(), &s, &ci_b, &ci_b] => false, [td(), &s, &ci_b, td(), &ci_o] => true, [td(), &s, &ci_b, td(), &ci_o, annex_b_obu(0x10, &[])] => false, [td(), &s, &ci_b, content_interpretation_obu(0, 0b11, Some(BASE_TIMING))] => false;
        first_celu => [&not_first] => true, [td(), &s, &ci_b, &clk, td(), &s, &ci_b, &rtg] => false, [td(), &s, &rtg, td(), &s, &ci_b, &rtg] => false, [td(), &s, &ci_b, &clk, td(), &s, &ci_b, &rtg, td(), &s, &clk, td(), &s, &ci_b, &rtg] => true;
        "content-interpretation/chroma-sample-position-out-of-range" => [&base0, content_interpretation_chroma_obu(6, 0)] => true, [&base0, content_interpretation_chroma_obu(5, 0)] => false;
        "content-interpretation/aspect-ratio-idc-out-of-range" => [&base0, content_interpretation_aspect_obu(17)] => true, [&base0, content_interpretation_extended_sar_obu(16, 9)] => false;
    }
    assert_no_err(&validate_opts(&not_first, &ext_hls_empty()), first_celu);
    let r = validate(&obus![td(), &s, content_interpretation_obu(0, 0b10, None)]);
    assert_warn(&r, "content-interpretation/reserved-bits-nonzero");
    assert!(conformant_apart_from_header_only_celu(&r), "{r}");
}

#[test]
fn ci_repeat_differing_only_in_color_encoding_is_not_flagged() {
    chk!(ok "content-interpretation/repeated-ci-not-identical"; td(), annex_b_obu(0x04, &sequence_header_payload(0, 0)), content_interpretation_color_obu(1), content_interpretation_color_obu(0));
}
