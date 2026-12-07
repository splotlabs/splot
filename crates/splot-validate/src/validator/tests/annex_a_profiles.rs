// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

#[derive(Clone, Copy)]
pub(in crate::validator::tests) struct AnnexASeq {
    pub(in crate::validator::tests) seq_id: u32,
    pub(in crate::validator::tests) profile_idc: u32,
    pub(in crate::validator::tests) level_idx: u32,
    pub(in crate::validator::tests) high_tier: bool,
    pub(in crate::validator::tests) chroma_format_idc: u32,
    pub(in crate::validator::tests) bit_depth_idc: u32,
    pub(in crate::validator::tests) max_frame_width_minus_1: u32,
    pub(in crate::validator::tests) max_frame_height_minus_1: u32,
    pub(in crate::validator::tests) frame_dim_bits_minus_1: u32,
}

impl AnnexASeq {
    pub(in crate::validator::tests) fn base() -> Self {
        Self {
            seq_id: 0,
            profile_idc: 0,
            level_idx: 0,
            high_tier: false,
            chroma_format_idc: 0,
            bit_depth_idc: 0,
            max_frame_width_minus_1: 15,
            max_frame_height_minus_1: 15,
            frame_dim_bits_minus_1: 7,
        }
    }
}

pub(in crate::validator::tests) fn annex_a_seq_payload(o: AnnexASeq) -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; uvlc(o.seq_id), f(o.profile_idc, 5) }
    crate::validator::tests::fixtures::tbits! { bits; bit(0), f(o.level_idx, 5) }
    if o.level_idx > 3 {
        bits.bit(u8::from(o.high_tier));
    }
    crate::validator::tests::fixtures::tbits! { bits; uvlc(o.chroma_format_idc) }
    crate::validator::tests::fixtures::tbits! { bits; uvlc(o.bit_depth_idc), zeros(9), bit(1) }
    crate::validator::tests::fixtures::tbits! { bits; f(o.frame_dim_bits_minus_1, 4) }
    crate::validator::tests::fixtures::tbits! { bits; f(o.frame_dim_bits_minus_1, 4) }
    crate::validator::tests::fixtures::tbits! { bits; f(o.max_frame_width_minus_1, o.frame_dim_bits_minus_1 + 1) }
    crate::validator::tests::fixtures::tbits! { bits; f(o.max_frame_height_minus_1, o.frame_dim_bits_minus_1 + 1) }
    crate::validator::tests::fixtures::tbits! { bits; zeros(3) }
    let monochrome = o.chroma_format_idc == 1;
    append_annex_a_child_configs(&mut bits, monochrome);
    bits.into_bytes()
}

pub(in crate::validator::tests) fn annex_a_seq_obu(o: AnnexASeq) -> Vec<u8> {
    annex_b_obu(0x04, &annex_a_seq_payload(o))
}

pub(in crate::validator::tests) fn td_and_annex_a_seq(o: AnnexASeq) -> Vec<u8> {
    obus![temporal_delimiter_obu(), annex_a_seq_obu(o)]
}

pub(in crate::validator::tests) fn td_seq_and_confirming_frame(o: AnnexASeq) -> Vec<u8> {
    let seq_id = o.seq_id;
    obus![
        td_and_annex_a_seq(o),
        frame_obu_direct_seq_ref_layer(4, 0, 0, 0, seq_id)
    ]
}

pub(in crate::validator::tests) fn append_annex_a_child_configs(bits: &mut Bits, monochrome: bool) {
    bits.zeros(2);
    if !monochrome {
        bits.bit(0);
    }
    bits.zeros(8);
    if !monochrome {
        bits.f(0, 2);
    }
    crate::validator::tests::fixtures::tbits! { bits; zeros(13), bit(1), zeros(27), raw("11") }
    crate::validator::tests::fixtures::tbits! { bits; zeros(4) }
    if !monochrome {
        bits.bit(0);
    }
    bits.zeros(2);
    if !monochrome {
        bits.bit(0);
    }
    bits.zeros(3);
    if !monochrome {
        bits.bit(0);
    }
    bits.bit(1);
    if !monochrome {
        bits.zeros(6);
    }
    bits.zeros(11);
    extensible_obu_tail(bits);
}

