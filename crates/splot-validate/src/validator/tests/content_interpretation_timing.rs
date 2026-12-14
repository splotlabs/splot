// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

#[derive(Clone, Copy)]
pub(in crate::validator::tests) struct CiTiming {
    pub(in crate::validator::tests) display_tick: u32,
    pub(in crate::validator::tests) time_scale: u32,
    pub(in crate::validator::tests) equal_picture_interval: bool,
    pub(in crate::validator::tests) num_ticks_minus_1: u32,
}

pub(in crate::validator::tests) const BASE_TIMING: CiTiming = CiTiming {
    display_tick: 1000,
    time_scale: 30000,
    equal_picture_interval: true,
    num_ticks_minus_1: 1,
};

pub(in crate::validator::tests) fn content_interpretation_obu(
    mlayer: u8,
    reserved_2bit: u32,
    timing: Option<CiTiming>,
) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; zeros(5), bit(u8::from(timing.is_some())), f(reserved_2bit, 2) }
    if let Some(t) = timing {
        tbits! { b; f(t.display_tick, 32), f(t.time_scale, 32), bit(u8::from(t.equal_picture_interval)) }
        if t.equal_picture_interval {
            b.uvlc(t.num_ticks_minus_1);
        }
    }
    b.raw("01");
    annex_b_obu_with_header(&layer_obu_header(24, 0, mlayer, 0), &b.into_bytes())
}

pub(in crate::validator::tests) fn stream_with_two_ci_layers(
    a: Option<CiTiming>,
    b: Option<CiTiming>,
) -> Vec<u8> {
    obus![
        td(),
        annex_b_obu(0x04, &sequence_header_payload(0, 1)),
        content_interpretation_obu(0, 0, a),
        content_interpretation_obu(1, 0, b)
    ]
}

pub(in crate::validator::tests) fn stream_with_timing_mismatch_across_temporal_units() -> Vec<u8> {
    let other = CiTiming {
        time_scale: 60000,
        ..BASE_TIMING
    };
    obus![
        td(),
        annex_b_obu(0x04, &sequence_header_payload(0, 1)),
        content_interpretation_obu(0, 0, Some(BASE_TIMING)),
        td(),
        content_interpretation_obu(1, 0, Some(other))
    ]
}

pub(in crate::validator::tests) fn content_interpretation_chroma_obu(
    top: u32,
    bottom: u32,
) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; f(2, 2), raw("01"), zeros(4), uvlc(top), uvlc(bottom), raw("01") }
    annex_b_obu_with_header(&layer_obu_header(24, 0, 0, 0), &b.into_bytes())
}

pub(in crate::validator::tests) fn content_interpretation_aspect_obu(idc: u32) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; zeros(4), bit(1), zeros(3), f(idc, 8), raw("01") }
    annex_b_obu_with_header(&layer_obu_header(24, 0, 0, 0), &b.into_bytes())
}

pub(in crate::validator::tests) fn content_interpretation_color_obu(color_idc: u32) -> Vec<u8> {
    assert!(color_idc < 4);
    content_interpretation_color_custom_obu(color_idc, None, false)
}

#[test]
fn ci_matching_timing_across_embedded_layers_is_accepted() {
    let r = validate(&stream_with_two_ci_layers(
        Some(BASE_TIMING),
        Some(BASE_TIMING),
    ));
    assert!(
        !r.errors()
            .any(|d| d.rule_id.starts_with("sequence-header/timing-")),
        "{r}"
    );
    assert!(conformant_apart_from_header_only_celu(&r), "{r}");
}

#[test]
fn content_interpretation_timing_cases_1() {
    for (other, id) in [
        (
            CiTiming {
                display_tick: 2000,
                ..BASE_TIMING
            },
            "sequence-header/timing-display-tick-mismatch",
        ),
        (
            CiTiming {
                time_scale: 60000,
                ..BASE_TIMING
            },
            "sequence-header/timing-time-scale-mismatch",
        ),
        (
            CiTiming {
                equal_picture_interval: false,
                ..BASE_TIMING
            },
            "sequence-header/timing-equal-picture-interval-mismatch",
        ),
        (
            CiTiming {
                num_ticks_minus_1: 4,
                ..BASE_TIMING
            },
            "sequence-header/timing-num-ticks-mismatch",
        ),
    ] {
        check_err(
            &stream_with_two_ci_layers(Some(BASE_TIMING), Some(other)),
            id,
        );
    }
}

