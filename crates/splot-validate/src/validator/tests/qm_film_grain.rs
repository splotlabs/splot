// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(crate) const QM_HEADER: u8 = 0x58;
pub(crate) const FG_HEADER: u8 = 0x5C;

pub(crate) fn active_sequence_header_obu() -> Vec<u8> {
    annex_b_obu(0x04, &sequence_header_payload(0, 0))
}
pub(crate) fn qm_reset_obu() -> Vec<u8> {
    bits_obu!(QM_HEADER; zeros(16), bit(1), align())
}
pub(crate) fn qm_default_level_obu(level: u32) -> Vec<u8> {
    bits_obu!(QM_HEADER; f(1 << level, 15), raw("011"), align())
}
pub(crate) fn append_minimal_film_grain_model(bits: &mut Bits) {
    append_film_grain_model_with_points(bits, 0, 0, 0);
}
pub(crate) fn film_grain_obu_bytes(flags: u32, chroma: u32) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; f(flags, 8), uvlc(chroma) }
    for _ in 0..flags.count_ones() {
        append_minimal_film_grain_model(&mut b);
    }
    tbits! { b; bit(1), align() }
    annex_b_obu(FG_HEADER, &b.into_bytes())
}
pub(crate) fn has_error(r: &ValidationReport, rule: &str) -> bool {
    r.errors().any(|d| d.rule_id == rule)
}
pub(crate) fn has_warning(r: &ValidationReport, rule: &str) -> bool {
    r.warnings().any(|d| d.rule_id == rule)
}
pub(crate) fn append_scaling_points(b: &mut Bits, num: u32) {
    b.f(num, 4);
    if num > 0 {
        b.zeros(5);
        for _ in 0..num {
            tbits! { b; f(1, 1), f(0, 5) }
        }
    }
}
pub(crate) fn append_film_grain_model_with_points(b: &mut Bits, ny: u32, ncb: u32, ncr: u32) {
    b.bit(0);
    for n in [ny, ncb, ncr] {
        append_scaling_points(b, n);
    }
    b.zeros(4);
    if ny > 0 {
        b.f(0, 2);
    }
    for n in [ncb, ncr] {
        if n > 0 {
            b.f(0, 2);
            if ny > 0 {
                b.f(16, 5);
            }
        }
    }
    b.zeros(7 + 25 * usize::from(ncb > 0) + 25 * usize::from(ncr > 0));
}
pub(crate) fn film_grain_model_obu(chroma: u32, ny: u32, ncb: u32, ncr: u32) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; f(1, 8), uvlc(chroma) }
    append_film_grain_model_with_points(&mut b, ny, ncb, ncr);
    tbits! { b; bit(1), align() }
    annex_b_obu(FG_HEADER, &b.into_bytes())
}
pub(crate) fn global_padding_stream(payload: &[u8]) -> Vec<u8> {
    obus![
        td(),
        annex_b_obu_with_header(&layer_obu_header(25, 0, 0, 31), payload)
    ]
}

#[test]
fn qm_film_grain_cases_1() {
    let (base, qr, q0, fg1) = (
        obus![td(), active_sequence_header_obu()],
        qm_reset_obu(),
        qm_default_level_obu(0),
        film_grain_obu_bytes(1, 0),
    );
    chk_cases! {
        "qm/duplicate-reset-between-frames" => [&base, &qr, &qr] => true, [&base, &qr] => false;
        "qm/duplicate-level-between-frames" => [&base, &q0, &q0] => true, [&base, &q0, qm_default_level_obu(1)] => false, [&base, &q0, annex_b_obu(0x10, &[0xe0]), &q0] => false;
        "film-grain/update-flags-zero" => [&base, film_grain_obu_bytes(0, 0)] => true;
        "film-grain/chroma-idc-out-of-range" => [&base, film_grain_obu_bytes(1, 4)] => true;
        "film-grain/duplicate-slot-in-coded-frame-unit" => [&base, &fg1, &fg1] => true;
        "bitstream/parse-error" => [td(), annex_b_obu(QM_HEADER, &[0xFF])] => true, [td(), bits_obu!(FG_HEADER; f(1, 8), uvlc(2), bit(0), f(5, 4))] => true;
        "qm/quant-delta-out-of-range" => [&base, bits_obu!(QM_HEADER; f(1, 15), zeros(3), uvlc(255))] => true;
    }
    chk!(noerrs &["film-grain/duplicate-slot-in-coded-frame-unit", "film-grain/update-flags-zero", "film-grain/chroma-idc-out-of-range"]; &base, &fg1, film_grain_obu_bytes(2, 0));
}

