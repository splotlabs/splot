// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

#[derive(Clone, Copy)]
pub(in crate::validator::tests) struct SeqPtl {
    pub(in crate::validator::tests) seq_header_id: u32,
    pub(in crate::validator::tests) seq_lcr_id: u32,
    pub(in crate::validator::tests) profile: u32,
    pub(in crate::validator::tests) level: u32,
    pub(in crate::validator::tests) tier: u32,
    pub(in crate::validator::tests) max_mlayer_id: u32,
}

pub(in crate::validator::tests) fn seq_header_ptl_payload(p: SeqPtl) -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; uvlc(p.seq_header_id), f(p.profile, 5) }
    crate::validator::tests::fixtures::tbits! { bits; bit(0), f(p.level, 5) }
    if p.level > 3 {
        bits.bit(p.tier as u8);
    }
    crate::validator::tests::fixtures::tbits! { bits; uvlc(0), uvlc(0), f(p.seq_lcr_id, 3) }
    crate::validator::tests::fixtures::tbits! { bits; bit(0), f(1, 2), f(p.max_mlayer_id, 3) }
    if p.max_mlayer_id > 0 {
        bits.f(p.max_mlayer_id, ceil_log2_u32(p.max_mlayer_id + 1));
    }
    crate::validator::tests::fixtures::tbits! { bits; bit(1), f(3, 4), f(3, 4), f(15, 4) }
    crate::validator::tests::fixtures::tbits! { bits; f(7, 4), zeros(3) }
    if p.max_mlayer_id > 0 {
        bits.bit(0);
    }
    bits.bit(0);
    append_non_single_child_configs(&mut bits);
    annex_b_obu(0x04, &bits.into_bytes())
}

#[derive(Clone, Copy)]
pub(in crate::validator::tests) struct SeqRep {
    pub(in crate::validator::tests) seq_header_id: u32,
    pub(in crate::validator::tests) seq_lcr_id: u32,
    pub(in crate::validator::tests) width_minus_1: u32,
    pub(in crate::validator::tests) height_minus_1: u32,
    pub(in crate::validator::tests) chroma_format_idc: u32,
    pub(in crate::validator::tests) bit_depth_idc: u32,
    pub(in crate::validator::tests) cropping: Option<(u32, u32, u32, u32)>,
}

pub(in crate::validator::tests) fn seq_header_rep_payload_bytes(p: SeqRep) -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; uvlc(p.seq_header_id), zeros(11) }
    crate::validator::tests::fixtures::tbits! { bits; uvlc(p.chroma_format_idc) }
    crate::validator::tests::fixtures::tbits! { bits; uvlc(p.bit_depth_idc) }
    crate::validator::tests::fixtures::tbits! { bits; f(p.seq_lcr_id, 3), bit(0), f(1, 2) }
    crate::validator::tests::fixtures::tbits! { bits; f(0, 3), bit(1), f(3, 4), f(3, 4) }
    crate::validator::tests::fixtures::tbits! { bits; f(p.width_minus_1, 4) }
    crate::validator::tests::fixtures::tbits! { bits; f(p.height_minus_1, 4) }
    match p.cropping {
        Some((left, right, top, bottom)) => {
            crate::validator::tests::fixtures::tbits! { bits; bit(1), uvlc(left), uvlc(right) }
            crate::validator::tests::fixtures::tbits! { bits; uvlc(top), uvlc(bottom) }
        }
        None => bits.bit(0),
    }
    bits.zeros(3);
    append_non_single_child_configs(&mut bits);
    bits.into_bytes()
}

pub(in crate::validator::tests) fn seq_header_rep_payload(p: SeqRep) -> Vec<u8> {
    annex_b_obu(0x04, &seq_header_rep_payload_bytes(p))
}

pub(in crate::validator::tests) fn seq_header_rep_obu_for_xlayer(xlayer: u8, p: SeqRep) -> Vec<u8> {
    let payload = seq_header_rep_payload_bytes(p);
    if xlayer == 0 {
        annex_b_obu(0x04, &payload)
    } else {
        annex_b_obu_with_header(&layer_obu_header(1, 0, 0, xlayer), &payload)
    }
}

