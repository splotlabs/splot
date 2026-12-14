// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(in crate::validator::tests) const QM_HEADER: u8 = 0x58;
pub(in crate::validator::tests) const FG_HEADER: u8 = 0x5C;

pub(in crate::validator::tests) fn active_sequence_header_obu() -> Vec<u8> {
    annex_b_obu(0x04, &sequence_header_payload(0, 0))
}

pub(in crate::validator::tests) fn qm_reset_obu() -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; zeros(16), bit(1), align() }
    annex_b_obu(QM_HEADER, &b.into_bytes())
}

pub(in crate::validator::tests) fn qm_default_level_obu(level: u32) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; f(1 << level, 15), raw("011"), align() }
    annex_b_obu(QM_HEADER, &b.into_bytes())
}

pub(in crate::validator::tests) fn append_minimal_film_grain_model(bits: &mut Bits) {
    append_film_grain_model_with_points(bits, 0, 0, 0);
}

pub(in crate::validator::tests) fn film_grain_obu_bytes(
    update_flags: u32,
    chroma_idc: u32,
) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; f(update_flags, 8), uvlc(chroma_idc) }
    for _ in 0..update_flags.count_ones() {
        append_minimal_film_grain_model(&mut b);
    }
    tbits! { b; bit(1), align() }
    annex_b_obu(FG_HEADER, &b.into_bytes())
}

pub(in crate::validator::tests) fn has_error(r: &ValidationReport, rule: &str) -> bool {
    r.errors().any(|d| d.rule_id == rule)
}

pub(in crate::validator::tests) fn has_warning(r: &ValidationReport, rule: &str) -> bool {
    r.warnings().any(|d| d.rule_id == rule)
}

pub(in crate::validator::tests) fn append_scaling_points(bits: &mut Bits, num: u32) {
    bits.f(num, 4);
    if num > 0 {
        bits.zeros(5);
        for _ in 0..num {
            tbits! { bits; f(1, 1), f(0, 5) }
        }
    }
}

pub(in crate::validator::tests) fn append_film_grain_model_with_points(
    bits: &mut Bits,
    num_y: u32,
    num_cb: u32,
    num_cr: u32,
) {
    bits.bit(0);
    for n in [num_y, num_cb, num_cr] {
        append_scaling_points(bits, n);
    }
    bits.zeros(4);
    if num_y > 0 {
        bits.f(0, 2);
    }
    for n in [num_cb, num_cr] {
        if n > 0 {
            bits.f(0, 2);
            if num_y > 0 {
                bits.f(16, 5);
            }
        }
    }
    bits.zeros(4 + 25 * usize::from(num_cb > 0) + 25 * usize::from(num_cr > 0) + 3);
}

pub(in crate::validator::tests) fn film_grain_model_obu(
    chroma_idc: u32,
    num_y: u32,
    num_cb: u32,
    num_cr: u32,
) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; f(1, 8), uvlc(chroma_idc) }
    append_film_grain_model_with_points(&mut b, num_y, num_cb, num_cr);
    tbits! { b; bit(1), align() }
    annex_b_obu(FG_HEADER, &b.into_bytes())
}

pub(in crate::validator::tests) fn global_padding_stream(payload: &[u8]) -> Vec<u8> {
    obus![
        td(),
        annex_b_obu_with_header(&layer_obu_header(25, 0, 0, 31), payload)
    ]
}

#[test]
fn qm_film_grain_cases_1() {
    let base = obus![td(), active_sequence_header_obu()];
    let qr = qm_reset_obu();
    let q0 = qm_default_level_obu(0);
    let fg1 = film_grain_obu_bytes(1, 0);
    let mut fg_trunc = Bits::default();
    tbits! { fg_trunc; f(1, 8), uvlc(2), bit(0), f(5, 4) }
    let mut qm_delta = Bits::default();
    tbits! { qm_delta; f(1, 15), zeros(3), uvlc(255) }
    check_cases(&[
        (
            obus![&base, &qr, &qr],
            "qm/duplicate-reset-between-frames",
            true,
        ),
        (
            obus![&base, &qr],
            "qm/duplicate-reset-between-frames",
            false,
        ),
        (
            obus![&base, &q0, &q0],
            "qm/duplicate-level-between-frames",
            true,
        ),
        (
            obus![&base, &q0, qm_default_level_obu(1)],
            "qm/duplicate-level-between-frames",
            false,
        ),
        (
            obus![&base, &q0, annex_b_obu(0x10, &[0xe0]), &q0],
            "qm/duplicate-level-between-frames",
            false,
        ),
        (
            obus![&base, film_grain_obu_bytes(0, 0)],
            "film-grain/update-flags-zero",
            true,
        ),
        (
            obus![&base, film_grain_obu_bytes(1, 4)],
            "film-grain/chroma-idc-out-of-range",
            true,
        ),
        (
            obus![&base, &fg1, &fg1],
            "film-grain/duplicate-slot-in-coded-frame-unit",
            true,
        ),
        (
            obus![td(), annex_b_obu(QM_HEADER, &[0xFF])],
            "bitstream/parse-error",
            true,
        ),
        (
            obus![td(), annex_b_obu(FG_HEADER, &fg_trunc.into_bytes())],
            "bitstream/parse-error",
            true,
        ),
        (
            obus![&base, annex_b_obu(QM_HEADER, &qm_delta.into_bytes())],
            "qm/quant-delta-out-of-range",
            true,
        ),
    ]);
    assert_no_errs(
        &validate(&obus![&base, &fg1, film_grain_obu_bytes(2, 0)]),
        &[
            "film-grain/duplicate-slot-in-coded-frame-unit",
            "film-grain/update-flags-zero",
            "film-grain/chroma-idc-out-of-range",
        ],
    );
}

