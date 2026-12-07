// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(in crate::validator::tests) fn level_2_0_stream(width: u32, height: u32) -> Vec<u8> {
    let seq = AnnexASeq {
        level_idx: 0,
        frame_dim_bits_minus_1: 9,
        max_frame_width_minus_1: 1023,
        max_frame_height_minus_1: 1023,
        ..AnnexASeq::base()
    };
    let mut data = td_and_annex_a_seq(seq);
    let (col, row) = annex_a_single_tile_increments(width, height);
    data.extend(annex_a_frame_obu(0, width, height, 10, col, row));
    data
}

#[test]
fn annex_a_levels_batch_1() {
    {
        {
            let report = validate(&level_2_0_stream(641, 16));
            assert_err_msg(&report, "annex-a/frame-size-exceeds-level", "MaxHSize");
        }
        assert_no_err(
            &validate(&level_2_0_stream(640, 16)),
            "annex-a/frame-size-exceeds-level",
        );
        {
            let report = validate(&level_2_0_stream(640, 640));
            assert_err_msg(&report, "annex-a/frame-size-exceeds-level", "MaxPicSize");
        }
        {
            assert_err_sec(
                &validate(&level_2_0_stream(8, 16)),
                "annex-a/frame-size-below-minimum",
                "A.4",
            );
        }
        assert_no_err(
            &validate(&level_2_0_stream(16, 16)),
            "annex-a/frame-size-below-minimum",
        );
    }
    {
        let seq = AnnexASeq {
            level_idx: 31,
            frame_dim_bits_minus_1: 11,
            max_frame_width_minus_1: 4095,
            max_frame_height_minus_1: 4095,
            ..AnnexASeq::base()
        };
        let data = obus![
            td_and_annex_a_seq(seq),
            annex_a_frame_obu(0, 4000, 4000, 12, 1, 1)
        ];
        let report = validate(&data);
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("annex-a/frame-size-")),
            "level 31 disables all level-limit checks; report was: {report}"
        );
        assert_no_err(&report, "annex-a/tile-count-exceeds-level");
    }
    {
        let seq = AnnexASeq {
            level_idx: 22,
            frame_dim_bits_minus_1: 9,
            max_frame_width_minus_1: 1023,
            max_frame_height_minus_1: 1023,
            ..AnnexASeq::base()
        };
        let data = obus![
            td_and_annex_a_seq(seq),
            annex_a_frame_obu(0, 640, 640, 10, 1, 1)
        ];
        let report = validate(&data);
        assert_no_err(&report, "annex-a/frame-size-exceeds-level");
        assert_err(&report, "annex-a/level-reserved");
    }
    {
        let data = obus![temporal_delimiter_obu(), ops_obu_with_level(25)];
        let report = validate(&data);
        assert!(
            report.errors().any(|d| {
                d.rule_id == "annex-a/level-reserved"
                    && d.message.contains("ops_level_idx")
                    && d.spec_section.as_deref() == Some("A.4")
            }),
            "report was: {report}"
        );
    }
    {
        let data = obus![temporal_delimiter_obu(), ops_obu_with_level(4)];
        assert_no_err(&validate(&data), "annex-a/level-reserved");
    }
    {
        let data = obus![temporal_delimiter_obu(), ops_obu_with_level_tier(3, true)];
        let report = validate(&data);
        let high_tier: Vec<_> = report
            .warnings()
            .filter(|d| d.rule_id == "annex-a/high-tier-below-4-0")
            .collect();
        assert_eq!(
            high_tier.len(),
            1,
            "exactly one high-tier-below-4.0 warning; report was: {report}"
        );
        let warning = high_tier[0];
        assert_eq!(warning.spec_section.as_deref(), Some("A.4"));
        assert!(
            warning.message.contains("ops_tier_flag")
                && warning.message.contains("ops_level_idx 3"),
            "message names ops_tier_flag/ops_level_idx; report was: {report}"
        );
    }
    {
        let data = obus![temporal_delimiter_obu(), ops_obu_with_level_tier(4, true)];
        let report = validate(&data);
        assert!(
            report
                .warnings()
                .all(|d| d.rule_id != "annex-a/high-tier-below-4-0"),
            "High tier at level 4.0 is allowed; report was: {report}"
        );
    }
    {
        let data = obus![temporal_delimiter_obu(), ops_obu_with_level_tier(3, false)];
        let report = validate(&data);
        assert!(
            report
                .warnings()
                .all(|d| d.rule_id != "annex-a/high-tier-below-4-0"),
            "Main tier below 4.0 is fine; report was: {report}"
        );
    }
}

pub(in crate::validator::tests) fn ops_obu_with_level(level_idx: u32) -> Vec<u8> {
    ops_obu_with_level_tier(level_idx, false)
}

pub(in crate::validator::tests) fn ops_obu_with_level_tier(
    level_idx: u32,
    high_tier: bool,
) -> Vec<u8> {
    ops_obu_with_profile_level_tier(0, level_idx, high_tier)
}

