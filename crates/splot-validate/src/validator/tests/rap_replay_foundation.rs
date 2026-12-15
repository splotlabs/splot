// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

fn fref(hdr: u8, seq: u32) -> Vec<u8> {
    frame_obu_direct_seq_ref(hdr, seq)
}
fn flayer(ty: u8, x: u8, seq: u32) -> Vec<u8> {
    frame_obu_direct_seq_ref_layer(ty, 0, 0, x, seq)
}
fn has_rap(r: &ValidationReport, needle: &str) -> bool {
    r.errors()
        .any(|d| d.rule_id == RAP_RULE && d.message.contains(needle))
}
macro_rules! rap_sec {
    ([$($m:expr),*], $no:expr; $($p:expr),+) => {{
        let r = validate(&obus![$($p),+]);
        assert_err_sec(&r, RAP_RULE, "7.3.8.1");
        $(assert_err_msg(&r, RAP_RULE, $m);)*
        if let Some(n) = $no { assert_no_err(&r, n); }
    }};
    (has $m:expr, $want:expr; $($p:expr),+) => {{
        let r = validate(&obus![$($p),+]);
        assert_eq!(has_rap(&r, $m), $want, "{r}");
    }};
}

#[test]
fn rap_replay_foundation_cases_1() {
    rap_sec!([], Some("hls/unavailable-sequence-header"); td_and_seq(3), td(), fref(CLK_HEADER, 3));
    chk_cases! {
        RAP_RULE =>
            [td_and_seq(3), td(), seq_obu(3), fref(CLK_HEADER, 3)] => false,
            [td_and_seq(3), td(), fref(OLK_HEADER, 3)] => true,
            [td_and_seq(3), td(), fref(RAS_HEADER, 3)] => true,
            [td_and_seq(3), td(), fref(CLK_HEADER, 3), seq_obu(3)] => true,
            [td_and_seq(3), td(), fref(REGULAR_TILE_GROUP_HEADER, 3)] => false,
            [td_and_seq(3), seq_obu(7), td(), seq_obu(3), fref(CLK_HEADER, 3), td(), seq_obu(7), fref(REGULAR_TILE_GROUP_HEADER, 7), td(), fref(REGULAR_TILE_GROUP_HEADER, 7)] => false,
            [td(), global_ops_obu(false, 0, 2), seq_obu(3), td(), global_ops_obu(false, 0, 2), seq_obu(3), fref(CLK_HEADER, 3), brt_dependent_obu(31, 0, 2)] => false,
            [td_and_seq(3), seq_obu_layer(7, 1), td(), seq_obu(3), fref(CLK_HEADER, 3), flayer(7, 1, 7)] => false,
            [td_and_seq(3), td(), seq_obu(3), fref(CLK_HEADER, 3), fref(LEADING_TILE_GROUP_HEADER, 3), td(), fref(REGULAR_TILE_GROUP_HEADER, 3)] => false;
    }
    let lead = validate(&obus![
        td_and_seq(3),
        seq_obu(7),
        td(),
        seq_obu(3),
        fref(CLK_HEADER, 3),
        td(),
        seq_obu(7),
        fref(LEADING_TILE_GROUP_HEADER, 7),
        td(),
        fref(REGULAR_TILE_GROUP_HEADER, 7)
    ]);
    assert_err(&lead, RAP_RULE);
    assert!(
        lead.errors()
            .filter(|d| d.rule_id == RAP_RULE)
            .all(|d| d.message.contains("seq_header_id 7")),
        "{lead}"
    );
    chk!(cnt RAP_RULE, 1; td_and_seq(3), td(), fref(CLK_HEADER, 3), fref(REGULAR_TILE_GROUP_HEADER, 3));
    chk!(cnt RAP_RULE, 2; td_and_seq(3), td(), fref(CLK_HEADER, 3), td(), fref(CLK_HEADER, 3));
    chk!(opt ext_hls_seq(3), ok RAP_RULE; td_and_seq(3), td(), fref(CLK_HEADER, 3));
    chk!(msg RAP_RULE, "multi-frame header"; td_and_seq(0), multi_frame_header_obu(0), td(), frame_obu_mfh_ref(CLK_HEADER, 1));
    chk!(msg RAP_RULE, "seq_header_id 3"; td(), seq_obu_layer(3, 1), td(), flayer(4, 1, 3));
    rap_sec!(["operating point set", "ops_id 0 for obu_xlayer_id 31"], Some("brt/unavailable-operating-point-set"); td(), global_ops_obu(false, 0, 2), seq_obu(3), td(), seq_obu(3), fref(CLK_HEADER, 3), brt_dependent_obu(31, 0, 2));
}

#[test]
fn rap_replay_foundation_batch_1() {
    rap_sec!(has "seq_header_id 7", false; td_and_seq(3), seq_obu(7), td(), seq_obu(3), fref(CLK_HEADER, 3), seq_obu_layer(7, 0), seq_obu_layer(7, 1), flayer(6, 1, 7), td(), fref(REGULAR_TILE_GROUP_HEADER, 7));
    let (g5, s35) = (
        || global_lcr_obu(5, 0b1000, None),
        || sequence_header_obu_with_lcr(3, 5),
    );
    rap_sec!(["global layer configuration record", "lcr_global_config_record_id 5"], Some("hls/unavailable-layer-configuration-record"); td(), g5(), s35(), td(), s35(), flayer(4, 3, 0));
    chk!(ok RAP_RULE; td(), g5(), s35(), td(), g5(), s35(), flayer(4, 3, 0));
    rap_sec!(["global layer configuration record", "lcr_global_config_record_id 5"], None::<&str>; td(), g5(), s35(), seq_obu_layer(9, 3), td(), seq_obu_layer(9, 3), flayer(4, 3, 9), td(), g5(), flayer(6, 3, 9), td(), s35());
}