#[test]
fn content_interpretation_timing_cases_2() {
    let s = annex_b_obu(0x04, &sequence_header_payload(0, 1));
    let ci_base = content_interpretation_obu(0, 0, Some(BASE_TIMING));
    let ci_other = content_interpretation_obu(
        0,
        0,
        Some(CiTiming {
            time_scale: 24000,
            ..BASE_TIMING
        }),
    );
    let clk = clk_frame_for_xlayer(0, 0);
    let rtg = frame_obu_direct_seq_ref(0x1C, 0);
    let rep = "content-interpretation/repeated-ci-not-identical";
    let first_celu = "celu/content-interpretation-not-in-first-celu";
    let not_first = obus![td(), &s, &clk, td(), &s, &ci_base, &rtg];

    let r = validate(&obus![
        stream_with_timing_mismatch_across_temporal_units(),
        annex_b_obu(0x10, &[])
    ]);
    assert!(
        !r.errors()
            .any(|d| d.rule_id.starts_with("sequence-header/timing-")),
        "{r}"
    );

    check_cases(&[
        (
            stream_with_timing_mismatch_across_temporal_units(),
            "sequence-header/timing-time-scale-mismatch",
            true,
        ),
        (obus![td(), &s, &ci_base, &ci_other], rep, true),
        (obus![td(), &s, &ci_base, &ci_base], rep, false),
        (obus![td(), &s, &ci_base, td(), &ci_other], rep, true),
        (
            obus![td(), &s, &ci_base, td(), &ci_other, annex_b_obu(0x10, &[])],
            rep,
            false,
        ),
        (
            obus![
                td(),
                &s,
                &ci_base,
                content_interpretation_obu(0, 0b11, Some(BASE_TIMING))
            ],
            rep,
            false,
        ),
        (not_first.clone(), first_celu, true),
        (
            obus![td(), &s, &ci_base, &clk, td(), &s, &ci_base, &rtg],
            first_celu,
            false,
        ),
        (
            obus![td(), &s, &rtg, td(), &s, &ci_base, &rtg],
            first_celu,
            false,
        ),
        (
            obus![
                td(),
                &s,
                &ci_base,
                &clk,
                td(),
                &s,
                &ci_base,
                &rtg,
                td(),
                &s,
                &clk,
                td(),
                &s,
                &ci_base,
                &rtg
            ],
            first_celu,
            true,
        ),
    ]);
    assert_no_err(&validate_opts(&not_first, &ext_hls_empty()), first_celu);
    let r = validate(&obus![td(), &s, content_interpretation_obu(0, 0b10, None)]);
    assert_warn(&r, "content-interpretation/reserved-bits-nonzero");
    assert!(conformant_apart_from_header_only_celu(&r), "{r}");
}

#[test]
fn content_interpretation_timing_cases_3() {
    let base = obus![td(), annex_b_obu(0x04, &sequence_header_payload(0, 0))];
    check_cases(&[
        (
            obus![&base, content_interpretation_chroma_obu(6, 0)],
            "content-interpretation/chroma-sample-position-out-of-range",
            true,
        ),
        (
            obus![&base, content_interpretation_chroma_obu(5, 0)],
            "content-interpretation/chroma-sample-position-out-of-range",
            false,
        ),
        (
            obus![&base, content_interpretation_aspect_obu(17)],
            "content-interpretation/aspect-ratio-idc-out-of-range",
            true,
        ),
        (
            obus![&base, content_interpretation_extended_sar_obu(16, 9)],
            "content-interpretation/aspect-ratio-idc-out-of-range",
            false,
        ),
    ]);
}

#[test]
fn ci_repeat_differing_only_in_color_encoding_is_not_flagged() {
    check_ok(
        &obus![
            td(),
            annex_b_obu(0x04, &sequence_header_payload(0, 0)),
            content_interpretation_color_obu(1),
            content_interpretation_color_obu(0)
        ],
        "content-interpretation/repeated-ci-not-identical",
    );
}
