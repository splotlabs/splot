// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

#[test]
fn lcr_rep_info_batch_1() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            local_lcr_obu_with_rep_info(0, 5, 1920, 8, None, None),
            seq_header_rep_payload(SeqRep {
                seq_header_id: 0,
                seq_lcr_id: 5,
                width_minus_1: 15,
                height_minus_1: 7,
                chroma_format_idc: 0,
                bit_depth_idc: 0,
                cropping: None,
            }),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ];
        let report = validate(&data);
        assert_err(&report, "lcr/rep-info-mismatch");
        assert_err_msg(&report, "lcr/rep-info-mismatch", "lcr_max_pic_width");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            local_lcr_obu_with_rep_info(0, 5, 16, 999, Some((1, 2)), None,),
            seq_header_rep_payload(SeqRep {
                seq_header_id: 0,
                seq_lcr_id: 5,
                width_minus_1: 15,
                height_minus_1: 7,
                chroma_format_idc: 0,
                bit_depth_idc: 0,
                cropping: None,
            }),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ];
        let report = validate(&data);
        assert_err_msg(&report, "lcr/rep-info-mismatch", "lcr_max_pic_height");
        assert_err_msg(&report, "lcr/rep-info-mismatch", "lcr_bit_depth_idc");
        assert_err_msg(&report, "lcr/rep-info-mismatch", "lcr_chroma_format_idc");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            local_lcr_obu_with_rep_info(0, 5, 16, 8, None, Some((0, 0, 0, 0)),),
            seq_header_rep_payload(SeqRep {
                seq_header_id: 0,
                seq_lcr_id: 5,
                width_minus_1: 15,
                height_minus_1: 7,
                chroma_format_idc: 0,
                bit_depth_idc: 0,
                cropping: None,
            }),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ];
        assert_err_msg(
            &validate(&data),
            "lcr/rep-info-mismatch",
            "lcr_cropping_window_present_flag",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            local_lcr_obu_with_rep_info(0, 5, 16, 8, None, Some((1, 0, 0, 0)),),
            seq_header_rep_payload(SeqRep {
                seq_header_id: 0,
                seq_lcr_id: 5,
                width_minus_1: 15,
                height_minus_1: 7,
                chroma_format_idc: 0,
                bit_depth_idc: 0,
                cropping: None,
            }),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ];
        let report = validate(&data);
        assert_err_msg(
            &report,
            "lcr/rep-info-mismatch",
            "lcr_cropping_window_present_flag",
        );
        assert_err_msg(
            &report,
            "lcr/rep-info-mismatch",
            "lcr_cropping_win_left_offset",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            local_lcr_obu_with_rep_info(0, 5, 16, 8, None, Some((1, 2, 9, 4)),),
            seq_header_rep_payload(SeqRep {
                seq_header_id: 0,
                seq_lcr_id: 5,
                width_minus_1: 15,
                height_minus_1: 7,
                chroma_format_idc: 0,
                bit_depth_idc: 0,
                cropping: Some((1, 2, 3, 4)),
            }),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ];
        assert_err_msg(
            &validate(&data),
            "lcr/rep-info-mismatch",
            "lcr_cropping_win_top_offset",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            local_lcr_obu_with_rep_info(0, 5, 16, 8, Some((0, 0)), Some((1, 2, 3, 4)),),
            seq_header_rep_payload(SeqRep {
                seq_header_id: 0,
                seq_lcr_id: 5,
                width_minus_1: 15,
                height_minus_1: 7,
                chroma_format_idc: 0,
                bit_depth_idc: 0,
                cropping: Some((1, 2, 3, 4)),
            }),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ];
        assert_no_err(&validate(&data), "lcr/rep-info-mismatch");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            local_lcr_obu_with_rep_info(0, 5, 16, 8, None, None),
            seq_header_rep_payload(SeqRep {
                seq_header_id: 0,
                seq_lcr_id: 5,
                width_minus_1: 15,
                height_minus_1: 7,
                chroma_format_idc: 2,
                bit_depth_idc: 1,
                cropping: None,
            }),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ];
        assert_no_err(&validate(&data), "lcr/rep-info-mismatch");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            local_lcr_obu(0, 0, 5, None),
            seq_header_rep_payload(SeqRep {
                seq_header_id: 0,
                seq_lcr_id: 5,
                width_minus_1: 15,
                height_minus_1: 7,
                chroma_format_idc: 0,
                bit_depth_idc: 0,
                cropping: None,
            }),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ];
        assert_no_err(&validate(&data), "lcr/rep-info-mismatch");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            global_lcr_obu_with_rep_info(5, 0, 1920, 8, None, None),
            seq_header_rep_payload(SeqRep {
                seq_header_id: 0,
                seq_lcr_id: 5,
                width_minus_1: 15,
                height_minus_1: 7,
                chroma_format_idc: 0,
                bit_depth_idc: 0,
                cropping: None,
            }),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ];
        assert_err_msg(
            &validate(&data),
            "lcr/rep-info-mismatch",
            "lcr_max_pic_width",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            local_lcr_obu_with_rep_info(0, 5, 1920, 8, None, None),
            seq_header_rep_payload(SeqRep {
                seq_header_id: 0,
                seq_lcr_id: 5,
                width_minus_1: 15,
                height_minus_1: 7,
                chroma_format_idc: 0,
                bit_depth_idc: 0,
                cropping: None,
            }),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ];
        assert_err_count(&validate(&data), "lcr/rep-info-mismatch", 1);
    }
}

