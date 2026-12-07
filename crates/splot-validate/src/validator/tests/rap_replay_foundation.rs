// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

#[test]
fn rap_replay_foundation_cases_1() {
    {
        let data = obus![
            td_and_seq(3),
            temporal_delimiter_obu(),
            frame_obu_direct_seq_ref(CLK_HEADER, 3)
        ];
        let report = validate(&data);
        assert!(
            report
                .errors()
                .any(|d| d.rule_id == RAP_RULE && d.spec_section.as_deref() == Some("7.3.8.1")),
            "report was: {report}"
        );
        assert_no_err(&report, "hls/unavailable-sequence-header");
    }
    {
        let data = obus![
            td_and_seq(3),
            temporal_delimiter_obu(),
            seq_obu(3),
            frame_obu_direct_seq_ref(CLK_HEADER, 3)
        ];
        assert_no_err(&validate(&data), RAP_RULE);
    }
    {
        let data = obus![
            td_and_seq(3),
            temporal_delimiter_obu(),
            frame_obu_direct_seq_ref(OLK_HEADER, 3)
        ];
        assert_err(&validate(&data), RAP_RULE);
    }
    {
        let data = obus![
            td_and_seq(3),
            temporal_delimiter_obu(),
            frame_obu_direct_seq_ref(RAS_HEADER, 3)
        ];
        assert_err(&validate(&data), RAP_RULE);
    }
    {
        let data = obus![
            td_and_seq(3),
            temporal_delimiter_obu(),
            frame_obu_direct_seq_ref(CLK_HEADER, 3),
            seq_obu(3)
        ];
        assert_err(&validate(&data), RAP_RULE);
    }
    {
        let data = obus![
            td_and_seq(3),
            temporal_delimiter_obu(),
            frame_obu_direct_seq_ref(REGULAR_TILE_GROUP_HEADER, 3)
        ];
        assert_no_err(&validate(&data), RAP_RULE);
    }
    {
        let data = obus![
            td_and_seq(3),
            seq_obu(7),
            temporal_delimiter_obu(),
            seq_obu(3),
            frame_obu_direct_seq_ref(CLK_HEADER, 3),
            temporal_delimiter_obu(),
            seq_obu(7),
            frame_obu_direct_seq_ref(LEADING_TILE_GROUP_HEADER, 7),
            temporal_delimiter_obu(),
            frame_obu_direct_seq_ref(REGULAR_TILE_GROUP_HEADER, 7)
        ];
        let report = validate(&data);
        assert_err(&report, RAP_RULE);
        assert!(
            report
                .errors()
                .filter(|d| d.rule_id == RAP_RULE)
                .all(|d| d.message.contains("seq_header_id 7")),
            "report was: {report}"
        );
    }
    {
        let data = obus![
            td_and_seq(3),
            seq_obu(7),
            temporal_delimiter_obu(),
            seq_obu(3),
            frame_obu_direct_seq_ref(CLK_HEADER, 3),
            temporal_delimiter_obu(),
            seq_obu(7),
            frame_obu_direct_seq_ref(REGULAR_TILE_GROUP_HEADER, 7),
            temporal_delimiter_obu(),
            frame_obu_direct_seq_ref(REGULAR_TILE_GROUP_HEADER, 7)
        ];
        assert_no_err(&validate(&data), RAP_RULE);
    }
    {
        let data = obus![
            td_and_seq(3),
            temporal_delimiter_obu(),
            frame_obu_direct_seq_ref(CLK_HEADER, 3),
            frame_obu_direct_seq_ref(REGULAR_TILE_GROUP_HEADER, 3)
        ];
        assert_err_count(&validate(&data), RAP_RULE, 1);
    }
    {
        let data = obus![
            td_and_seq(3),
            temporal_delimiter_obu(),
            frame_obu_direct_seq_ref(CLK_HEADER, 3),
            temporal_delimiter_obu(),
            frame_obu_direct_seq_ref(CLK_HEADER, 3)
        ];
        assert_err_count(&validate(&data), RAP_RULE, 2);
    }
    {
        let data = obus![
            td_and_seq(3),
            temporal_delimiter_obu(),
            frame_obu_direct_seq_ref(CLK_HEADER, 3)
        ];
        let options = ext_hls_seq(3);
        assert_no_err(&validate_opts(&data, &options), RAP_RULE);
    }
    {
        let data = obus![
            td_and_seq(0),
            multi_frame_header_obu(0),
            temporal_delimiter_obu(),
            frame_obu_mfh_ref(CLK_HEADER, 1)
        ];
        let report = validate(&data);
        assert!(
            report
                .errors()
                .any(|d| d.rule_id == RAP_RULE && d.message.contains("multi-frame header")),
            "report was: {report}"
        );
    }
}

