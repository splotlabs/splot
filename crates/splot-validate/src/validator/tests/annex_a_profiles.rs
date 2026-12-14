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
    let mut b = Bits::default();
    tbits! { b; uvlc(o.seq_id), f(o.profile_idc, 5), bit(0), f(o.level_idx, 5) }
    if o.level_idx > 3 {
        b.bit(u8::from(o.high_tier));
    }
    tbits! { b; uvlc(o.chroma_format_idc), uvlc(o.bit_depth_idc), zeros(9), bit(1),
    f(o.frame_dim_bits_minus_1, 4), f(o.frame_dim_bits_minus_1, 4),
    f(o.max_frame_width_minus_1, o.frame_dim_bits_minus_1 + 1),
    f(o.max_frame_height_minus_1, o.frame_dim_bits_minus_1 + 1), zeros(3) }
    append_annex_a_child_configs(&mut b, o.chroma_format_idc == 1);
    b.into_bytes()
}

pub(in crate::validator::tests) fn annex_a_seq_obu(o: AnnexASeq) -> Vec<u8> {
    annex_b_obu(0x04, &annex_a_seq_payload(o))
}

pub(in crate::validator::tests) fn td_and_annex_a_seq(o: AnnexASeq) -> Vec<u8> {
    obus![td(), annex_a_seq_obu(o)]
}

pub(in crate::validator::tests) fn td_seq_and_confirming_frame(o: AnnexASeq) -> Vec<u8> {
    obus![
        td_and_annex_a_seq(o),
        frame_obu_direct_seq_ref_layer(4, 0, 0, 0, o.seq_id)
    ]
}

pub(in crate::validator::tests) fn append_annex_a_child_configs(bits: &mut Bits, monochrome: bool) {
    bits.zeros(if monochrome { 10 } else { 13 });
    tbits! { bits; zeros(13), bit(1), zeros(27), raw("11") }
    bits.zeros(if monochrome { 9 } else { 12 });
    bits.bit(1);
    bits.zeros(if monochrome { 11 } else { 17 });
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
    tbits! { fb; bit(1), uvlc(0), uvlc(seq_id), raw("01"), f(0, 1), f(width - 1, frame_dim_bits),
    f(height - 1, frame_dim_bits), zeros(3), bit(1) }
    fb.zeros((col_increment_bits + row_increment_bits) as usize);
    tbits! { fb; f(100, 9), zeros(3) }
    annex_b_obu(CLK_HEADER, &fb.into_bytes())
}

pub(in crate::validator::tests) fn annex_a_single_tile_increments(
    width: u32,
    height: u32,
) -> (u32, u32) {
    let tile_log2 = |blk: u32, target: u32| (0..32u32).find(|&k| (blk << k) >= target).unwrap();
    let sb_cols = (2 * ((width + 7) >> 3) + 15) >> 4;
    let sb_rows = (2 * ((height + 7) >> 3) + 15) >> 4;
    let min_cols = tile_log2(64, sb_cols);
    let max_cols = tile_log2(1, sb_cols.min(64));
    let max_rows = tile_log2(1, sb_rows.min(64));
    let min_tiles = min_cols.max(tile_log2(2304, sb_rows * sb_cols));
    (
        u32::from(min_cols < max_cols),
        u32::from(min_tiles < max_rows),
    )
}

#[test]
fn annex_a_profiles_batch_1() {
    let s = |profile_idc, chroma_format_idc| {
        td_seq_and_confirming_frame(AnnexASeq {
            profile_idc,
            chroma_format_idc,
            ..AnnexASeq::base()
        })
    };
    check_sec(&s(5, 0), "annex-a/profile-reserved", "A.2");
    check_cases(&[
        (s(4, 0), "annex-a/profile-reserved", false),
        (s(30, 0), "annex-a/profile-reserved", true),
        (s(0, 3), "annex-a/profile-chroma-format-mismatch", true),
        (s(3, 3), "annex-a/profile-chroma-format-mismatch", false),
        (s(3, 2), "annex-a/profile-chroma-format-mismatch", true),
        (s(4, 2), "annex-a/profile-chroma-format-mismatch", false),
        (s(4, 3), "annex-a/profile-chroma-format-mismatch", true),
    ]);
    let r = validate(&s(31, 3));
    assert!(
        !r.errors()
            .any(|d| d.rule_id.starts_with("annex-a/profile-")),
        "{r}"
    );

    let l25 = annex_a_seq_obu(AnnexASeq {
        level_idx: 25,
        ..AnnexASeq::base()
    });
    let clk0 = frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0);
    check_sec(&obus![td(), &l25, &clk0], "annex-a/level-reserved", "A.4");
    check_sec(
        &obus![td(), annex_a_seq_obu(AnnexASeq::base()), &clk0, &l25, &clk0],
        "annex-a/level-reserved",
        "A.4",
    );

    let staged = obus![
        td(),
        &l25,
        annex_a_seq_obu(AnnexASeq {
            seq_id: 1,
            ..AnnexASeq::base()
        })
    ];
    assert!(
        !validate(&staged)
            .errors()
            .any(|d| d.rule_id.starts_with("annex-a/"))
    );
    check_sec(&obus![staged, &clk0], "annex-a/level-reserved", "A.4");
    assert_err_sec(
        &validate_opts(&obus![td(), &l25, &clk0], &ext_hls_seq(5)),
        "annex-a/level-reserved",
        "A.4",
    );
    let ext_r = validate_opts(
        &obus![td(), frame_obu_direct_seq_ref(CLK_HEADER, 5)],
        &ext_hls_seq(5),
    );
    assert!(
        !ext_r.errors().any(|d| d.rule_id.starts_with("annex-a/")),
        "{ext_r}"
    );
}

#[test]
fn annex_a_value_space_redefinition_affects_only_its_extended_layer() {
    let base_p = annex_a_seq_payload(AnnexASeq::base());
    let data = obus![
        td(),
        annex_b_obu_with_header(&layer_obu_header(1, 0, 0, 0), &base_p),
        annex_b_obu_with_header(&layer_obu_header(1, 0, 0, 1), &base_p),
        frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
        frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 0),
        td(),
        annex_a_seq_obu(AnnexASeq {
            level_idx: 25,
            ..AnnexASeq::base()
        }),
        frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0)
    ];
    let r = validate(&data);
    assert_err_sec(&r, "annex-a/level-reserved", "A.4");
    assert_err_count(&r, "annex-a/level-reserved", 1);
}

#[test]
fn annex_a_profiles_batch_2() {
    for (level_idx, expect) in [(21, false), (31, false), (22, true)] {
        let data = td_seq_and_confirming_frame(AnnexASeq {
            level_idx,
            ..AnnexASeq::base()
        });
        if expect {
            check_err(&data, "annex-a/level-reserved");
        } else {
            check_ok(&data, "annex-a/level-reserved");
        }
    }
    for level_idx in [0u32, 4] {
        let r = validate(&td_and_annex_a_seq(AnnexASeq {
            level_idx,
            high_tier: true,
            ..AnnexASeq::base()
        }));
        assert_no_err(&r, "annex-a/high-tier-below-4-0");
        assert!(!has_warning(&r, "annex-a/high-tier-below-4-0"), "{r}");
        if level_idx == 0 {
            assert!(conformant_apart_from_header_only_celu(&r), "{r}");
        }
    }
}