pub(in crate::validator::tests) fn ops_obu_with_profile_level_tier(
    profile_idc: u32,
    level_idx: u32,
    high_tier: bool,
) -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; zeros(5), f(1, 3), zeros(12), bit(1) }
    crate::validator::tests::fixtures::tbits! { bits; zeros(3) }
    let mut body = Bits::default();
    crate::validator::tests::fixtures::tbits! { body; f(profile_idc, 5), f(level_idx, 5) }
    crate::validator::tests::fixtures::tbits! { body; bit(u8::from(high_tier)), zeros(15) }
    crate::validator::tests::fixtures::tbits! { body; align() }
    let body_bytes = (body.bits.len() / 8) as u32;
    bits.f(body_bytes, 8);
    bits.bits.extend_from_slice(&body.bits);
    annex_b_obu_with_header(&layer_obu_header(18, 0, 0, 0), &finish_extensible(bits))
}

#[test]
fn annex_a_levels_batch_2() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            ops_obu_with_profile_level_tier(7, 4, false)
        ];
        let report = validate(&data);
        assert!(
            report.errors().any(|d| {
                d.rule_id == "annex-a/profile-reserved"
                    && d.message.contains("ops_seq_profile_idc")
                    && d.spec_section.as_deref() == Some("A.2")
            }),
            "report was: {report}"
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            ops_obu_with_profile_level_tier(0, 4, false)
        ];
        assert_no_err(&validate(&data), "annex-a/profile-reserved");
    }
}

#[test]
fn frame_allocations_follow_the_whole_temporal_unit_and_descriptor_order() {
    use splot_core::annexb::parse_annex_b_obus;
    use splot_core::types::ObuType;
    let source = include_bytes!(
        "../../../../../tests/conformance/vectors/valid/syn-msdo-two-streams-8bit.obu"
    );
    let mut units = splot_core::stream_reader::TemporalUnitReader::new(&source[..]);
    let first = units.next_temporal_unit().unwrap().unwrap().bytes.to_vec();
    let second = units.next_temporal_unit().unwrap().unwrap().bytes;
    let records = |data: &[u8]| {
        let mut start = 0;
        parse_annex_b_obus(data)
            .unwrap()
            .into_iter()
            .map(|obu| {
                let end = (obu.offset.get() + u64::from(obu.size)) as usize;
                let bytes = data[start..end].to_vec();
                start = end;
                (obu.header, bytes)
            })
            .collect::<Vec<_>>()
    };
    let first = records(&first);
    let second = records(second);
    let (_, regular_bytes) = second
        .iter()
        .find(|(h, _)| h.obu_type == ObuType::RegularTileGroup && h.extended_layer_id.get() == 3)
        .unwrap();
    let (_, later_key) = first
        .iter()
        .find(|(h, _)| h.obu_type == ObuType::ClosedLoopKey && h.extended_layer_id.get() == 7)
        .unwrap();
    let descriptor = msdo_with_allocation(0, true, &[(3, 0, 0, 0), (7, 0, 0, 0)], Some(1), 0);
    for (initial, before, after, late_rap, expected) in [
        (false, true, false, true, true),
        (false, true, false, false, false),
        (true, false, false, true, false),
        (true, false, false, false, true),
        (false, false, true, true, false),
        (true, false, true, true, true),
    ] {
        let mut data = Vec::new();
        for (header, bytes) in &first {
            if header.obu_type != ObuType::Msdo {
                data.extend(bytes);
            } else if initial {
                data.extend(&descriptor);
            }
        }
        data.extend(temporal_delimiter_obu());
        if before {
            data.extend(&descriptor);
        }
        let target = data.len() as u64 + parse_annex_b_obus(regular_bytes).unwrap()[0].offset.get();
        data.extend(regular_bytes);
        if after {
            data.extend(&descriptor);
        }
        if late_rap {
            data.extend(later_key);
        }
        let validator = Validator::new(false);
        for report in [
            validator.validate_bytes(&data),
            validator.validate_reader(&data[..]).unwrap(),
        ] {
            let found = report.errors().any(|d| {
                d.rule_id == "annex-a/tile-count-exceeds-level"
                    && d.byte_offset.is_some_and(|offset| offset.get() == target)
            });
            assert_eq!(
                found, expected,
                "initial={initial} before={before} after={after} late_rap={late_rap}: {report}"
            );
        }
    }
}

#[test]
fn even_allocation_limits_width_and_reference_slots() {
    let header = annex_a_seq_obu(AnnexASeq {
        level_idx: 4,
        frame_dim_bits_minus_1: 9,
        max_frame_width_minus_1: 999,
        max_frame_height_minus_1: 599,
        ..AnnexASeq::base()
    });
    for (width, with_msdo, expected_width, expected_refs) in [
        (576, true, false, true),
        (577, true, true, true),
        (577, false, false, false),
    ] {
        let mut data = temporal_delimiter_obu();
        if with_msdo {
            data.extend(msdo_obu_configured(0, true, &[(0, 0, 4, 0), (1, 0, 4, 0)]));
        }
        data.extend(&header);
        let (col, row) = annex_a_single_tile_increments(width, 16);
        data.extend(annex_a_frame_obu(0, width, 16, 10, col, row));
        let report = validate(&data);
        assert_eq!(
            report
                .errors()
                .any(|d| d.rule_id == "annex-a/frame-size-exceeds-level"
                    && d.message.contains("MaxHSize 576")),
            expected_width,
            "{report}"
        );
        assert_eq!(
            report
                .errors()
                .any(|d| d.rule_id == "annex-a/reference-count-exceeds-level"
                    && d.message.contains("MaxLevelRefFrames 7")),
            expected_refs,
            "{report}"
        );
    }
}
