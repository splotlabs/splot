// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

#[derive(Clone, Copy)]
pub(crate) struct AnnexASeq {
    pub(crate) seq_id: u32,
    pub(crate) profile_idc: u32,
    pub(crate) level_idx: u32,
    pub(crate) high_tier: bool,
    pub(crate) chroma_format_idc: u32,
    pub(crate) bit_depth_idc: u32,
    pub(crate) max_frame_width_minus_1: u32,
    pub(crate) max_frame_height_minus_1: u32,
    pub(crate) frame_dim_bits_minus_1: u32,
}

impl AnnexASeq {
    pub(crate) fn base() -> Self {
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

pub(crate) fn annex_a_seq_payload(o: AnnexASeq) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; uvlc(o.seq_id), f(o.profile_idc, 5), bit(0), f(o.level_idx, 5) }
    if o.level_idx > 3 {
        b.bit(u8::from(o.high_tier));
    }
    tbits! { b; uvlc(o.chroma_format_idc), uvlc(o.bit_depth_idc), zeros(9), bit(1), f(o.frame_dim_bits_minus_1, 4), f(o.frame_dim_bits_minus_1, 4), f(o.max_frame_width_minus_1, o.frame_dim_bits_minus_1 + 1), f(o.max_frame_height_minus_1, o.frame_dim_bits_minus_1 + 1), zeros(3) }
    append_annex_a_child_configs(&mut b, o.chroma_format_idc == 1);
    b.into_bytes()
}
pub(crate) fn annex_a_seq_obu(o: AnnexASeq) -> Vec<u8> {
    annex_b_obu(0x04, &annex_a_seq_payload(o))
}
pub(crate) fn td_and_annex_a_seq(o: AnnexASeq) -> Vec<u8> {
    obus![td(), annex_a_seq_obu(o)]
}
pub(crate) fn td_seq_and_confirming_frame(o: AnnexASeq) -> Vec<u8> {
    obus![
        td_and_annex_a_seq(o),
        frame_obu_direct_seq_ref_layer(4, 0, 0, 0, o.seq_id)
    ]
}
pub(crate) fn append_annex_a_child_configs(b: &mut Bits, mono: bool) {
    tbits! { b; zeros(if mono { 23 } else { 26 }), bit(1), zeros(27), raw("11"), zeros(if mono { 9 } else { 12 }), bit(1), zeros(if mono { 11 } else { 17 }) }
    extensible_obu_tail(b);
}
pub(crate) fn annex_a_frame_obu(
    seq_id: u32,
    w: u32,
    h: u32,
    dbits: u32,
    col: u32,
    row: u32,
) -> Vec<u8> {
    bits_obu!(CLK_HEADER; bit(1), uvlc(0), uvlc(seq_id), raw("01"), f(0, 1), f(w - 1, dbits), f(h - 1, dbits), zeros(3), bit(1), zeros((col + row) as usize), f(100, 9), zeros(3))
}
pub(crate) fn annex_a_single_tile_increments(w: u32, h: u32) -> (u32, u32) {
    let tlog2 = |blk: u32, tgt: u32| (0..32u32).find(|&k| (blk << k) >= tgt).unwrap();
    let (sc, sr) = (
        (2 * ((w + 7) >> 3) + 15) >> 4,
        (2 * ((h + 7) >> 3) + 15) >> 4,
    );
    let min_c = tlog2(64, sc);
    (
        u32::from(min_c < tlog2(1, sc.min(64))),
        u32::from(min_c.max(tlog2(2304, sr * sc)) < tlog2(1, sr.min(64))),
    )
}

#[test]
fn annex_a_profiles_batch_1() {
    let s = |p, c| {
        td_seq_and_confirming_frame(AnnexASeq {
            profile_idc: p,
            chroma_format_idc: c,
            ..AnnexASeq::base()
        })
    };
    check_sec(&s(5, 0), "annex-a/profile-reserved", "A.2");
    chk_cases! {
        "annex-a/profile-reserved" => [s(4, 0)] => false, [s(30, 0)] => true;
        "annex-a/profile-chroma-format-mismatch" => [s(0, 3)] => true, [s(3, 3)] => false, [s(3, 2)] => true, [s(4, 2)] => false, [s(4, 3)] => true;
        "annex-a/level-reserved" =>
            [td_seq_and_confirming_frame(AnnexASeq { level_idx: 21, ..AnnexASeq::base() })] => false,
            [td_seq_and_confirming_frame(AnnexASeq { level_idx: 31, ..AnnexASeq::base() })] => false,
            [td_seq_and_confirming_frame(AnnexASeq { level_idx: 22, ..AnnexASeq::base() })] => true;
    }
    assert!(
        !validate(&s(31, 3))
            .errors()
            .any(|d| d.rule_id.starts_with("annex-a/profile-"))
    );
    let (l25, clk0) = (
        annex_a_seq_obu(AnnexASeq {
            level_idx: 25,
            ..AnnexASeq::base()
        }),
        frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
    );
    chk!(sec "annex-a/level-reserved", "A.4"; td(), &l25, &clk0);
    chk!(sec "annex-a/level-reserved", "A.4"; td(), annex_a_seq_obu(AnnexASeq::base()), &clk0, &l25, &clk0);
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
    chk!(sec "annex-a/level-reserved", "A.4"; staged, &clk0);
    assert_err_sec(
        &validate_opts(&obus![td(), &l25, &clk0], &ext_hls_seq(5)),
        "annex-a/level-reserved",
        "A.4",
    );
    assert!(
        !validate_opts(
            &obus![td(), frame_obu_direct_seq_ref(CLK_HEADER, 5)],
            &ext_hls_seq(5)
        )
        .errors()
        .any(|d| d.rule_id.starts_with("annex-a/"))
    );
    let bp = annex_a_seq_payload(AnnexASeq::base());
    let r = validate(&obus![
        td(),
        sequence_obu(0, &bp),
        sequence_obu(1, &bp),
        &clk0,
        frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 0),
        td(),
        &l25,
        &clk0
    ]);
    assert_err_sec(&r, "annex-a/level-reserved", "A.4");
    assert_err_count(&r, "annex-a/level-reserved", 1);
    for lvl in [0u32, 4] {
        let r = validate(&td_and_annex_a_seq(AnnexASeq {
            level_idx: lvl,
            high_tier: true,
            ..AnnexASeq::base()
        }));
        assert_no_err(&r, "annex-a/high-tier-below-4-0");
        assert_no_warn(&r, "annex-a/high-tier-below-4-0");
        if lvl == 0 {
            assert!(conformant_apart_from_header_only_celu(&r), "{r}");
        }
    }
}