pub(in crate::validator::tests) fn annex_a_frame_obu(
    seq_id: u32,
    width: u32,
    height: u32,
    frame_dim_bits: u32,
    col_increment_bits: u32,
    row_increment_bits: u32,
) -> Vec<u8> {
    let mut fb = Bits::default();
    crate::validator::tests::fixtures::tbits! { fb; bit(1), uvlc(0), uvlc(seq_id), raw("01") }
    crate::validator::tests::fixtures::tbits! { fb; f(0, 1), f(width - 1, frame_dim_bits) }
    crate::validator::tests::fixtures::tbits! { fb; f(height - 1, frame_dim_bits), zeros(3) }
    crate::validator::tests::fixtures::tbits! { fb; bit(1) }
    for _ in 0..col_increment_bits {
        fb.bit(0);
    }
    for _ in 0..row_increment_bits {
        fb.bit(0);
    }
    crate::validator::tests::fixtures::tbits! { fb; f(100, 9), zeros(3) }
    annex_b_obu(CLK_HEADER, &fb.into_bytes())
}

pub(in crate::validator::tests) fn annex_a_single_tile_increments(
    width: u32,
    height: u32,
) -> (u32, u32) {
    fn tile_log2(blk: u32, target: u32) -> u32 {
        let mut k = 0;
        while (blk << k) < target {
            k += 1;
        }
        k
    }
    let sb_cols = (2 * ((width + 7) >> 3) + 15) >> 4;
    let sb_rows = (2 * ((height + 7) >> 3) + 15) >> 4;
    let max_tile_width_sb = (4 * 4096) >> (4 + 4);
    let max_tile_area_sb = (4u32 * 4096 * 2304) >> (2 * (4 + 2) + 2);
    let min_log2_tile_cols = tile_log2(max_tile_width_sb, sb_cols);
    let max_log2_tile_cols = tile_log2(1, sb_cols.min(64));
    let max_log2_tile_rows = tile_log2(1, sb_rows.min(64));
    let min_log2_tiles = min_log2_tile_cols.max(tile_log2(max_tile_area_sb, sb_rows * sb_cols));
    let col_bits = u32::from(min_log2_tile_cols < max_log2_tile_cols);
    let min_log2_tile_rows = min_log2_tiles;
    let row_bits = u32::from(min_log2_tile_rows < max_log2_tile_rows);
    (col_bits, row_bits)
}

#[test]
fn annex_a_profiles_batch_1() {
    {
        let data = td_seq_and_confirming_frame(AnnexASeq {
            profile_idc: 5,
            ..AnnexASeq::base()
        });
        assert_err_sec(&validate(&data), "annex-a/profile-reserved", "A.2");
    }
    {
        let ok = validate(&td_seq_and_confirming_frame(AnnexASeq {
            profile_idc: 4,
            chroma_format_idc: 0,
            ..AnnexASeq::base()
        }));
        assert_no_err(&ok, "annex-a/profile-reserved");
        let bad = validate(&td_seq_and_confirming_frame(AnnexASeq {
            profile_idc: 30,
            ..AnnexASeq::base()
        }));
        assert_err(&bad, "annex-a/profile-reserved");
    }
    {
        let data = td_seq_and_confirming_frame(AnnexASeq {
            profile_idc: 0,
            chroma_format_idc: 3,
            ..AnnexASeq::base()
        });
        assert_err(&validate(&data), "annex-a/profile-chroma-format-mismatch");
    }
    {
        let ok = validate(&td_seq_and_confirming_frame(AnnexASeq {
            profile_idc: 3,
            chroma_format_idc: 3,
            ..AnnexASeq::base()
        }));
        assert_no_err(&ok, "annex-a/profile-chroma-format-mismatch");
        let bad = validate(&td_seq_and_confirming_frame(AnnexASeq {
            profile_idc: 3,
            chroma_format_idc: 2,
            ..AnnexASeq::base()
        }));
        assert_err(&bad, "annex-a/profile-chroma-format-mismatch");
    }
    {
        let ok = validate(&td_seq_and_confirming_frame(AnnexASeq {
            profile_idc: 4,
            chroma_format_idc: 2,
            ..AnnexASeq::base()
        }));
        assert_no_err(&ok, "annex-a/profile-chroma-format-mismatch");
        let bad = validate(&td_seq_and_confirming_frame(AnnexASeq {
            profile_idc: 4,
            chroma_format_idc: 3,
            ..AnnexASeq::base()
        }));
        assert_err(&bad, "annex-a/profile-chroma-format-mismatch");
    }
    {
        let data = td_seq_and_confirming_frame(AnnexASeq {
            profile_idc: 31,
            chroma_format_idc: 3,
            ..AnnexASeq::base()
        });
        let report = validate(&data);
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("annex-a/profile-")),
            "the Configurable profile is unconstrained; report was: {report}"
        );
    }
    {
        let data = td_seq_and_confirming_frame(AnnexASeq {
            level_idx: 25,
            ..AnnexASeq::base()
        });
        assert_err_sec(&validate(&data), "annex-a/level-reserved", "A.4");
    }
    {
        let mut data = temporal_delimiter_obu();
        data.extend(annex_a_seq_obu(AnnexASeq {
            seq_id: 0,
            level_idx: 0,
            ..AnnexASeq::base()
        }));
        data.extend(frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0));
        data.extend(annex_a_seq_obu(AnnexASeq {
            seq_id: 0,
            level_idx: 25,
            ..AnnexASeq::base()
        }));
        data.extend(frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0));
        assert_err_sec(&validate(&data), "annex-a/level-reserved", "A.4");
    }
    {
        let mut staged = temporal_delimiter_obu();
        staged.extend(annex_a_seq_obu(AnnexASeq {
            seq_id: 0,
            level_idx: 25,
            ..AnnexASeq::base()
        }));
        staged.extend(annex_a_seq_obu(AnnexASeq {
            seq_id: 1,
            level_idx: 0,
            ..AnnexASeq::base()
        }));
        let staged_report = validate(&staged);
        assert!(
            !staged_report
                .errors()
                .any(|d| d.rule_id.starts_with("annex-a/")),
            "two headers staged before any frame must not fire any Annex A value-space \
         diagnostic against the OBU-order fallback guess; report was: {staged_report}"
        );
        let confirmed = obus![
            staged.clone(),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0)
        ];
        assert_err_sec(&validate(&confirmed), "annex-a/level-reserved", "A.4");
    }
    {
        let mut data = temporal_delimiter_obu();
        data.extend(annex_a_seq_obu(AnnexASeq {
            seq_id: 0,
            level_idx: 25,
            ..AnnexASeq::base()
        }));
        data.extend(frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0));
        let options = ext_hls_seq(5);
        assert_err_sec(
            &validate_opts(&data, &options),
            "annex-a/level-reserved",
            "A.4",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            frame_obu_direct_seq_ref(CLK_HEADER, 5)
        ];
        let options = ext_hls_seq(5);
        let report = validate_opts(&data, &options);
        assert!(
            !report.errors().any(|d| d.rule_id.starts_with("annex-a/")),
            "an external-only activation with no in-band header must not produce any \
         Annex A value-space diagnostic; report was: {report}"
        );
    }
}