#[test]
fn qm_film_grain_batch_1() {
    let base = obus![td(), active_sequence_header_obu()];
    let mut non_inc = Bits::default();
    tbits! { non_inc; f(1, 8), uvlc(2), bit(0), f(2, 4), zeros(5), f(1, 1), zeros(32), bit(1), align() }
    let q0 = qm_default_level_obu(0);
    let fg1 = film_grain_obu_bytes(1, 0);
    check_cases(&[
        (
            obus![&base, film_grain_model_obu(2, 15, 0, 0)],
            "film-grain/scaling-points-out-of-range",
            true,
        ),
        (
            obus![&base, film_grain_model_obu(0, 1, 0, 1)],
            "film-grain/chroma-points-not-paired",
            true,
        ),
        (
            obus![&base, annex_b_obu(FG_HEADER, &non_inc.into_bytes())],
            "film-grain/scaling-point-not-increasing",
            true,
        ),
        (
            obus![&base, &q0, td(), &q0],
            "qm/duplicate-level-between-frames",
            true,
        ),
        (
            obus![&base, &fg1, td(), &fg1],
            "film-grain/duplicate-slot-in-coded-frame-unit",
            true,
        ),
    ]);
    assert_no_errs(
        &validate(&obus![&base, film_grain_model_obu(0, 1, 1, 1)]),
        &[
            "film-grain/chroma-points-not-paired",
            "film-grain/scaling-points-out-of-range",
            "film-grain/scaling-point-not-increasing",
        ],
    );
    assert_no_errs(
        &validate(&obus![&base, qm_reset_obu(), &q0]),
        &[
            "qm/duplicate-reset-between-frames",
            "qm/duplicate-level-between-frames",
        ],
    );
}

#[test]
fn qm_film_grain_cases_4() {
    check_err(
        &global_padding_stream(&[0x00, 0x00]),
        "padding/all-zero-payload",
    );
    check_err(
        &global_padding_stream(&[0x40]),
        "padding/invalid-trailing-bits",
    );
    for payload in [&[0xFF, 0x80][..], &[][..]] {
        let r = validate(&global_padding_stream(payload));
        assert!(
            !r.errors().any(|d| d.rule_id.starts_with("padding/")),
            "{r}"
        );
    }
}

#[test]
fn film_grain_and_qm_references_require_a_definition_in_their_layer()
-> Result<(), Box<dyn std::error::Error>> {
    let fg_seq = FrameCoreSeq {
        film_grain_params_present: true,
        ..FrameCoreSeq::base()
    };
    for (seq, model, frame, missing) in [
        (
            fg_seq,
            film_grain_obu_bytes(1, 0),
            sef_with_applied_grain(0),
            "frame-header/film-grain-model-unavailable",
        ),
        (
            FrameCoreSeq::base(),
            qm_default_level_obu_chroma(0),
            clk_frame_with_qm_reference(0),
            "frame-header/qm-level-unavailable",
        ),
    ] {
        let obu = &splot_core::annexb::parse_annex_b_obus(&model)?[0];
        for xlayer in [0, 30] {
            let data = obus![
                td_and_frame_core_seq(seq),
                annex_b_obu_with_header(
                    &layer_obu_header(obu.header.obu_type.raw(), 0, 0, xlayer),
                    obu.payload
                ),
                &frame
            ];
            assert_eq!(has_error(&validate(&data), missing), xlayer != 0);
        }
    }
    Ok(())
}