#[test]
fn rap_replay_operating_point_set_referenced_only_before_rap_is_flagged() {
    let data = obus![
        temporal_delimiter_obu(),
        global_ops_obu(false, 0, 2),
        seq_obu(3),
        temporal_delimiter_obu(),
        seq_obu(3),
        frame_obu_direct_seq_ref(CLK_HEADER, 3),
        brt_dependent_obu(31, 0, 2)
    ];
    let report = validate(&data);
    assert!(
        report.errors().any(|d| {
            d.rule_id == RAP_RULE
                && d.spec_section.as_deref() == Some("7.3.8.1")
                && d.message.contains("operating point set")
                && d.message.contains("ops_id 0 for obu_xlayer_id 31")
        }),
        "report was: {report}"
    );
    assert_no_err(&report, "brt/unavailable-operating-point-set");
}

#[test]
fn rap_replay_foundation_cases_2() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            global_ops_obu(false, 0, 2),
            seq_obu(3),
            temporal_delimiter_obu(),
            global_ops_obu(false, 0, 2),
            seq_obu(3),
            frame_obu_direct_seq_ref(CLK_HEADER, 3),
            brt_dependent_obu(31, 0, 2)
        ];
        assert_no_err(&validate(&data), RAP_RULE);
    }
    {
        let data = obus![
            td_and_seq(3),
            seq_obu_layer(7, 1),
            temporal_delimiter_obu(),
            seq_obu(3),
            frame_obu_direct_seq_ref(CLK_HEADER, 3),
            frame_obu_direct_seq_ref_layer(7, 0, 0, 1, 7)
        ];
        assert_no_err(&validate(&data), RAP_RULE);
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            seq_obu_layer(3, 1),
            temporal_delimiter_obu(),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 3)
        ];
        let report = validate(&data);
        assert!(
            report
                .errors()
                .any(|d| d.rule_id == RAP_RULE && d.message.contains("seq_header_id 3")),
            "an xlayer-1 random access point governs the xlayer-1 reference; report was: \
         {report}"
        );
    }
    {
        let data = obus![
            td_and_seq(3),
            temporal_delimiter_obu(),
            seq_obu(3),
            frame_obu_direct_seq_ref(CLK_HEADER, 3),
            frame_obu_direct_seq_ref(LEADING_TILE_GROUP_HEADER, 3),
            temporal_delimiter_obu(),
            frame_obu_direct_seq_ref(REGULAR_TILE_GROUP_HEADER, 3)
        ];
        assert_no_err(&validate(&data), RAP_RULE);
    }
}

#[test]
fn rap_replay_foundation_batch_1() {
    {
        let data = obus![
            td_and_seq(3),
            seq_obu(7),
            temporal_delimiter_obu(),
            seq_obu(3),
            frame_obu_direct_seq_ref(CLK_HEADER, 3),
            seq_obu_layer(7, 0),
            seq_obu_layer(7, 1),
            frame_obu_direct_seq_ref_layer(6, 0, 0, 1, 7),
            temporal_delimiter_obu(),
            frame_obu_direct_seq_ref(REGULAR_TILE_GROUP_HEADER, 7)
        ];
        let report = validate(&data);
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id == RAP_RULE && d.message.contains("seq_header_id 7")),
            "a qualifying same-temporal-unit resend must not be discarded because a later \
         non-qualifying resend of the same object follows it; report was: {report}"
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            global_lcr_obu(5, 0b1000, None),
            sequence_header_obu_with_lcr(3, 5),
            temporal_delimiter_obu(),
            sequence_header_obu_with_lcr(3, 5),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 3, 0)
        ];
        let report = validate(&data);
        assert!(
            report.errors().any(|d| {
                d.rule_id == RAP_RULE
                    && d.spec_section.as_deref() == Some("7.3.8.1")
                    && d.message.contains("global layer configuration record")
                    && d.message.contains("lcr_global_config_record_id 5")
            }),
            "report was: {report}"
        );
        assert_no_err(&report, "hls/unavailable-layer-configuration-record");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            global_lcr_obu(5, 0b1000, None),
            sequence_header_obu_with_lcr(3, 5),
            temporal_delimiter_obu(),
            global_lcr_obu(5, 0b1000, None),
            sequence_header_obu_with_lcr(3, 5),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 3, 0)
        ];
        assert_no_err(&validate(&data), RAP_RULE);
    }
}

