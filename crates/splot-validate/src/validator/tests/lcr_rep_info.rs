// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

const REP_16X8: SeqRep = SeqRep {
    seq_header_id: 0,
    seq_lcr_id: 5,
    width_minus_1: 15,
    height_minus_1: 7,
    chroma_format_idc: 0,
    bit_depth_idc: 0,
    cropping: None,
};
const REP_RULE: &str = "lcr/rep-info-mismatch";

#[test]
fn lcr_rep_info_batch_1() {
    let clk0 = frame_obu_direct_seq_ref(CLK_HEADER, 0);
    let seq_base = seq_header_rep_obu(0, REP_16X8);
    let seq_crop = seq_header_rep_obu(
        0,
        SeqRep {
            cropping: Some((1, 2, 3, 4)),
            ..REP_16X8
        },
    );

    let r = validate(&obus![
        td(),
        local_lcr_obu_with_rep_info(0, 5, 1920, 8, None, None),
        &seq_base,
        &clk0
    ]);
    assert_err_count(&r, REP_RULE, 1);
    assert_err_msg(&r, REP_RULE, "lcr_max_pic_width");

    let r = validate(&obus![
        td(),
        local_lcr_obu_with_rep_info(0, 5, 16, 999, Some((1, 2)), None),
        &seq_base,
        &clk0
    ]);
    for needle in [
        "lcr_max_pic_height",
        "lcr_bit_depth_idc",
        "lcr_chroma_format_idc",
    ] {
        assert_err_msg(&r, REP_RULE, needle);
    }

    check_msg(
        &obus![
            td(),
            local_lcr_obu_with_rep_info(0, 5, 16, 8, None, Some((0, 0, 0, 0))),
            &seq_base,
            &clk0
        ],
        REP_RULE,
        "lcr_cropping_window_present_flag",
    );
    let r = validate(&obus![
        td(),
        local_lcr_obu_with_rep_info(0, 5, 16, 8, None, Some((1, 0, 0, 0))),
        &seq_base,
        &clk0
    ]);
    assert_err_msg(&r, REP_RULE, "lcr_cropping_window_present_flag");
    assert_err_msg(&r, REP_RULE, "lcr_cropping_win_left_offset");
    check_msg(
        &obus![
            td(),
            local_lcr_obu_with_rep_info(0, 5, 16, 8, None, Some((1, 2, 9, 4))),
            &seq_crop,
            &clk0
        ],
        REP_RULE,
        "lcr_cropping_win_top_offset",
    );
    check_msg(
        &obus![
            td(),
            global_lcr_obu_with_rep_info(5, 0, 1920, 8, None, None),
            &seq_base,
            &clk0
        ],
        REP_RULE,
        "lcr_max_pic_width",
    );

    for data in [
        obus![
            td(),
            local_lcr_obu_with_rep_info(0, 5, 16, 8, Some((0, 0)), Some((1, 2, 3, 4))),
            &seq_crop,
            &clk0
        ],
        obus![
            td(),
            local_lcr_obu_with_rep_info(0, 5, 16, 8, None, None),
            seq_header_rep_obu(
                0,
                SeqRep {
                    chroma_format_idc: 2,
                    bit_depth_idc: 1,
                    ..REP_16X8
                }
            ),
            &clk0
        ],
        obus![td(), local_lcr_obu(0, 0, 5, None), &seq_base, &clk0],
    ] {
        check_ok(&data, REP_RULE);
    }
}

#[test]
fn lcr_rep_info_diagnostic_points_at_lcr_obu() {
    let prefix = obus![td(), local_lcr_obu_with_rep_info(0, 5, 1920, 8, None, None)];
    let seq_start = prefix.len() as u64;
    let r = validate(&obus![
        prefix,
        seq_header_rep_obu(0, REP_16X8),
        frame_obu_direct_seq_ref(CLK_HEADER, 0)
    ]);
    let offs: Vec<_> = r
        .errors()
        .filter(|d| d.rule_id == REP_RULE)
        .map(|d| d.byte_offset)
        .collect();
    assert!(
        matches!(offs.as_slice(), [Some(o)] if o.get() < seq_start),
        "{r}"
    );
}

#[test]
fn lcr_rep_info_unconfirmed_activation_is_silent_then_fires_on_frame() {
    let mut data = obus![
        td(),
        local_lcr_obu_with_rep_info(0, 5, 1920, 8, None, None),
        seq_header_rep_obu(
            0,
            SeqRep {
                seq_lcr_id: 0,
                ..REP_16X8
            }
        ),
        seq_header_rep_obu(
            0,
            SeqRep {
                seq_header_id: 1,
                ..REP_16X8
            }
        )
    ];
    check_ok(&data, REP_RULE);
    data.extend(frame_obu_direct_seq_ref(CLK_HEADER, 1));
    check_err(&data, REP_RULE);
}