#[test]
fn qm_film_grain_batch_1() {
    let (base, q0, fg1) = (
        obus![td(), active_sequence_header_obu()],
        qm_default_level_obu(0),
        film_grain_obu_bytes(1, 0),
    );
    chk_cases! {
        "film-grain/scaling-points-out-of-range" => [&base, film_grain_model_obu(2, 15, 0, 0)] => true;
        "film-grain/chroma-points-not-paired" => [&base, film_grain_model_obu(0, 1, 0, 1)] => true;
        "film-grain/scaling-point-not-increasing" => [&base, bits_obu!(FG_HEADER; f(1, 8), uvlc(2), bit(0), f(2, 4), zeros(5), f(1, 1), zeros(32), bit(1), align())] => true;
        "qm/duplicate-level-between-frames" => [&base, &q0, td(), &q0] => true;
        "film-grain/duplicate-slot-in-coded-frame-unit" => [&base, &fg1, td(), &fg1] => true;
    }
    chk!(noerrs &["film-grain/chroma-points-not-paired", "film-grain/scaling-points-out-of-range", "film-grain/scaling-point-not-increasing"]; &base, film_grain_model_obu(0, 1, 1, 1));
    chk!(noerrs &["qm/duplicate-reset-between-frames", "qm/duplicate-level-between-frames"]; &base, qm_reset_obu(), &q0);
}

#[test]
fn qm_film_grain_cases_4() {
    chk!(err "padding/all-zero-payload"; global_padding_stream(&[0x00, 0x00]));
    chk!(err "padding/invalid-trailing-bits"; global_padding_stream(&[0x40]));
    for payload in [&[0xFF, 0x80][..], &[][..]] {
        assert!(
            !validate(&global_padding_stream(payload))
                .errors()
                .any(|d| d.rule_id.starts_with("padding/"))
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
        for x in [0, 30] {
            let d = obus![
                td_and_frame_core_seq(seq),
                annex_b_obu_with_header(
                    &layer_obu_header(obu.header.obu_type.raw(), 0, 0, x),
                    obu.payload
                ),
                &frame
            ];
            assert_eq!(has_error(&validate(&d), missing), x != 0);
        }
    }
    Ok(())
}

#[test]
fn film_grain_references_are_checked_in_inter_frames() {
    use splot_core::stream::{ParsedBitstream, parse_bitstream_partial};
    use splot_core::types::ObuType;
    for (data, grain_frames) in [
        (
            &include_bytes!(
                "../../../../../tests/conformance/vectors/valid/syn-3frame-filmgrain-inter-64x64-10bit.ivf"
            )[..],
            3,
        ),
        (
            include_bytes!(
                "../../../../../tests/conformance/vectors/valid/syn-bru-inactive-filmgrain-8bit.ivf"
            ),
            8,
        ),
    ] {
        let ParsedBitstream::Ivf(ivf) = parse_bitstream_partial(data) else {
            panic!("IVF")
        };
        let mut without_models = data.to_vec();
        for obu in ivf.frames.iter().flat_map(|f| &f.obus) {
            if obu.header.obu_type == ObuType::FilmGrain {
                let header = &mut without_models[obu.offset.get() as usize];
                *header = (*header & 0x83) | (ObuType::Padding.raw() << 2);
            }
        }
        let report = validate(&without_models);
        let missing = report
            .errors()
            .filter(|d| d.rule_id == "frame-header/film-grain-model-unavailable");
        assert_eq!(missing.count(), grain_frames);
    }
}