#[test]
fn rap_replay_global_lcr_resent_only_in_post_rap_leading_tu_is_flagged() {
    let data = obus![
        temporal_delimiter_obu(),
        global_lcr_obu(5, 0b1000, None),
        sequence_header_obu_with_lcr(3, 5),
        seq_obu_layer(9, 3),
        temporal_delimiter_obu(),
        seq_obu_layer(9, 3),
        frame_obu_direct_seq_ref_layer(4, 0, 0, 3, 9),
        temporal_delimiter_obu(),
        global_lcr_obu(5, 0b1000, None),
        frame_obu_direct_seq_ref_layer(6, 0, 0, 3, 9),
        temporal_delimiter_obu(),
        sequence_header_obu_with_lcr(3, 5)
    ];
    let report = validate(&data);
    assert!(
        report.errors().any(|d| {
            d.rule_id == RAP_RULE
                && d.spec_section.as_deref() == Some("7.3.8.1")
                && d.message.contains("global layer configuration record")
                && d.message.contains("lcr_global_config_record_id 5")
        }),
        "a global-HLS resend in a post-random-access leading temporal unit must not \
         satisfy a post-leading reference (§ 7.4.4); report was: {report}"
    );
}

#[test]
fn rap_replay_foundation_batch_2() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            global_lcr_obu(5, 0b1000, None),
            sequence_header_obu_with_lcr(3, 5),
            seq_obu_layer(9, 3),
            temporal_delimiter_obu(),
            seq_obu_layer(9, 3),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 3, 9),
            temporal_delimiter_obu(),
            global_lcr_obu(5, 0b1000, None),
            frame_obu_direct_seq_ref_layer(7, 0, 0, 3, 9),
            temporal_delimiter_obu(),
            sequence_header_obu_with_lcr(3, 5)
        ];
        assert_no_err(&validate(&data), RAP_RULE);
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            atlas_obu(3, 2),
            local_lcr_obu(3, 0, 1, Some(2)),
            temporal_delimiter_obu(),
            local_lcr_obu(3, 0, 1, Some(2)),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 3, 0)
        ];
        let report = validate(&data);
        assert!(
            report.errors().any(|d| {
                d.rule_id == RAP_RULE
                    && d.spec_section.as_deref() == Some("7.3.8.1")
                    && d.message.contains("local atlas segment")
                    && d.message.contains("atlas_segment_id 2 for obu_xlayer_id 3")
            }),
            "report was: {report}"
        );
        assert_no_err(&report, "atlas/local-atlas-unavailable");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            atlas_obu(3, 2),
            local_lcr_obu(3, 0, 1, Some(2)),
            temporal_delimiter_obu(),
            atlas_obu(3, 2),
            local_lcr_obu(3, 0, 1, Some(2)),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 3, 0)
        ];
        assert_no_err(&validate(&data), RAP_RULE);
    }
    {
        use crate::options::{ExternalHlsMode, ExternalHlsSet, ValidationOptions};
        let data = obus![
            td_and_seq(3),
            temporal_delimiter_obu(),
            frame_obu_direct_seq_ref(CLK_HEADER, 3)
        ];
        let options = ValidationOptions {
            external_hls: ExternalHlsMode::Provided(
                ExternalHlsSet::new().with_operating_point_set(31, 0),
            ),
        };
        let report = validate_opts(&data, &options);
        assert!(
            report
                .errors()
                .any(|d| d.rule_id == RAP_RULE && d.message.contains("seq_header_id 3")),
            "an OPS-only Provided set must not suppress an undeclared sequence-header \
         replay; report was: {report}"
        );
    }
}

fn film_grain_seq_obu() -> Vec<u8> {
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
    crate::validator::tests::fixtures::tbits! { fb; bit(1), uvlc(0), uvlc(0), bit(1) }
    crate::validator::tests::fixtures::tbits! { fb; zeros(5) }
    intra_structure_tail(&mut fb, 0);
    crate::validator::tests::fixtures::tbits! { fb; zeros(3), bit(1), f(u32::from(fgm_id), 3) }
    crate::validator::tests::fixtures::tbits! { fb; f(0, 16) }
    annex_b_obu(CLK_HEADER, &fb.into_bytes())
}

fn has_film_grain_rap(report: &ValidationReport) -> bool {
    report
        .errors()
        .any(|d| d.rule_id == RAP_RULE && d.message.contains("film grain model"))
}

