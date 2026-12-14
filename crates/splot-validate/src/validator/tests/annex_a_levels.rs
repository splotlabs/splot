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
    let (col, row) = annex_a_single_tile_increments(width, height);
    obus![
        td_and_annex_a_seq(seq),
        annex_a_frame_obu(0, width, height, 10, col, row)
    ]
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
    let mut b = Bits::default();
    tbits! { b; zeros(5), f(1, 3), zeros(12), bit(1), zeros(3) }
    let mut body = Bits::default();
    tbits! { body; f(profile_idc, 5), f(level_idx, 5), bit(u8::from(high_tier)), zeros(15), align() }
    b.f((body.bits.len() / 8) as u32, 8);
    b.bits.extend_from_slice(&body.bits);
    annex_b_obu_with_header(&layer_obu_header(18, 0, 0, 0), &finish_extensible(b))
}

#[test]
fn annex_a_levels_batch_1() {
    check_msg(
        &level_2_0_stream(641, 16),
        "annex-a/frame-size-exceeds-level",
        "MaxHSize",
    );
    check_ok(
        &level_2_0_stream(640, 16),
        "annex-a/frame-size-exceeds-level",
    );
    check_msg(
        &level_2_0_stream(640, 640),
        "annex-a/frame-size-exceeds-level",
        "MaxPicSize",
    );
    check_sec(
        &level_2_0_stream(8, 16),
        "annex-a/frame-size-below-minimum",
        "A.4",
    );
    check_ok(
        &level_2_0_stream(16, 16),
        "annex-a/frame-size-below-minimum",
    );

    let s31 = AnnexASeq {
        level_idx: 31,
        frame_dim_bits_minus_1: 11,
        max_frame_width_minus_1: 4095,
        max_frame_height_minus_1: 4095,
        ..AnnexASeq::base()
    };
    let r = validate(&obus![
        td_and_annex_a_seq(s31),
        annex_a_frame_obu(0, 4000, 4000, 12, 1, 1)
    ]);
    assert!(
        !r.errors()
            .any(|d| d.rule_id.starts_with("annex-a/frame-size-")),
        "{r}"
    );
    assert_no_err(&r, "annex-a/tile-count-exceeds-level");

    let s22 = AnnexASeq {
        level_idx: 22,
        frame_dim_bits_minus_1: 9,
        max_frame_width_minus_1: 1023,
        max_frame_height_minus_1: 1023,
        ..AnnexASeq::base()
    };
    let r = validate(&obus![
        td_and_annex_a_seq(s22),
        annex_a_frame_obu(0, 640, 640, 10, 1, 1)
    ]);
    assert_no_err(&r, "annex-a/frame-size-exceeds-level");
    assert_err(&r, "annex-a/level-reserved");

    let r = validate(&obus![td(), ops_obu_with_level(25)]);
    assert_err_sec(&r, "annex-a/level-reserved", "A.4");
    assert_err_msg(&r, "annex-a/level-reserved", "ops_level_idx");
    check_ok(
        &obus![td(), ops_obu_with_level(4)],
        "annex-a/level-reserved",
    );

    let r = validate(&obus![td(), ops_obu_with_level_tier(3, true)]);
    let ht: Vec<_> = r
        .warnings()
        .filter(|d| d.rule_id == "annex-a/high-tier-below-4-0")
        .collect();
    assert_eq!(ht.len(), 1, "{r}");
    assert_eq!(ht[0].spec_section.as_deref(), Some("A.4"));
    assert!(
        ht[0].message.contains("ops_tier_flag") && ht[0].message.contains("ops_level_idx 3"),
        "{r}"
    );
    for (lvl, tier) in [(4, true), (3, false)] {
        assert!(!has_warning(
            &validate(&obus![td(), ops_obu_with_level_tier(lvl, tier)]),
            "annex-a/high-tier-below-4-0"
        ));
    }
}

#[test]
fn annex_a_levels_batch_2() {
    let r = validate(&obus![td(), ops_obu_with_profile_level_tier(7, 4, false)]);
    assert_err_sec(&r, "annex-a/profile-reserved", "A.2");
    assert_err_msg(&r, "annex-a/profile-reserved", "ops_seq_profile_idc");
    check_ok(
        &obus![td(), ops_obu_with_profile_level_tier(0, 4, false)],
        "annex-a/profile-reserved",
    );
}

#[test]
fn frame_allocations_follow_the_whole_temporal_unit_and_descriptor_order() {
    use splot_core::{annexb::parse_annex_b_obus, types::ObuType};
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
    let (first, second) = (records(&first), records(second));
    let (_, regular_bytes) = second
        .iter()
        .find(|(h, _)| h.obu_type == ObuType::RegularTileGroup && h.extended_layer_id.get() == 3)
        .unwrap();
    let (_, later_key) = first
        .iter()
        .find(|(h, _)| h.obu_type == ObuType::ClosedLoopKey && h.extended_layer_id.get() == 7)
        .unwrap();
    let desc = msdo_with_allocation(0, true, &[(3, 0, 0, 0), (7, 0, 0, 0)], Some(1), 0);
    for (initial, before, after, late_rap, expected) in [
        (false, true, false, true, true),
        (false, true, false, false, false),
        (true, false, false, true, false),
        (true, false, false, false, true),
        (false, false, true, true, false),
        (true, false, true, true, true),
    ] {
        let mut data = Vec::new();
        for (h, bytes) in &first {
            if h.obu_type != ObuType::Msdo {
                data.extend(bytes);
            } else if initial {
                data.extend(&desc);
            }
        }
        data.extend(td());
        if before {
            data.extend(&desc);
        }
        let target = data.len() as u64 + parse_annex_b_obus(regular_bytes).unwrap()[0].offset.get();
        data.extend(regular_bytes);
        if after {
            data.extend(&desc);
        }
        if late_rap {
            data.extend(later_key);
        }
        let v = Validator::new(false);
        for r in [
            v.validate_bytes(&data),
            v.validate_reader(&data[..]).unwrap(),
        ] {
            let found = r.errors().any(|d| {
                d.rule_id == "annex-a/tile-count-exceeds-level"
                    && d.byte_offset.is_some_and(|o| o.get() == target)
            });
            assert_eq!(
                found, expected,
                "({initial},{before},{after},{late_rap}): {r}"
            );
        }
    }
}

#[test]
fn even_allocation_limits_width_and_reference_slots() {
    let hdr = annex_a_seq_obu(AnnexASeq {
        level_idx: 4,
        frame_dim_bits_minus_1: 9,
        max_frame_width_minus_1: 999,
        max_frame_height_minus_1: 599,
        ..AnnexASeq::base()
    });
    for (width, with_msdo, want_w, want_refs) in [
        (576, true, false, true),
        (577, true, true, true),
        (577, false, false, false),
    ] {
        let mut data = td();
        if with_msdo {
            data.extend(msdo_obu_configured(0, true, &[(0, 0, 4, 0), (1, 0, 4, 0)]));
        }
        let (col, row) = annex_a_single_tile_increments(width, 16);
        data.extend(obus![&hdr, annex_a_frame_obu(0, width, 16, 10, col, row)]);
        let r = validate(&data);
        assert_eq!(
            r.errors()
                .any(|d| d.rule_id == "annex-a/frame-size-exceeds-level"
                    && d.message.contains("MaxHSize 576")),
            want_w,
            "{r}"
        );
        assert_eq!(
            r.errors()
                .any(|d| d.rule_id == "annex-a/reference-count-exceeds-level"
                    && d.message.contains("MaxLevelRefFrames 7")),
            want_refs,
            "{r}"
        );
    }
}