#[test]
fn lcr_rep_info_redefinition_rechecks_affected_layer() {
    let s = seq_header_rep_obu(0, REP_16X8);
    check_cnt(
        &obus![
            td(),
            local_lcr_obu_with_rep_info(0, 5, 16, 8, None, None),
            &s,
            local_lcr_obu_with_rep_info(0, 5, 1920, 8, None, None),
            &s,
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ],
        REP_RULE,
        1,
    );
}

#[test]
fn lcr_rep_info_redefinition_changes_only_its_extended_layer() {
    let r = validate(&obus![
        td(),
        local_lcr_obu_with_rep_info(0, 5, 16, 8, None, None),
        seq_header_rep_obu(0, REP_16X8),
        local_lcr_obu_with_rep_info(1, 5, 16, 8, None, None),
        seq_header_rep_obu(1, REP_16X8),
        td(),
        frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
        frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 0),
        td(),
        seq_header_rep_obu(
            0,
            SeqRep {
                width_minus_1: 7,
                ..REP_16X8
            }
        ),
        frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0)
    ]);
    assert_err_sec(&r, REP_RULE, "6.8.8");
    assert_err_count(&r, REP_RULE, 1);
    assert_err_msg(&r, REP_RULE, "extended layer 0");
}

#[test]
fn lcr_rep_info_batch_2() {
    use crate::options::{ExternalHlsMode, ExternalHlsSet, ValidationOptions};
    let data = obus![
        td(),
        local_lcr_obu_with_rep_info(0, 5, 1920, 8, None, None),
        seq_header_rep_obu(0, REP_16X8),
        frame_obu_direct_seq_ref(CLK_HEADER, 0)
    ];
    check_err(&data, REP_RULE);
    for opts in [
        ext_hls_empty(),
        ValidationOptions {
            external_hls: ExternalHlsMode::Provided(
                ExternalHlsSet::new().with_operating_point_set(0, 3),
            ),
        },
    ] {
        assert_no_err(&validate_opts(&data, &opts), REP_RULE);
    }
    let ops_base = obus![
        td(),
        annex_b_obu(0x04, &sequence_header_payload(1, 1)),
        annex_b_obu(0x04, &sequence_header_payload_mlayer_dep_cleared(1)),
        local_ops_mlayer_obu(0, 0, 0b10, &[0b1])
    ];
    check_ok(
        &obus![&ops_base, frame_obu_direct_seq_ref(CLK_HEADER, 1)],
        "ops/mlayer-dependency-missing",
    );
    check_cnt(
        &obus![&ops_base, frame_obu_direct_seq_ref(CLK_HEADER, 0)],
        "ops/mlayer-dependency-missing",
        1,
    );
}

pub(in crate::validator::tests) fn td_and_seq_header_mlayer_dependent() -> Vec<u8> {
    td_and_seq_header(0, 0, 1)
}

#[test]
fn lcr_rep_info_cases_1() {
    let dep = td_and_seq_header_mlayer_dependent();
    let rule = "frame-header/switch-or-ras-mlayer-dependency-not-self-contained";
    check_sec(
        &obus![&dep, frame_obu_direct_seq_ref_layer(10, 0, 1, 0, 0)],
        rule,
        "6.4.1",
    );
    check_sec(
        &obus![&dep, frame_obu_direct_seq_ref_layer(21, 0, 1, 0, 0)],
        rule,
        "6.4.1",
    );
    check_ok(
        &obus![
            td(),
            annex_b_obu(0x04, &sequence_header_payload_mlayer_dep_cleared(0)),
            frame_obu_direct_seq_ref_layer(21, 0, 1, 0, 0)
        ],
        rule,
    );
    check_ok(
        &obus![&dep, frame_obu_direct_seq_ref_layer(10, 0, 0, 0, 0)],
        rule,
    );
}

pub(in crate::validator::tests) fn seq_header_payload_seqmaxcnt_one() -> Vec<u8> {
    seq_header_payload_seqmaxcnt_one_id(0)
}

pub(in crate::validator::tests) fn seq_header_payload_seqmaxcnt_one_id(
    seq_header_id: u32,
) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; uvlc(seq_header_id), zeros(11), uvlc(0), uvlc(0), zeros(6), f(1, 3), f(0, 1), bit(1), f(3, 4), f(3, 4), f(15, 4), f(7, 4), zeros(4) }
    append_non_single_child_configs(&mut b);
    b.into_bytes()
}

pub(in crate::validator::tests) fn seq_header_payload_seqmaxcnt_two() -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; uvlc(0), zeros(11), uvlc(0), uvlc(0), zeros(6), f(2, 3), f(1, ceil_log2_u32(3)), bit(1), f(3, 4), f(3, 4), f(15, 4), f(7, 4), zeros(4) }
    append_non_single_child_configs(&mut b);
    b.into_bytes()
}