#[test]
fn annex_a_value_space_redefinition_affects_only_its_extended_layer() {
    let mut data = temporal_delimiter_obu();
    for layer in [0, 1] {
        data.extend(annex_b_obu_with_header(
            &layer_obu_header(1, 0, 0, layer),
            &annex_a_seq_payload(AnnexASeq {
                level_idx: 0,
                ..AnnexASeq::base()
            }),
        ));
    }
    data.extend(frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0));
    data.extend(frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 0));
    data.extend(temporal_delimiter_obu());
    data.extend(annex_a_seq_obu(AnnexASeq {
        seq_id: 0,
        level_idx: 25,
        ..AnnexASeq::base()
    }));
    data.extend(frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0));
    let report = validate(&data);
    let reserved_level_count = report
        .errors()
        .filter(|d| {
            d.rule_id == "annex-a/level-reserved" && d.spec_section.as_deref() == Some("A.4")
        })
        .count();
    assert_eq!(
        reserved_level_count, 1,
        "Only the redefined header has a reserved level. {report}"
    );
}

#[test]
fn annex_a_profiles_batch_2() {
    {
        for level_idx in [21u32, 31] {
            let report = validate(&td_seq_and_confirming_frame(AnnexASeq {
                level_idx,
                ..AnnexASeq::base()
            }));
            assert_no_err(&report, "annex-a/level-reserved");
        }
        let bad = validate(&td_seq_and_confirming_frame(AnnexASeq {
            level_idx: 22,
            ..AnnexASeq::base()
        }));
        assert_err(&bad, "annex-a/level-reserved");
    }
    {
        let report = validate(&td_and_annex_a_seq(AnnexASeq {
            level_idx: 0,
            high_tier: true,
            ..AnnexASeq::base()
        }));
        assert!(
            report
                .warnings()
                .all(|d| d.rule_id != "annex-a/high-tier-below-4-0"),
            "seq_tier is not signaled below level_idx 4, so High tier below 4.0 is \
         unreachable; report was: {report}"
        );
        assert!(
            conformant_apart_from_header_only_celu(&report),
            "a level-0 Main-tier stream is conformant; report was: {report}"
        );
    }
    {
        let report = validate(&td_and_annex_a_seq(AnnexASeq {
            level_idx: 4,
            high_tier: true,
            ..AnnexASeq::base()
        }));
        assert_no_err(&report, "annex-a/high-tier-below-4-0");
        assert!(
            report
                .warnings()
                .all(|d| d.rule_id != "annex-a/high-tier-below-4-0"),
            "no high-tier warning at level 4.0; report was: {report}"
        );
    }
}