#[test]
fn lcr_rep_info_diagnostic_points_at_lcr_obu() {
    let td = temporal_delimiter_obu();
    let lcr = local_lcr_obu_with_rep_info(0, 5, 1920, 8, None, None);
    let seq_start = (td.len() + lcr.len()) as u64;
    let mut data = td;
    data.extend(lcr);
    data.extend(seq_header_rep_payload(SeqRep {
        seq_header_id: 0,
        seq_lcr_id: 5,
        width_minus_1: 15,
        height_minus_1: 7,
        chroma_format_idc: 0,
        bit_depth_idc: 0,
        cropping: None,
    }));
    data.extend(frame_obu_direct_seq_ref(CLK_HEADER, 0));
    let report = validate(&data);
    let offsets: Vec<_> = report
        .errors()
        .filter(|d| d.rule_id == "lcr/rep-info-mismatch")
        .map(|d| d.byte_offset)
        .collect();
    assert!(
        matches!(offsets.as_slice(), [Some(offset)] if offset.get() < seq_start),
        "the diagnostic must point at the LCR OBU (before byte {seq_start}); report: {report}"
    );
}

#[test]
fn lcr_rep_info_unconfirmed_activation_is_silent_then_fires_on_frame() {
    let mut data = temporal_delimiter_obu();
    data.extend(local_lcr_obu_with_rep_info(0, 5, 1920, 8, None, None));
    data.extend(seq_header_rep_payload(SeqRep {
        seq_header_id: 0,
        seq_lcr_id: 0,
        width_minus_1: 15,
        height_minus_1: 7,
        chroma_format_idc: 0,
        bit_depth_idc: 0,
        cropping: None,
    }));
    data.extend(seq_header_rep_payload(SeqRep {
        seq_header_id: 1,
        seq_lcr_id: 5,
        width_minus_1: 15,
        height_minus_1: 7,
        chroma_format_idc: 0,
        bit_depth_idc: 0,
        cropping: None,
    }));
    assert_no_err(&validate(&data), "lcr/rep-info-mismatch");
    data.extend(frame_obu_direct_seq_ref(CLK_HEADER, 1));
    assert_err(&validate(&data), "lcr/rep-info-mismatch");
}