#[test]
fn rap_replay_foundation_cases_3() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            film_grain_seq_obu(),
            film_grain_obu_bytes(1 << 0, 0),
            temporal_delimiter_obu(),
            film_grain_seq_obu(),
            clk_intra_frame_applying_grain(0)
        ];
        let report = validate(&data);
        assert!(
            has_film_grain_rap(&report),
            "a film-grain model sent only before the random access point must fire the replay; \
         report was: {report}"
        );
        assert_no_err(&report, "frame-header/film-grain-model-unavailable");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            film_grain_seq_obu(),
            film_grain_obu_bytes(1 << 0, 0),
            temporal_delimiter_obu(),
            film_grain_seq_obu(),
            film_grain_obu_bytes(1 << 0, 0),
            clk_intra_frame_applying_grain(0)
        ];
        let report = validate(&data);
        assert!(
            !has_film_grain_rap(&report),
            "a film-grain model resent in the random access point's temporal unit must not fire \
         the replay; report was: {report}"
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            film_grain_seq_obu(),
            temporal_delimiter_obu(),
            film_grain_seq_obu(),
            clk_intra_frame_applying_grain(0)
        ];
        let report = validate(&data);
        assert_err(&report, "frame-header/film-grain-model-unavailable");
        assert!(
            !has_film_grain_rap(&report),
            "the replay must not fire for a model the linear check already owns; report was: \
         {report}"
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            film_grain_seq_obu(),
            film_grain_obu_bytes(1 << 0, 0),
            temporal_delimiter_obu(),
            film_grain_seq_obu(),
            clk_intra_frame_applying_grain(0)
        ];
        let options = ext_hls_seq(0);
        let report = validate_opts(&data, &options);
        assert!(
            !has_film_grain_rap(&report),
            "a Provided external-HLS mode must suppress the film-grain replay; report was: {report}"
        );
    }
}

fn has_qm_rap(report: &ValidationReport) -> bool {
    report
        .errors()
        .any(|d| d.rule_id == RAP_RULE && d.message.contains("quantizer matrix level"))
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
    let data = obus![
        td_and_frame_core_seq(seq),
        qm_default_level_obu_chroma(0),
        temporal_delimiter_obu(),
        ras_frame_explicit_map_at_layer(1, 0, 1, 8, 1),
        temporal_delimiter_obu(),
        intra_only_frame_with_qm_reference(0)
    ];
    let report = validate(&data);
    assert!(
        has_qm_rap(&report),
        "a QM level sent only before the random access point must fire the replay; report \
         was: {report}"
    );
    assert_no_err(&report, "frame-header/qm-level-unavailable");
}

#[test]
fn rap_replay_foundation_cases_4() {
    {
        let data = obus![
            td_and_frame_core_seq(qm_rap_seq()),
            qm_default_level_obu_chroma(0),
            temporal_delimiter_obu(),
            ras_frame_confirmed_reset(),
            temporal_delimiter_obu(),
            qm_default_level_obu_chroma(0),
            intra_only_frame_with_qm_reference(0)
        ];
        let report = validate(&data);
        assert!(
            !has_qm_rap(&report),
            "a QM level resent after the random access point must not fire the replay; report \
         was: {report}"
        );
    }
    {
        let data = obus![
            td_and_frame_core_seq(qm_rap_seq()),
            qm_default_level_obu_chroma(0),
            temporal_delimiter_obu(),
            ras_frame_confirmed_reset(),
            temporal_delimiter_obu(),
            qm_reset_obu_chroma(),
            intra_only_frame_with_qm_reference(0)
        ];
        let report = validate(&data);
        assert!(
            !has_qm_rap(&report),
            "a qm_bit_map == 0 reset-to-defaults after the random access point must satisfy the \
         replay for every level; report was: {report}"
        );
    }
    {
        let data = obus![
            td_and_frame_core_seq(FrameCoreSeq::base()),
            clk_frame_with_qm_reference(0)
        ];
        let report = validate(&data);
        assert_err(&report, "frame-header/qm-level-unavailable");
        assert!(
            !has_qm_rap(&report),
            "the replay must not fire for a level the linear check already owns; report was: \
         {report}"
        );
    }
    {
        let data = obus![
            td_and_frame_core_seq(qm_rap_seq()),
            qm_default_level_obu_chroma(0),
            temporal_delimiter_obu(),
            ras_frame_confirmed_reset(),
            temporal_delimiter_obu(),
            intra_only_frame_with_qm_reference(0)
        ];
        let options = ext_hls_seq(0);
        let report = validate_opts(&data, &options);
        assert!(
            !has_qm_rap(&report),
            "a Provided external-HLS mode must suppress the QM replay; report was: {report}"
        );
    }
}