#[test]
fn rap_replay_foundation_batch_2() {
    let (g5, s35) = (
        || global_lcr_obu(5, 0b1000, None),
        || sequence_header_obu_with_lcr(3, 5),
    );
    chk!(ok RAP_RULE; td(), g5(), s35(), seq_obu_layer(9, 3), td(), seq_obu_layer(9, 3), flayer(4, 3, 9), td(), g5(), flayer(7, 3, 9), td(), s35());
    rap_sec!(["local atlas segment", "atlas_segment_id 2 for obu_xlayer_id 3"], Some("atlas/local-atlas-unavailable"); td(), atlas_obu(3, 2), local_lcr_obu(3, 0, 1, Some(2)), td(), local_lcr_obu(3, 0, 1, Some(2)), flayer(4, 3, 0));
    chk!(ok RAP_RULE; td(), atlas_obu(3, 2), local_lcr_obu(3, 0, 1, Some(2)), td(), atlas_obu(3, 2), local_lcr_obu(3, 0, 1, Some(2)), flayer(4, 3, 0));
    let opts = ValidationOptions {
        external_hls: crate::options::ExternalHlsMode::Provided(
            crate::options::ExternalHlsSet::new().with_operating_point_set(31, 0),
        ),
    };
    assert_err_msg(
        &validate_opts(&obus![td_and_seq(3), td(), fref(CLK_HEADER, 3)], &opts),
        RAP_RULE,
        "seq_header_id 3",
    );

    let fg_seq = annex_b_obu(
        0x04,
        &frame_core_seq_payload(FrameCoreSeq {
            film_grain_params_present: true,
            ..FrameCoreSeq::base()
        }),
    );
    let fg_only = obus![
        td(),
        &fg_seq,
        film_grain_obu_bytes(1, 0),
        td(),
        &fg_seq,
        clk_intra_frame_applying_grain(0)
    ];
    let rf = validate(&fg_only);
    assert!(has_rap(&rf, "film grain model"), "{rf}");
    assert_no_err(&rf, "frame-header/film-grain-model-unavailable");
    rap_sec!(has "film grain model", false; td(), &fg_seq, film_grain_obu_bytes(1, 0), td(), &fg_seq, film_grain_obu_bytes(1, 0), clk_intra_frame_applying_grain(0));
    let ru = validate(&obus![
        td(),
        &fg_seq,
        td(),
        &fg_seq,
        clk_intra_frame_applying_grain(0)
    ]);
    assert_err(&ru, "frame-header/film-grain-model-unavailable");
    assert!(!has_rap(&ru, "film grain model"), "{ru}");
    assert!(!has_rap(
        &validate_opts(&fg_only, &ext_hls_seq(0)),
        "film grain model"
    ));
}

pub(crate) fn clk_intra_frame_applying_grain(fgm_id: u8) -> Vec<u8> {
    let mut fb = Bits::default();
    tbits! { fb; bit(1), uvlc(0), uvlc(0), bit(1), zeros(5) }
    intra_structure_tail(&mut fb, 0);
    tbits! { fb; zeros(3), bit(1), f(u32::from(fgm_id), 3), f(0, 16) }
    annex_b_obu(CLK_HEADER, &fb.into_bytes())
}

#[test]
fn rap_replay_qm_level_only_before_rap_is_flagged() {
    let seq = FrameCoreSeq {
        long_term_frame_id_bits: 4,
        max_mlayer_id: 1,
        explicit_ref_frame_map: true,
        ..FrameCoreSeq::base()
    };
    let r = validate(&obus![
        td_and_frame_core_seq(seq),
        qm_default_level_obu_chroma(0),
        td(),
        ras_frame_explicit_map_at_layer(1, 0, 1, 8, 1),
        td(),
        intra_only_frame_with_qm_reference(0)
    ]);
    assert!(has_rap(&r, "quantizer matrix level"), "{r}");
    assert_no_err(&r, "frame-header/qm-level-unavailable");
    let qseq = FrameCoreSeq {
        long_term_frame_id_bits: 4,
        ..FrameCoreSeq::base()
    };
    for resend in [qm_default_level_obu_chroma(0), qm_reset_obu_chroma()] {
        rap_sec!(has "quantizer matrix level", false; td_and_frame_core_seq(qseq), qm_default_level_obu_chroma(0), td(), ras_frame_confirmed_reset(), td(), resend, intra_only_frame_with_qm_reference(0));
    }
    let ru = validate(&obus![
        td_and_frame_core_seq(FrameCoreSeq::base()),
        clk_frame_with_qm_reference(0)
    ]);
    assert_err(&ru, "frame-header/qm-level-unavailable");
    assert!(!has_rap(&ru, "quantizer matrix level"), "{ru}");
    let d = obus![
        td_and_frame_core_seq(qseq),
        qm_default_level_obu_chroma(0),
        td(),
        ras_frame_confirmed_reset(),
        td(),
        intra_only_frame_with_qm_reference(0)
    ];
    assert!(!has_rap(
        &validate_opts(&d, &ext_hls_seq(0)),
        "quantizer matrix level"
    ));
}
