// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

#[test]
fn rap_replay_mfh_reference_blanket_suppressed_under_any_provided() {
    use crate::options::{ExternalHlsMode, ExternalHlsSet, ValidationOptions};
    let data = obus![
        td_and_seq(0),
        multi_frame_header_obu(0),
        temporal_delimiter_obu(),
        frame_obu_mfh_ref(CLK_HEADER, 1)
    ];
    let baseline = validate(&data);
    assert!(
        baseline
            .errors()
            .any(|d| d.rule_id == RAP_RULE && d.message.contains("multi-frame header")),
        "the MFH replay must fire under Disabled; report was: {baseline}"
    );
    let options = ValidationOptions {
        external_hls: ExternalHlsMode::Provided(
            ExternalHlsSet::new().with_operating_point_set(31, 0),
        ),
    };
    let report = validate_opts(&data, &options);
    assert!(
        !report
            .errors()
            .any(|d| d.rule_id == RAP_RULE && d.message.contains("multi-frame header")),
        "an inexpressible MFH kind must be blanket-suppressed under any Provided mode; \
         report was: {report}"
    );
}

#[test]
fn rap_replay_layers_batch_1() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            global_ops_obu(false, 0, 2),
            seq_obu(3),
            temporal_delimiter_obu(),
            seq_obu(3),
            frame_obu_direct_seq_ref(CLK_HEADER, 3),
            temporal_delimiter_obu(),
            frame_obu_direct_seq_ref(LEADING_TILE_GROUP_HEADER, 3),
            brt_dependent_obu(31, 0, 2)
        ];
        assert_no_err(&validate(&data), RAP_RULE);
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            global_ops_obu(false, 0, 2),
            seq_obu(3),
            temporal_delimiter_obu(),
            seq_obu(3),
            frame_obu_direct_seq_ref(CLK_HEADER, 3),
            temporal_delimiter_obu(),
            frame_obu_direct_seq_ref(REGULAR_TILE_GROUP_HEADER, 3),
            brt_dependent_obu(31, 0, 2)
        ];
        let report = validate(&data);
        assert!(
            report
                .errors()
                .any(|d| { d.rule_id == RAP_RULE && d.message.contains("operating point set") }),
            "a global OPS reference in a decoded (non-leading) post-random-access temporal \
         unit still fires; report was: {report}"
        );
    }
}

#[test]
fn rap_replay_global_resend_in_mixed_leading_tu_not_visible_to_earlier_anchor() {
    let data = obus![
        temporal_delimiter_obu(),
        global_lcr_obu(5, 0b1010, None),
        sequence_header_obu_with_lcr(3, 5),
        seq_obu_layer(9, 3),
        temporal_delimiter_obu(),
        seq_obu_layer(9, 3),
        frame_obu_direct_seq_ref_layer(4, 0, 0, 3, 9),
        temporal_delimiter_obu(),
        global_lcr_obu(5, 0b1010, None),
        frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 9),
        frame_obu_direct_seq_ref_layer(6, 0, 0, 3, 9),
        temporal_delimiter_obu(),
        sequence_header_obu_with_lcr(3, 5)
    ];
    let report = validate(&data);
    assert!(
        report.errors().any(|d| {
            d.rule_id == RAP_RULE
                && d.message.contains("global layer configuration record")
                && d.message.contains("lcr_global_config_record_id 5")
        }),
        "a global resend in a mixed leading temporal unit must not be visible to an \
         EARLIER anchor whose start drops that temporal unit; report was: {report}"
    );
}