#[test]
fn lcr_rep_info_redefinition_rechecks_affected_layer() {
    let data = obus![
        temporal_delimiter_obu(),
        local_lcr_obu_with_rep_info(0, 5, 16, 8, None, None),
        seq_header_rep_payload(SeqRep {
            seq_header_id: 0,
            seq_lcr_id: 5,
            width_minus_1: 15,
            height_minus_1: 7,
            chroma_format_idc: 0,
            bit_depth_idc: 0,
            cropping: None,
        }),
        local_lcr_obu_with_rep_info(0, 5, 1920, 8, None, None),
        seq_header_rep_payload(SeqRep {
            seq_header_id: 0,
            seq_lcr_id: 5,
            width_minus_1: 15,
            height_minus_1: 7,
            chroma_format_idc: 0,
            bit_depth_idc: 0,
            cropping: None,
        }),
        frame_obu_direct_seq_ref(CLK_HEADER, 0)
    ];
    assert_err_count(&validate(&data), "lcr/rep-info-mismatch", 1);
}

#[test]
fn lcr_rep_info_redefinition_changes_only_its_extended_layer() {
    let data = obus![
        temporal_delimiter_obu(),
        local_lcr_obu_with_rep_info(0, 5, 16, 8, None, None),
        seq_header_rep_obu_for_xlayer(
            0,
            SeqRep {
                seq_header_id: 0,
                seq_lcr_id: 5,
                width_minus_1: 15,
                height_minus_1: 7,
                chroma_format_idc: 0,
                bit_depth_idc: 0,
                cropping: None,
            },
        ),
        local_lcr_obu_with_rep_info(1, 5, 16, 8, None, None),
        seq_header_rep_obu_for_xlayer(
            1,
            SeqRep {
                seq_header_id: 0,
                seq_lcr_id: 5,
                width_minus_1: 15,
                height_minus_1: 7,
                chroma_format_idc: 0,
                bit_depth_idc: 0,
                cropping: None,
            },
        ),
        temporal_delimiter_obu(),
        frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
        frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 0),
        temporal_delimiter_obu(),
        seq_header_rep_obu_for_xlayer(
            0,
            SeqRep {
                seq_header_id: 0,
                seq_lcr_id: 5,
                width_minus_1: 7,
                height_minus_1: 7,
                chroma_format_idc: 0,
                bit_depth_idc: 0,
                cropping: None,
            },
        ),
        frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0)
    ];
    let report = validate(&data);
    let mismatches: Vec<_> = report
        .errors()
        .filter(|d| {
            d.rule_id == "lcr/rep-info-mismatch" && d.spec_section.as_deref() == Some("6.8.8")
        })
        .collect();
    assert_eq!(mismatches.len(), 1, "{report}");
    assert!(
        mismatches[0].message.contains("extended layer 0"),
        "{report}"
    );
}

#[test]
fn lcr_rep_info_batch_2() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            local_lcr_obu_with_rep_info(0, 5, 1920, 8, None, None),
            seq_header_rep_payload(SeqRep {
                seq_header_id: 0,
                seq_lcr_id: 5,
                width_minus_1: 15,
                height_minus_1: 7,
                chroma_format_idc: 0,
                bit_depth_idc: 0,
                cropping: None,
            }),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ];
        assert!(
            has_error(&validate(&data), "lcr/rep-info-mismatch"),
            "the in-band rep-info mismatch must fire under Disabled"
        );
        let options = ext_hls_empty();
        assert_no_err(&validate_opts(&data, &options), "lcr/rep-info-mismatch");
    }
    {
        use crate::options::{ExternalHlsMode, ExternalHlsSet, ValidationOptions};
        let data = obus![
            temporal_delimiter_obu(),
            local_lcr_obu_with_rep_info(0, 5, 1920, 8, None, None),
            seq_header_rep_payload(SeqRep {
                seq_header_id: 0,
                seq_lcr_id: 5,
                width_minus_1: 15,
                height_minus_1: 7,
                chroma_format_idc: 0,
                bit_depth_idc: 0,
                cropping: None,
            }),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ];
        let options = ValidationOptions {
            external_hls: ExternalHlsMode::Provided(
                ExternalHlsSet::new().with_operating_point_set(0, 3),
            ),
        };
        assert_no_err(&validate_opts(&data, &options), "lcr/rep-info-mismatch");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(1, 1)),
            annex_b_obu(0x04, &sequence_header_payload_mlayer_dep_cleared(1),),
            local_ops_mlayer_obu(0, 0, 0b10, &[0b1]),
            frame_obu_direct_seq_ref(CLK_HEADER, 1)
        ];
        assert_no_err(&validate(&data), "ops/mlayer-dependency-missing");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(1, 1)),
            annex_b_obu(0x04, &sequence_header_payload_mlayer_dep_cleared(1),),
            local_ops_mlayer_obu(0, 0, 0b10, &[0b1]),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ];
        assert_err_count(&validate(&data), "ops/mlayer-dependency-missing", 1);
    }
}

