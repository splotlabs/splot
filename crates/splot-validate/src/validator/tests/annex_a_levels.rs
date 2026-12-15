// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

fn level_2_0_stream(w: u32, h: u32) -> Vec<u8> {
    let seq = AnnexASeq {
        level_idx: 0,
        frame_dim_bits_minus_1: 9,
        max_frame_width_minus_1: 1023,
        max_frame_height_minus_1: 1023,
        ..AnnexASeq::base()
    };
    let (col, row) = annex_a_single_tile_increments(w, h);
    obus![
        td_and_annex_a_seq(seq),
        annex_a_frame_obu(0, w, h, 10, col, row)
    ]
}
fn ops_plt(prof: u32, lvl: u32, high: bool) -> Vec<u8> {
    let (mut b, mut body) = (Bits::default(), Bits::default());
    tbits! { b; zeros(5), f(1, 3), zeros(12), bit(1), zeros(3) }
    tbits! { body; f(prof, 5), f(lvl, 5), bit(u8::from(high)), zeros(15), align() }
    b.f((body.bits.len() / 8) as u32, 8);
    b.bits.extend_from_slice(&body.bits);
    annex_b_obu_with_header(&layer_obu_header(18, 0, 0, 0), &finish_extensible(b))
}

#[test]
fn annex_a_levels_batch_1() {
    chk!(msg "annex-a/frame-size-exceeds-level", "MaxHSize"; level_2_0_stream(641, 16));
    chk!(ok "annex-a/frame-size-exceeds-level"; level_2_0_stream(640, 16));
    chk!(msg "annex-a/frame-size-exceeds-level", "MaxPicSize"; level_2_0_stream(640, 640));
    chk!(sec "annex-a/frame-size-below-minimum", "A.4"; level_2_0_stream(8, 16));
    chk!(ok "annex-a/frame-size-below-minimum"; level_2_0_stream(16, 16));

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
    chk!(both "annex-a/level-reserved", "annex-a/frame-size-exceeds-level"; td_and_annex_a_seq(s22), annex_a_frame_obu(0, 640, 640, 10, 1, 1));

    let r = validate(&obus![td(), ops_plt(0, 25, false)]);
    assert_err_sec(&r, "annex-a/level-reserved", "A.4");
    assert_err_msg(&r, "annex-a/level-reserved", "ops_level_idx");
    chk!(ok "annex-a/level-reserved"; td(), ops_plt(0, 4, false));

    let r = validate(&obus![td(), ops_plt(0, 3, true)]);
    let ht: Vec<_> = r
        .warnings()
        .filter(|d| d.rule_id == "annex-a/high-tier-below-4-0")
        .collect();
    assert!(
        ht.len() == 1
            && ht[0].spec_section.as_deref() == Some("A.4")
            && ht[0].message.contains("ops_tier_flag")
            && ht[0].message.contains("ops_level_idx 3"),
        "{r}"
    );
    for (lvl, tier) in [(4, true), (3, false)] {
        chk!(nowarn "annex-a/high-tier-below-4-0"; td(), ops_plt(0, lvl, tier));
    }
    let r = validate(&obus![td(), ops_plt(7, 4, false)]);
    assert_err_sec(&r, "annex-a/profile-reserved", "A.2");
    assert_err_msg(&r, "annex-a/profile-reserved", "ops_seq_profile_idc");
    chk!(ok "annex-a/profile-reserved"; td(), ops_plt(0, 4, false));

    let hdr = annex_a_seq_obu(AnnexASeq {
        level_idx: 4,
        frame_dim_bits_minus_1: 9,
        max_frame_width_minus_1: 999,
        max_frame_height_minus_1: 599,
        ..AnnexASeq::base()
    });
    for (w, with_msdo, want_w, want_refs) in [
        (576, true, false, true),
        (577, true, true, true),
        (577, false, false, false),
    ] {
        let mut d = td();
        if with_msdo {
            d.extend(msdo_obu_configured(0, true, &[(0, 0, 4, 0), (1, 0, 4, 0)]));
        }
        let (col, row) = annex_a_single_tile_increments(w, 16);
        d.extend(obus![&hdr, annex_a_frame_obu(0, w, 16, 10, col, row)]);
        let r = validate(&d);
        assert_eq!(
            r.errors()
                .any(|e| e.rule_id == "annex-a/frame-size-exceeds-level"
                    && e.message.contains("MaxHSize 576")),
            want_w,
            "{r}"
        );
        assert_eq!(
            r.errors()
                .any(|e| e.rule_id == "annex-a/reference-count-exceeds-level"
                    && e.message.contains("MaxLevelRefFrames 7")),
            want_refs,
            "{r}"
        );
    }
}

#[test]
fn frame_allocations_follow_the_whole_temporal_unit_and_descriptor_order() {
    use splot_core::{annexb::parse_annex_b_obus, types::ObuType};
    let src = include_bytes!(
        "../../../../../tests/conformance/vectors/valid/syn-msdo-two-streams-8bit.obu"
    );
    let mut units = splot_core::stream_reader::TemporalUnitReader::new(&src[..]);
    let first = units.next_temporal_unit().unwrap().unwrap().bytes.to_vec();
    let second = units.next_temporal_unit().unwrap().unwrap().bytes;
    let recs = |data: &[u8]| {
        let mut start = 0;
        parse_annex_b_obus(data)
            .unwrap()
            .into_iter()
            .map(|o| {
                let end = (o.offset.get() + u64::from(o.size)) as usize;
                let b = data[start..end].to_vec();
                start = end;
                (o.header, b)
            })
            .collect::<Vec<_>>()
    };
    let (first, second) = (recs(&first), recs(second));
    let (_, reg) = second
        .iter()
        .find(|(h, _)| h.obu_type == ObuType::RegularTileGroup && h.extended_layer_id.get() == 3)
        .unwrap();
    let (_, late_k) = first
        .iter()
        .find(|(h, _)| h.obu_type == ObuType::ClosedLoopKey && h.extended_layer_id.get() == 7)
        .unwrap();
    let desc = msdo_with_allocation(0, true, &[(3, 0, 0, 0), (7, 0, 0, 0)], Some(1), 0);
    for (init, before, after, late_rap, want) in [
        (false, true, false, true, true),
        (false, true, false, false, false),
        (true, false, false, true, false),
        (true, false, false, false, true),
        (false, false, true, true, false),
        (true, false, true, true, true),
    ] {
        let mut d = Vec::new();
        for (h, b) in &first {
            if h.obu_type != ObuType::Msdo {
                d.extend(b);
            } else if init {
                d.extend(&desc);
            }
        }
        d.extend(td());
        if before {
            d.extend(&desc);
        }
        let target = d.len() as u64 + parse_annex_b_obus(reg).unwrap()[0].offset.get();
        d.extend(reg);
        if after {
            d.extend(&desc);
        }
        if late_rap {
            d.extend(late_k);
        }
        let v = Validator::new(false);
        for r in [v.validate_bytes(&d), v.validate_reader(&d[..]).unwrap()] {
            assert_eq!(
                r.errors()
                    .any(|e| e.rule_id == "annex-a/tile-count-exceeds-level"
                        && e.byte_offset.is_some_and(|o| o.get() == target)),
                want,
                "{r}"
            );
        }
    }
}
