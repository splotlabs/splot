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

#[test]
fn rap_replay_foundation_cases_1() {
    let r = validate(&obus![td_and_seq(3), td(), fref(CLK_HEADER, 3)]);
    assert_err_sec(&r, RAP_RULE, "7.3.8.1");
    assert_no_err(&r, "hls/unavailable-sequence-header");

    check_cases(&[
        (
            obus![td_and_seq(3), td(), seq_obu(3), fref(CLK_HEADER, 3)],
            RAP_RULE,
            false,
        ),
        (
            obus![td_and_seq(3), td(), fref(OLK_HEADER, 3)],
            RAP_RULE,
            true,
        ),
        (
            obus![td_and_seq(3), td(), fref(RAS_HEADER, 3)],
            RAP_RULE,
            true,
        ),
        (
            obus![td_and_seq(3), td(), fref(CLK_HEADER, 3), seq_obu(3)],
            RAP_RULE,
            true,
        ),
        (
            obus![td_and_seq(3), td(), fref(REGULAR_TILE_GROUP_HEADER, 3)],
            RAP_RULE,
            false,
        ),
        (
            obus![
                td_and_seq(3),
                seq_obu(7),
                td(),
                seq_obu(3),
                fref(CLK_HEADER, 3),
                td(),
                seq_obu(7),
                fref(REGULAR_TILE_GROUP_HEADER, 7),
                td(),
                fref(REGULAR_TILE_GROUP_HEADER, 7)
            ],
            RAP_RULE,
            false,
        ),
    ]);
    let lead_r = validate(&obus![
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
    assert_err(&lead_r, RAP_RULE);
    assert!(
        lead_r
            .errors()
            .filter(|d| d.rule_id == RAP_RULE)
            .all(|d| d.message.contains("seq_header_id 7")),
        "{lead_r}"
    );

    check_cnt(
        &obus![
            td_and_seq(3),
            td(),
            fref(CLK_HEADER, 3),
            fref(REGULAR_TILE_GROUP_HEADER, 3)
        ],
        RAP_RULE,
        1,
    );
    check_cnt(
        &obus![
            td_and_seq(3),
            td(),
            fref(CLK_HEADER, 3),
            td(),
            fref(CLK_HEADER, 3)
        ],
        RAP_RULE,
        2,
    );
    assert_no_err(
        &validate_opts(
            &obus![td_and_seq(3), td(), fref(CLK_HEADER, 3)],
            &ext_hls_seq(3),
        ),
        RAP_RULE,
    );
    check_msg(
        &obus![
            td_and_seq(0),
            multi_frame_header_obu(0),
            td(),
            frame_obu_mfh_ref(CLK_HEADER, 1)
        ],
        RAP_RULE,
        "multi-frame header",
    );
}

#[test]
fn rap_replay_operating_point_set_referenced_only_before_rap_is_flagged() {
    let r = validate(&obus![
        td(),
        global_ops_obu(false, 0, 2),
        seq_obu(3),
        td(),
        seq_obu(3),
        fref(CLK_HEADER, 3),
        brt_dependent_obu(31, 0, 2)
    ]);
    assert_err_sec(&r, RAP_RULE, "7.3.8.1");
    assert_err_msg(&r, RAP_RULE, "operating point set");
    assert_err_msg(&r, RAP_RULE, "ops_id 0 for obu_xlayer_id 31");
    assert_no_err(&r, "brt/unavailable-operating-point-set");
}

#[test]
fn rap_replay_foundation_cases_2() {
    check_cases(&[
        (
            obus![
                td(),
                global_ops_obu(false, 0, 2),
                seq_obu(3),
                td(),
                global_ops_obu(false, 0, 2),
                seq_obu(3),
                fref(CLK_HEADER, 3),
                brt_dependent_obu(31, 0, 2)
            ],
            RAP_RULE,
            false,
        ),
        (
            obus![
                td_and_seq(3),
                seq_obu_layer(7, 1),
                td(),
                seq_obu(3),
                fref(CLK_HEADER, 3),
                flayer(7, 1, 7)
            ],
            RAP_RULE,
            false,
        ),
        (
            obus![
                td_and_seq(3),
                td(),
                seq_obu(3),
                fref(CLK_HEADER, 3),
                fref(LEADING_TILE_GROUP_HEADER, 3),
                td(),
                fref(REGULAR_TILE_GROUP_HEADER, 3)
            ],
            RAP_RULE,
            false,
        ),
    ]);
    check_msg(
        &obus![td(), seq_obu_layer(3, 1), td(), flayer(4, 1, 3)],
        RAP_RULE,
        "seq_header_id 3",
    );
}

#[test]
fn rap_replay_foundation_batch_1() {
    let r = validate(&obus![
        td_and_seq(3),
        seq_obu(7),
        td(),
        seq_obu(3),
        fref(CLK_HEADER, 3),
        seq_obu_layer(7, 0),
        seq_obu_layer(7, 1),
        flayer(6, 1, 7),
        td(),
        fref(REGULAR_TILE_GROUP_HEADER, 7)
    ]);
    assert!(
        !r.errors()
            .any(|d| d.rule_id == RAP_RULE && d.message.contains("seq_header_id 7")),
        "{r}"
    );

    let r2 = validate(&obus![
        td(),
        global_lcr_obu(5, 0b1000, None),
        sequence_header_obu_with_lcr(3, 5),
        td(),
        sequence_header_obu_with_lcr(3, 5),
        flayer(4, 3, 0)
    ]);
    assert_err_sec(&r2, RAP_RULE, "7.3.8.1");
    assert_err_msg(&r2, RAP_RULE, "global layer configuration record");
    assert_err_msg(&r2, RAP_RULE, "lcr_global_config_record_id 5");
    assert_no_err(&r2, "hls/unavailable-layer-configuration-record");

    check_ok(
        &obus![
            td(),
            global_lcr_obu(5, 0b1000, None),
            sequence_header_obu_with_lcr(3, 5),
            td(),
            global_lcr_obu(5, 0b1000, None),
            sequence_header_obu_with_lcr(3, 5),
            flayer(4, 3, 0)
        ],
        RAP_RULE,
    );
}

#[test]
fn rap_replay_global_lcr_resent_only_in_post_rap_leading_tu_is_flagged() {
    let r = validate(&obus![
        td(),
        global_lcr_obu(5, 0b1000, None),
        sequence_header_obu_with_lcr(3, 5),
        seq_obu_layer(9, 3),
        td(),
        seq_obu_layer(9, 3),
        flayer(4, 3, 9),
        td(),
        global_lcr_obu(5, 0b1000, None),
        flayer(6, 3, 9),
        td(),
        sequence_header_obu_with_lcr(3, 5)
    ]);
    assert_err_sec(&r, RAP_RULE, "7.3.8.1");
    assert_err_msg(&r, RAP_RULE, "global layer configuration record");
    assert_err_msg(&r, RAP_RULE, "lcr_global_config_record_id 5");
}

#[test]
fn rap_replay_foundation_batch_2() {
    check_ok(
        &obus![
            td(),
            global_lcr_obu(5, 0b1000, None),
            sequence_header_obu_with_lcr(3, 5),
            seq_obu_layer(9, 3),
            td(),
            seq_obu_layer(9, 3),
            flayer(4, 3, 9),
            td(),
            global_lcr_obu(5, 0b1000, None),
            flayer(7, 3, 9),
            td(),
            sequence_header_obu_with_lcr(3, 5)
        ],
        RAP_RULE,
    );

    let r = validate(&obus![
        td(),
        atlas_obu(3, 2),
        local_lcr_obu(3, 0, 1, Some(2)),
        td(),
        local_lcr_obu(3, 0, 1, Some(2)),
        flayer(4, 3, 0)
    ]);
    assert_err_sec(&r, RAP_RULE, "7.3.8.1");
    assert_err_msg(&r, RAP_RULE, "local atlas segment");
    assert_err_msg(&r, RAP_RULE, "atlas_segment_id 2 for obu_xlayer_id 3");
    assert_no_err(&r, "atlas/local-atlas-unavailable");

    check_ok(
        &obus![
            td(),
            atlas_obu(3, 2),
            local_lcr_obu(3, 0, 1, Some(2)),
            td(),
            atlas_obu(3, 2),
            local_lcr_obu(3, 0, 1, Some(2)),
            flayer(4, 3, 0)
        ],
        RAP_RULE,
    );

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
}

fn fg_seq() -> Vec<u8> {
    annex_b_obu(
        0x04,
        &frame_core_seq_payload(FrameCoreSeq {
            film_grain_params_present: true,
            ..FrameCoreSeq::base()
        }),
    )
}

pub(in crate::validator::tests) fn clk_intra_frame_applying_grain(fgm_id: u8) -> Vec<u8> {
    let mut fb = Bits::default();
    tbits! { fb; bit(1), uvlc(0), uvlc(0), bit(1), zeros(5) }
    intra_structure_tail(&mut fb, 0);
    tbits! { fb; zeros(3), bit(1), f(u32::from(fgm_id), 3), f(0, 16) }
    annex_b_obu(CLK_HEADER, &fb.into_bytes())
}

fn has_rap_msg(r: &ValidationReport, needle: &str) -> bool {
    r.errors()
        .any(|d| d.rule_id == RAP_RULE && d.message.contains(needle))
}

#[test]
fn rap_replay_foundation_cases_3() {
    let fg_only = obus![
        td(),
        fg_seq(),
        film_grain_obu_bytes(1, 0),
        td(),
        fg_seq(),
        clk_intra_frame_applying_grain(0)
    ];
    let r = validate(&fg_only);
    assert!(has_rap_msg(&r, "film grain model"), "{r}");
    assert_no_err(&r, "frame-header/film-grain-model-unavailable");

    assert!(!has_rap_msg(
        &validate(&obus![
            td(),
            fg_seq(),
            film_grain_obu_bytes(1, 0),
            td(),
            fg_seq(),
            film_grain_obu_bytes(1, 0),
            clk_intra_frame_applying_grain(0)
        ]),
        "film grain model"
    ));

    let r_unavail = validate(&obus![
        td(),
        fg_seq(),
        td(),
        fg_seq(),
        clk_intra_frame_applying_grain(0)
    ]);
    assert_err(&r_unavail, "frame-header/film-grain-model-unavailable");
    assert!(!has_rap_msg(&r_unavail, "film grain model"), "{r_unavail}");
    assert!(!has_rap_msg(
        &validate_opts(&fg_only, &ext_hls_seq(0)),
        "film grain model"
    ));
}

fn qm_rap_seq() -> FrameCoreSeq {
    FrameCoreSeq {
        long_term_frame_id_bits: 4,
        ..FrameCoreSeq::base()
    }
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
    assert!(has_rap_msg(&r, "quantizer matrix level"), "{r}");
    assert_no_err(&r, "frame-header/qm-level-unavailable");
}

#[test]
fn rap_replay_foundation_cases_4() {
    for resend in [qm_default_level_obu_chroma(0), qm_reset_obu_chroma()] {
        let d = obus![
            td_and_frame_core_seq(qm_rap_seq()),
            qm_default_level_obu_chroma(0),
            td(),
            ras_frame_confirmed_reset(),
            td(),
            resend,
            intra_only_frame_with_qm_reference(0)
        ];
        assert!(!has_rap_msg(&validate(&d), "quantizer matrix level"));
    }
    let r = validate(&obus![
        td_and_frame_core_seq(FrameCoreSeq::base()),
        clk_frame_with_qm_reference(0)
    ]);
    assert_err(&r, "frame-header/qm-level-unavailable");
    assert!(!has_rap_msg(&r, "quantizer matrix level"), "{r}");

    let d = obus![
        td_and_frame_core_seq(qm_rap_seq()),
        qm_default_level_obu_chroma(0),
        td(),
        ras_frame_confirmed_reset(),
        td(),
        intra_only_frame_with_qm_reference(0)
    ];
    assert!(!has_rap_msg(
        &validate_opts(&d, &ext_hls_seq(0)),
        "quantizer matrix level"
    ));
}