pub(in crate::validator::tests) fn local_lcr_obu_with_ptl(
    xlayer: u8,
    local_id: u32,
    max_profile: u32,
    max_level: u32,
    max_tier: u32,
    max_mlayer_count: u32,
) -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; f(0, 3), f(local_id, 3), raw("10") }
    crate::validator::tests::fixtures::tbits! { bits; f(max_profile, 5), f(max_level, 5) }
    crate::validator::tests::fixtures::tbits! { bits; bit(max_tier as u8) }
    crate::validator::tests::fixtures::tbits! { bits; f(max_mlayer_count, 3), zeros(14) }
    crate::validator::tests::fixtures::tbits! { bits; align() }
    extensible_obu_tail(&mut bits);
    annex_b_obu_with_header(&layer_obu_header(16, 0, 0, xlayer), &bits.into_bytes())
}

pub(in crate::validator::tests) fn append_lcr_rep_info(
    bits: &mut Bits,
    width: u32,
    height: u32,
    format: Option<(u32, u32)>,
    cropping: Option<(u32, u32, u32, u32)>,
) {
    crate::validator::tests::fixtures::tbits! { bits; uvlc(width), uvlc(height) }
    crate::validator::tests::fixtures::tbits! { bits; bit(u8::from(format.is_some())) }
    crate::validator::tests::fixtures::tbits! { bits; bit(u8::from(cropping.is_some())) }
    if let Some((bit_depth, chroma)) = format {
        crate::validator::tests::fixtures::tbits! { bits; uvlc(bit_depth), uvlc(chroma) }
    }
    if let Some((left, right, top, bottom)) = cropping {
        crate::validator::tests::fixtures::tbits! { bits; uvlc(left), uvlc(right), uvlc(top) }
        crate::validator::tests::fixtures::tbits! { bits; uvlc(bottom) }
    }
}

pub(in crate::validator::tests) fn local_lcr_obu_with_rep_info(
    xlayer: u8,
    local_id: u32,
    width: u32,
    height: u32,
    format: Option<(u32, u32)>,
    cropping: Option<(u32, u32, u32, u32)>,
) -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; f(0, 3), f(local_id, 3), zeros(10) }
    crate::validator::tests::fixtures::tbits! { bits; bit(1), zeros(3) }
    append_lcr_rep_info(&mut bits, width, height, format, cropping);
    bits.align();
    extensible_obu_tail(&mut bits);
    annex_b_obu_with_header(&layer_obu_header(16, 0, 0, xlayer), &bits.into_bytes())
}

pub(in crate::validator::tests) fn global_lcr_obu_with_rep_info(
    global_id: u32,
    target_xlayer: u8,
    width: u32,
    height: u32,
    format: Option<(u32, u32)>,
    cropping: Option<(u32, u32, u32, u32)>,
) -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; f(global_id, 3) }
    crate::validator::tests::fixtures::tbits! { bits; f(1u32 << target_xlayer, 31), zeros(2) }
    crate::validator::tests::fixtures::tbits! { bits; bit(1), zeros(19) }
    let mut body = Bits::default();
    crate::validator::tests::fixtures::tbits! { body; bit(1), zeros(3) }
    append_lcr_rep_info(&mut body, width, height, format, cropping);
    body.align();
    let body_bytes = (body.bits.len() / 8) as u32;
    debug_assert!(
        body_bytes < 128,
        "lcr_global_data_size must fit a single-byte leb128"
    );
    bits.f(body_bytes, 8);
    bits.bits.extend_from_slice(&body.bits);
    extensible_obu_tail(&mut bits);
    annex_b_obu_with_header(&layer_obu_header(16, 0, 0, 31), &bits.into_bytes())
}