#[test]
fn rap_replay_layers_cases_1() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            global_lcr_obu(5, 0b0010, None),
            seq_obu_layer(9, 1),
            temporal_delimiter_obu(),
            global_lcr_obu(5, 0b0010, None),
            seq_obu_layer(9, 1),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 9),
            sequence_header_obu_with_lcr(1, 5),
            frame_obu_direct_seq_ref_layer(6, 0, 0, 3, 9)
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
            seq_obu_layer(7, 1),
            frame_obu_direct_seq_ref_layer(7, 0, 0, 1, 7),
            temporal_delimiter_obu(),
            frame_obu_direct_seq_ref(REGULAR_TILE_GROUP_HEADER, 7)
        ];
        let report = validate(&data);
        assert!(
            report
                .errors()
                .any(|d| { d.rule_id == RAP_RULE && d.message.contains("seq_header_id 7") }),
            "a resend by an other layer that is not decoded under start-at-M's-anchor must \
         not satisfy M's reference (§ 7.4.6 sender-decodability); report was: {report}"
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
            seq_obu_layer(7, 1),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 7),
            temporal_delimiter_obu(),
            frame_obu_direct_seq_ref(REGULAR_TILE_GROUP_HEADER, 7)
        ];
        let report = validate(&data);
        assert!(
            report
                .errors()
                .any(|d| d.rule_id == RAP_RULE && d.message.contains("seq_header_id 7")),
            "The layer 0 reference needs its own copy of sequence header 7. {report}"
        );
    }
    {
        let data = obus![
            td_and_seq(7),
            temporal_delimiter_obu(),
            seq_obu(7),
            frame_obu_direct_seq_ref(CLK_HEADER, 7),
            temporal_delimiter_obu(),
            seq_obu(7),
            frame_obu_direct_seq_ref(LEADING_TILE_GROUP_HEADER, 7),
            temporal_delimiter_obu(),
            frame_obu_direct_seq_ref(REGULAR_TILE_GROUP_HEADER, 7)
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
        assert!(
            report
                .errors()
                .any(|d| { d.rule_id == RAP_RULE && d.message.contains("seq_header_id 7") }),
            "a leading-temporal-unit (re)send must not satisfy a random-access reference when \
         no random-access-point version exists; report was: {report}"
        );
    }
    {
        let data = obus![
            td_and_seq(3),
            seq_obu(7),
            temporal_delimiter_obu(),
            seq_obu(3),
            frame_obu_direct_seq_ref(CLK_HEADER, 3),
            seq_obu_layer(7, 1),
            temporal_delimiter_obu(),
            frame_obu_direct_seq_ref(REGULAR_TILE_GROUP_HEADER, 7)
        ];
        let report = validate(&data);
        assert!(
            report
                .errors()
                .any(|d| { d.rule_id == RAP_RULE && d.message.contains("seq_header_id 7") }),
            "a resend in the random access point's own temporal unit by a layer that does NOT \
         random-access there is not decoded under start-at-that-random-access-point \
         (§ 7.4.6); report was: {report}"
        );
    }
    {
        let data = obus![
            td_and_seq(3),
            seq_obu(7),
            temporal_delimiter_obu(),
            seq_obu(3),
            frame_obu_direct_seq_ref(CLK_HEADER, 3),
            seq_obu_layer(7, 1),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 7),
            temporal_delimiter_obu(),
            frame_obu_direct_seq_ref(REGULAR_TILE_GROUP_HEADER, 7)
        ];
        let report = validate(&data);
        assert!(
            report
                .errors()
                .any(|d| d.rule_id == RAP_RULE && d.message.contains("seq_header_id 7")),
            "The layer 0 reference needs its own copy of sequence header 7. {report}"
        );
    }
}

#[test]
fn rap_replay_reference_must_satisfy_every_governing_anchor_not_just_newest() {
    let data = obus![
        td_and_seq(3),
        seq_obu(7),
        temporal_delimiter_obu(),
        seq_obu(3),
        frame_obu_direct_seq_ref(CLK_HEADER, 3),
        temporal_delimiter_obu(),
        seq_obu(3),
        seq_obu(7),
        frame_obu_direct_seq_ref(CLK_HEADER, 3),
        frame_obu_direct_seq_ref(LEADING_TILE_GROUP_HEADER, 3),
        temporal_delimiter_obu(),
        frame_obu_direct_seq_ref(REGULAR_TILE_GROUP_HEADER, 7)
    ];
    let report = validate(&data);
    assert!(
        report.errors().any(|d| {
            d.rule_id == RAP_RULE
                && d.message.contains("seq_header_id 7")
                && d.message.contains("random access point at temporal unit 2")
        }),
        "a reference satisfied by the newest anchor must still fire against an OLDER \
         governing anchor it cannot satisfy, naming that older start point (§ 7.3.8.1 \
         'any random access point'); report was: {report}"
    );
    assert!(
        !report.errors().any(|d| {
            d.rule_id == RAP_RULE
                && d.message.contains("seq_header_id 7")
                && d.message.contains("random access point at temporal unit 3")
        }),
        "the newest anchor is satisfied and must not fire; report was: {report}"
    );
}

#[test]
fn rap_replay_layers_cases_2() {
    {
        let data = obus![
            td_and_seq(3),
            seq_obu(7),
            temporal_delimiter_obu(),
            seq_obu(3),
            frame_obu_direct_seq_ref(CLK_HEADER, 3),
            temporal_delimiter_obu(),
            seq_obu(3),
            seq_obu(7),
            frame_obu_direct_seq_ref(CLK_HEADER, 3),
            temporal_delimiter_obu(),
            frame_obu_direct_seq_ref(REGULAR_TILE_GROUP_HEADER, 7)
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
            seq_obu_layer(3, 1),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 3),
            frame_obu_direct_seq_ref_layer(6, 0, 0, 1, 3),
            temporal_delimiter_obu(),
            seq_obu_layer(7, 1),
            frame_obu_direct_seq_ref_layer(7, 0, 0, 1, 7),
            temporal_delimiter_obu(),
            frame_obu_direct_seq_ref(REGULAR_TILE_GROUP_HEADER, 7)
        ];
        let report = validate(&data);
        assert!(
            report
                .errors()
                .any(|d| d.rule_id == RAP_RULE && d.message.contains("seq_header_id 7")),
            "a sender layer whose only random access point sits in a post-anchor leading \
         temporal unit is not enabled under the earlier anchor, so its later resend cannot \
         satisfy the reference (§ 7.4.6 + § 7.3.8.1 leading drop); report was: {report}"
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
            seq_obu_layer(3, 1),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 3),
            temporal_delimiter_obu(),
            seq_obu_layer(7, 1),
            frame_obu_direct_seq_ref_layer(7, 0, 0, 1, 7),
            temporal_delimiter_obu(),
            frame_obu_direct_seq_ref(REGULAR_TILE_GROUP_HEADER, 7)
        ];
        let report = validate(&data);
        assert!(
            report
                .errors()
                .any(|d| d.rule_id == RAP_RULE && d.message.contains("seq_header_id 7")),
            "The layer 0 reference needs its own copy of sequence header 7. {report}"
        );
    }
}