pub(in crate::validator::tests) fn td_and_seq_header_mlayer_dependent() -> Vec<u8> {
    td_and_seq_header(0, 0, 1)
}

#[test]
fn lcr_rep_info_cases_1() {
    {
        let data = obus![
            td_and_seq_header_mlayer_dependent(),
            frame_obu_direct_seq_ref_layer(10, 0, 1, 0, 0)
        ];
        let report = validate(&data);
        assert_err_sec(
            &report,
            "frame-header/switch-or-ras-mlayer-dependency-not-self-contained",
            "6.4.1",
        );
    }
    {
        let data = obus![
            td_and_seq_header_mlayer_dependent(),
            frame_obu_direct_seq_ref_layer(21, 0, 1, 0, 0)
        ];
        assert_err_sec(
            &validate(&data),
            "frame-header/switch-or-ras-mlayer-dependency-not-self-contained",
            "6.4.1",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_mlayer_dep_cleared(0),),
            frame_obu_direct_seq_ref_layer(21, 0, 1, 0, 0)
        ];
        assert_no_err(
            &validate(&data),
            "frame-header/switch-or-ras-mlayer-dependency-not-self-contained",
        );
    }
    {
        let data = obus![
            td_and_seq_header_mlayer_dependent(),
            frame_obu_direct_seq_ref_layer(10, 0, 0, 0, 0)
        ];
        assert_no_err(
            &validate(&data),
            "frame-header/switch-or-ras-mlayer-dependency-not-self-contained",
        );
    }
}

pub(in crate::validator::tests) fn seq_header_payload_seqmaxcnt_one() -> Vec<u8> {
    seq_header_payload_seqmaxcnt_one_id(0)
}

pub(in crate::validator::tests) fn seq_header_payload_seqmaxcnt_one_id(
    seq_header_id: u32,
) -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; uvlc(seq_header_id), zeros(11), uvlc(0) }
    crate::validator::tests::fixtures::tbits! { bits; uvlc(0), zeros(6), f(1, 3), f(0, 1) }
    crate::validator::tests::fixtures::tbits! { bits; bit(1), f(3, 4), f(3, 4), f(15, 4) }
    crate::validator::tests::fixtures::tbits! { bits; f(7, 4), zeros(4) }
    append_non_single_child_configs(&mut bits);
    bits.into_bytes()
}

pub(in crate::validator::tests) fn seq_header_payload_seqmaxcnt_two() -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; uvlc(0), zeros(11), uvlc(0), uvlc(0) }
    crate::validator::tests::fixtures::tbits! { bits; zeros(6), f(2, 3) }
    crate::validator::tests::fixtures::tbits! { bits; f(1, ceil_log2_u32(3)), bit(1), f(3, 4) }
    crate::validator::tests::fixtures::tbits! { bits; f(3, 4), f(15, 4), f(7, 4), zeros(4) }
    append_non_single_child_configs(&mut bits);
    bits.into_bytes()
}