pub(in crate::validator::tests) fn global_lcr_obu_with_ptl(
    global_id: u32,
    target_xlayer: u8,
    max_profile: u32,
    max_level: u32,
    max_tier: u32,
    max_mlayer_count: u32,
) -> Vec<u8> {
    global_lcr_obu_agreement(
        global_id,
        1u32 << target_xlayer,
        None,
        Some(&[GlobalPtl {
            seq_profile_idc: max_profile,
            max_level_idx: max_level,
            tier_flag: max_tier as u8,
            max_mlayer_count,
        }]),
        false,
    )
}

#[test]
fn lcr_ptl_batch_1() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            local_lcr_obu_with_ptl(0, 5, 0, 4, 0, 1),
            seq_header_ptl_payload(SeqPtl {
                seq_header_id: 0,
                seq_lcr_id: 5,
                profile: 0,
                level: 8,
                tier: 0,
                max_mlayer_id: 0,
            }),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ];
        assert_err(&validate(&data), "lcr/ptl-level-exceeds-max");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            local_lcr_obu_with_ptl(0, 5, 1, 31, 0, 7),
            seq_header_ptl_payload(SeqPtl {
                seq_header_id: 0,
                seq_lcr_id: 5,
                profile: 3,
                level: 0,
                tier: 0,
                max_mlayer_id: 0,
            }),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ];
        assert_err(&validate(&data), "lcr/ptl-profile-exceeds-max");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            local_lcr_obu_with_ptl(0, 5, 0, 31, 0, 7),
            seq_header_ptl_payload(SeqPtl {
                seq_header_id: 0,
                seq_lcr_id: 5,
                profile: 0,
                level: 5,
                tier: 1,
                max_mlayer_id: 0,
            }),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ];
        assert_err(&validate(&data), "lcr/ptl-tier-exceeds-max");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            local_lcr_obu_with_ptl(0, 5, 0, 31, 0, 1),
            seq_header_ptl_payload(SeqPtl {
                seq_header_id: 0,
                seq_lcr_id: 5,
                profile: 0,
                level: 0,
                tier: 0,
                max_mlayer_id: 1,
            }),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ];
        assert_err(&validate(&data), "lcr/ptl-mlayer-count-exceeds-max");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            local_lcr_obu_with_ptl(0, 5, 2, 5, 1, 2),
            seq_header_ptl_payload(SeqPtl {
                seq_header_id: 0,
                seq_lcr_id: 5,
                profile: 2,
                level: 5,
                tier: 1,
                max_mlayer_id: 1,
            }),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ];
        let report = validate(&data);
        assert!(
            !has_error(&report, "lcr/ptl-profile-exceeds-max")
                && !has_error(&report, "lcr/ptl-level-exceeds-max")
                && !has_error(&report, "lcr/ptl-tier-exceeds-max")
                && !has_error(&report, "lcr/ptl-mlayer-count-exceeds-max"),
            "equality must pass; report was: {report}"
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            local_lcr_obu(0, 0, 5, None),
            seq_header_ptl_payload(SeqPtl {
                seq_header_id: 0,
                seq_lcr_id: 5,
                profile: 4,
                level: 20,
                tier: 0,
                max_mlayer_id: 0,
            })
        ];
        assert_no_errs(
            &validate(&data),
            &["lcr/ptl-level-exceeds-max", "lcr/ptl-profile-exceeds-max"],
        );
    }
    {
        let mut data = temporal_delimiter_obu();
        data.extend(local_lcr_obu_with_ptl(0, 5, 0, 4, 0, 1));
        data.extend(seq_header_ptl_payload(SeqPtl {
            seq_header_id: 0,
            seq_lcr_id: 0,
            profile: 0,
            level: 0,
            tier: 0,
            max_mlayer_id: 0,
        }));
        data.extend(seq_header_ptl_payload(SeqPtl {
            seq_header_id: 1,
            seq_lcr_id: 5,
            profile: 0,
            level: 8,
            tier: 0,
            max_mlayer_id: 0,
        }));
        assert_no_err(&validate(&data), "lcr/ptl-level-exceeds-max");
        data.extend(frame_obu_direct_seq_ref(CLK_HEADER, 1));
        assert_err(&validate(&data), "lcr/ptl-level-exceeds-max");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            global_lcr_obu_with_ptl(5, 0, 0, 4, 0, 1),
            seq_header_ptl_payload(SeqPtl {
                seq_header_id: 0,
                seq_lcr_id: 5,
                profile: 0,
                level: 8,
                tier: 0,
                max_mlayer_id: 0,
            }),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ];
        assert_err(&validate(&data), "lcr/ptl-level-exceeds-max");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            local_lcr_obu_with_ptl(0, 5, 0, 4, 0, 1),
            seq_header_ptl_payload(SeqPtl {
                seq_header_id: 0,
                seq_lcr_id: 5,
                profile: 0,
                level: 8,
                tier: 0,
                max_mlayer_id: 0,
            }),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ];
        assert_err_count(&validate(&data), "lcr/ptl-level-exceeds-max", 1);
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            local_lcr_obu_with_ptl(0, 5, 0, 31, 0, 7),
            seq_header_ptl_payload(SeqPtl {
                seq_header_id: 0,
                seq_lcr_id: 5,
                profile: 0,
                level: 8,
                tier: 0,
                max_mlayer_id: 0,
            }),
            local_lcr_obu_with_ptl(0, 5, 0, 4, 0, 7),
            seq_header_ptl_payload(SeqPtl {
                seq_header_id: 0,
                seq_lcr_id: 5,
                profile: 0,
                level: 8,
                tier: 0,
                max_mlayer_id: 0,
            }),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ];
        assert_err_count(&validate(&data), "lcr/ptl-level-exceeds-max", 1);
    }
}

