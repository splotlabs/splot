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
        td(),
        frame_obu_mfh_ref(CLK_HEADER, 1)
    ];
    check_msg(&data, RAP_RULE, "multi-frame header");
    let opts = ValidationOptions {
        external_hls: ExternalHlsMode::Provided(
            ExternalHlsSet::new().with_operating_point_set(31, 0),
        ),
    };
    assert!(
        !validate_opts(&data, &opts)
            .errors()
            .any(|d| d.rule_id == RAP_RULE && d.message.contains("multi-frame header"))
    );
}

#[test]
fn rap_replay_layers_batch_1() {
    let prefix = obus![
        td(),
        global_ops_obu(false, 0, 2),
        seq_obu(3),
        td(),
        seq_obu(3),
        frame_obu_direct_seq_ref(CLK_HEADER, 3),
        td()
    ];
    check_ok(
        &obus![
            &prefix,
            frame_obu_direct_seq_ref(LEADING_TILE_GROUP_HEADER, 3),
            brt_dependent_obu(31, 0, 2)
        ],
        RAP_RULE,
    );
    check_msg(
        &obus![
            &prefix,
            frame_obu_direct_seq_ref(REGULAR_TILE_GROUP_HEADER, 3),
            brt_dependent_obu(31, 0, 2)
        ],
        RAP_RULE,
        "operating point set",
    );
}

#[test]
fn rap_replay_global_resend_in_mixed_leading_tu_not_visible_to_earlier_anchor() {
    let glcr = global_lcr_obu(5, 0b1010, None);
    let r = validate(&obus![
        td(),
        &glcr,
        sequence_header_obu_with_lcr(3, 5),
        seq_obu_layer(9, 3),
        td(),
        seq_obu_layer(9, 3),
        frame_obu_direct_seq_ref_layer(4, 0, 0, 3, 9),
        td(),
        &glcr,
        frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 9),
        frame_obu_direct_seq_ref_layer(6, 0, 0, 3, 9),
        td(),
        sequence_header_obu_with_lcr(3, 5)
    ]);
    assert!(
        r.errors().any(|d| {
            d.rule_id == RAP_RULE
                && d.message.contains("global layer configuration record")
                && d.message.contains("lcr_global_config_record_id 5")
        }),
        "{r}"
    );
}

#[test]
fn rap_replay_layers_cases_1() {
    let glcr = global_lcr_obu(5, 0b0010, None);
    check_ok(
        &obus![
            td(),
            &glcr,
            seq_obu_layer(9, 1),
            td(),
            &glcr,
            seq_obu_layer(9, 1),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 9),
            sequence_header_obu_with_lcr(1, 5),
            frame_obu_direct_seq_ref_layer(6, 0, 0, 3, 9)
        ],
        RAP_RULE,
    );
    check_ok(
        &obus![
            td_and_seq(7),
            td(),
            seq_obu(7),
            frame_obu_direct_seq_ref(CLK_HEADER, 7),
            td(),
            seq_obu(7),
            frame_obu_direct_seq_ref(LEADING_TILE_GROUP_HEADER, 7),
            td(),
            frame_obu_direct_seq_ref(REGULAR_TILE_GROUP_HEADER, 7)
        ],
        RAP_RULE,
    );
    let pre = obus![
        td_and_seq(3),
        seq_obu(7),
        td(),
        seq_obu(3),
        frame_obu_direct_seq_ref(CLK_HEADER, 3)
    ];
    let tail = obus![td(), frame_obu_direct_seq_ref(REGULAR_TILE_GROUP_HEADER, 7)];
    for mid in [
        obus![
            td(),
            seq_obu_layer(7, 1),
            frame_obu_direct_seq_ref_layer(7, 0, 0, 1, 7)
        ],
        obus![
            td(),
            seq_obu_layer(7, 1),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 7)
        ],
        obus![
            td(),
            seq_obu(7),
            frame_obu_direct_seq_ref(LEADING_TILE_GROUP_HEADER, 7)
        ],
        seq_obu_layer(7, 1),
        obus![
            seq_obu_layer(7, 1),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 7)
        ],
    ] {
        check_msg(&obus![&pre, mid, &tail], RAP_RULE, "seq_header_id 7");
    }
}

#[test]
fn rap_replay_reference_must_satisfy_every_governing_anchor_not_just_newest() {
    let r = validate(&obus![
        td_and_seq(3),
        seq_obu(7),
        td(),
        seq_obu(3),
        frame_obu_direct_seq_ref(CLK_HEADER, 3),
        td(),
        seq_obu(3),
        seq_obu(7),
        frame_obu_direct_seq_ref(CLK_HEADER, 3),
        frame_obu_direct_seq_ref(LEADING_TILE_GROUP_HEADER, 3),
        td(),
        frame_obu_direct_seq_ref(REGULAR_TILE_GROUP_HEADER, 7)
    ]);
    assert!(
        r.errors().any(|d| d.rule_id == RAP_RULE
            && d.message.contains("seq_header_id 7")
            && d.message.contains("random access point at temporal unit 2")),
        "{r}"
    );
    assert!(
        !r.errors().any(|d| d.rule_id == RAP_RULE
            && d.message.contains("seq_header_id 7")
            && d.message.contains("random access point at temporal unit 3")),
        "{r}"
    );
}

#[test]
fn rap_replay_layers_cases_2() {
    let pre = obus![
        td_and_seq(3),
        seq_obu(7),
        td(),
        seq_obu(3),
        frame_obu_direct_seq_ref(CLK_HEADER, 3)
    ];
    let tail = obus![td(), frame_obu_direct_seq_ref(REGULAR_TILE_GROUP_HEADER, 7)];
    check_ok(
        &obus![
            &pre,
            td(),
            seq_obu(3),
            seq_obu(7),
            frame_obu_direct_seq_ref(CLK_HEADER, 3),
            &tail
        ],
        RAP_RULE,
    );
    for with_lead in [true, false] {
        let mut mid = obus![
            td(),
            seq_obu_layer(3, 1),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 3)
        ];
        if with_lead {
            mid.extend(frame_obu_direct_seq_ref_layer(6, 0, 0, 1, 3));
        }
        mid.extend(obus![
            td(),
            seq_obu_layer(7, 1),
            frame_obu_direct_seq_ref_layer(7, 0, 0, 1, 7)
        ]);
        check_msg(&obus![&pre, mid, &tail], RAP_RULE, "seq_header_id 7");
    }
}
