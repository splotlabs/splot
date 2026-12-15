// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

fn fref(hdr: u8, seq: u32) -> Vec<u8> {
    frame_obu_direct_seq_ref(hdr, seq)
}
fn fl(ty: u8, x: u8, seq: u32) -> Vec<u8> {
    frame_obu_direct_seq_ref_layer(ty, 0, 0, x, seq)
}

#[test]
fn rap_replay_layers_batch_1() {
    use crate::options::{ExternalHlsMode, ExternalHlsSet, ValidationOptions};
    let mfh_d = obus![
        td_and_seq(0),
        multi_frame_header_obu(0),
        td(),
        frame_obu_mfh_ref(CLK_HEADER, 1)
    ];
    check_msg(&mfh_d, RAP_RULE, "multi-frame header");
    let opts = ValidationOptions {
        external_hls: ExternalHlsMode::Provided(
            ExternalHlsSet::new().with_operating_point_set(31, 0),
        ),
    };
    assert!(
        !validate_opts(&mfh_d, &opts)
            .errors()
            .any(|d| d.rule_id == RAP_RULE && d.message.contains("multi-frame header"))
    );
    let pre = obus![
        td(),
        global_ops_obu(false, 0, 2),
        seq_obu(3),
        td(),
        seq_obu(3),
        fref(CLK_HEADER, 3),
        td()
    ];
    chk!(ok RAP_RULE; &pre, fref(LEADING_TILE_GROUP_HEADER, 3), brt_dependent_obu(31, 0, 2));
    chk!(msg RAP_RULE, "operating point set"; &pre, fref(REGULAR_TILE_GROUP_HEADER, 3), brt_dependent_obu(31, 0, 2));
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
        fl(4, 3, 9),
        td(),
        &glcr,
        fl(4, 1, 9),
        fl(6, 3, 9),
        td(),
        sequence_header_obu_with_lcr(3, 5)
    ]);
    assert!(
        r.errors().any(|d| d.rule_id == RAP_RULE
            && d.message.contains("global layer configuration record")
            && d.message.contains("lcr_global_config_record_id 5")),
        "{r}"
    );
}

#[test]
fn rap_replay_layers_cases_1() {
    let glcr = global_lcr_obu(5, 0b0010, None);
    let (pre, tail) = (
        obus![
            td_and_seq(3),
            seq_obu(7),
            td(),
            seq_obu(3),
            fref(CLK_HEADER, 3)
        ],
        obus![td(), fref(REGULAR_TILE_GROUP_HEADER, 7)],
    );
    chk_cases! {
        RAP_RULE =>
            [td(), &glcr, seq_obu_layer(9, 1), td(), &glcr, seq_obu_layer(9, 1), fl(4, 1, 9), sequence_header_obu_with_lcr(1, 5), fl(6, 3, 9)] => false,
            [td_and_seq(7), td(), seq_obu(7), fref(CLK_HEADER, 7), td(), seq_obu(7), fref(LEADING_TILE_GROUP_HEADER, 7), td(), fref(REGULAR_TILE_GROUP_HEADER, 7)] => false,
            [&pre, td(), seq_obu(3), seq_obu(7), fref(CLK_HEADER, 3), &tail] => false;
    }
    macro_rules! rap_mids { ($([$($m:expr),+]);+ $(;)?) => { $(chk!(msg RAP_RULE, "seq_header_id 7"; &pre, $($m),+, &tail);)+ }; }
    rap_mids! {
        [td(), seq_obu_layer(7, 1), fl(7, 1, 7)]; [td(), seq_obu_layer(7, 1), fl(4, 1, 7)];
        [td(), seq_obu(7), fref(LEADING_TILE_GROUP_HEADER, 7)]; [seq_obu_layer(7, 1)]; [seq_obu_layer(7, 1), fl(4, 1, 7)];
        [td(), seq_obu_layer(3, 1), fl(4, 1, 3), fl(6, 1, 3), td(), seq_obu_layer(7, 1), fl(7, 1, 7)];
        [td(), seq_obu_layer(3, 1), fl(4, 1, 3), td(), seq_obu_layer(7, 1), fl(7, 1, 7)];
    }
    let r = validate(&obus![
        &pre,
        td(),
        seq_obu(3),
        seq_obu(7),
        fref(CLK_HEADER, 3),
        fref(LEADING_TILE_GROUP_HEADER, 3),
        &tail
    ]);
    let has_tu = |tu: &str| {
        r.errors().any(|d| {
            d.rule_id == RAP_RULE && d.message.contains("seq_header_id 7") && d.message.contains(tu)
        })
    };
    assert!(
        has_tu("random access point at temporal unit 2")
            && !has_tu("random access point at temporal unit 3"),
        "{r}"
    );
}