#[test]
fn lcr_ptl_diagnostic_points_at_lcr_obu() {
    let td = temporal_delimiter_obu();
    let lcr = local_lcr_obu_with_ptl(0, 5, 0, 4, 0, 1);
    let seq_start = (td.len() + lcr.len()) as u64;
    let mut data = td;
    data.extend(lcr);
    data.extend(seq_header_ptl_payload(SeqPtl {
        seq_header_id: 0,
        seq_lcr_id: 5,
        profile: 0,
        level: 8,
        tier: 0,
        max_mlayer_id: 0,
    }));
    data.extend(frame_obu_direct_seq_ref(CLK_HEADER, 0));
    let report = validate(&data);
    let offsets: Vec<_> = report
        .errors()
        .filter(|d| d.rule_id == "lcr/ptl-level-exceeds-max")
        .map(|d| d.byte_offset)
        .collect();
    assert!(
        matches!(offsets.as_slice(), [Some(offset)] if offset.get() < seq_start),
        "the diagnostic must point at the LCR OBU (before byte {seq_start}); report: {report}"
    );
}

#[test]
fn lcr_ptl_batch_2() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            local_lcr_obu_with_ptl(0, 5, 0, 4, 0, 1),
            seq_header_ptl_payload(SeqPtl {
                seq_header_id: 0,
                seq_lcr_id: 5,
                profile: 0,
                level: 8,
                tier: 0,
                max_mlayer_id: 0,
            }),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ];
        assert!(
            has_error(&validate(&data), "lcr/ptl-level-exceeds-max"),
            "the in-band ceiling violation must fire under Disabled"
        );
        let options = ext_hls_empty();
        assert_no_err(&validate_opts(&data, &options), "lcr/ptl-level-exceeds-max");
    }
    {
        use crate::options::{ExternalHlsMode, ExternalHlsSet, ValidationOptions};
        let data = obus![
            temporal_delimiter_obu(),
            local_lcr_obu_with_ptl(0, 5, 0, 4, 0, 1),
            seq_header_ptl_payload(SeqPtl {
                seq_header_id: 0,
                seq_lcr_id: 5,
                profile: 0,
                level: 8,
                tier: 0,
                max_mlayer_id: 0,
            }),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ];
        let options = ValidationOptions {
            external_hls: ExternalHlsMode::Provided(
                ExternalHlsSet::new().with_operating_point_set(0, 3),
            ),
        };
        assert_no_err(&validate_opts(&data, &options), "lcr/ptl-level-exceeds-max");
    }
}
