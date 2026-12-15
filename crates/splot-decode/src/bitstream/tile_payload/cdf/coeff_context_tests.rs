// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::bitstream::tile_payload::coeff_state::{
    DC_CATEGORY_SHIFT, LEVEL_GRID_LEN, LEVEL_GRID_PAD as PAD,
};
use CoeffBaseSelection as S;

macro_rules! eqs { ($($a:expr => $b:expr);* $(;)?) => { $(assert_eq!($a, $b);)* }; }

fn dc_line<const N: usize>(cats: [u8; N]) -> [u8; N] {
    cats.map(|c| (c << DC_CATEGORY_SHIFT) | 3)
}
fn grid(txw: usize, ents: &[(usize, u8)]) -> Box<LevelGrid> {
    let mut out = Box::new([0u8; LEVEL_GRID_LEN]);
    for &(i, v) in ents {
        out[(i / txw) * (txw + PAD) + (i % txw)] = v;
    }
    out
}
fn a16<T: Copy + Default>(ents: &[(usize, T)]) -> [T; 16] {
    let mut a = [T::default(); 16];
    for &(i, v) in ents {
        a[i] = v;
    }
    a
}
fn br(pos: usize, plane: usize, is_lf: bool, tx_class: usize) -> CoeffBrContext {
    let (row, col, stride) = (pos >> 2, pos & 3, 4 + PAD);
    CoeffBrContext {
        row,
        col,
        stride,
        plane,
        is_lf,
        tx_class,
    }
}
fn cb8(
    pos: usize,
    plane: usize,
    is_lf: bool,
    is_hidden: bool,
    c: usize,
    tx_class: usize,
) -> CoeffBaseContext {
    let (row, col, stride) = (pos >> 3, pos & 7, 8 + PAD);
    CoeffBaseContext {
        row,
        col,
        stride,
        plane,
        is_lf,
        is_hidden,
        c,
        tx_class,
    }
}

#[test]
fn coeff_base_eob_partitions_the_scan_position() {
    #[rustfmt::skip]
    const CS: [(usize, usize); 7] = [(0, 0), (1, 1), (128, 1), (129, 2), (256, 2), (257, 3), (1023, 3)];
    for (c, e) in CS {
        assert_eq!(coeff_base_eob_ctx(c, 5, 32), e);
    }
}
#[test]
fn coeff_base_eob_smallest_block() {
    for (c, e) in [(0, 0), (1, 1), (2, 1), (3, 2), (4, 2), (5, 3)] {
        assert_eq!(coeff_base_eob_ctx(c, 2, 4), e);
    }
}
#[test]
fn coeff_base_eob_is_total_for_out_of_range_shift() {
    eqs! { coeff_base_eob_ctx(0, u32::MAX, 32) => 0; coeff_base_eob_ctx(1, u32::MAX, 32) => 1; }
}
#[test]
fn coeff_base_bob_partitions_the_begin_position() {
    for (c, e) in [(0, 0), (8, 0), (9, 1), (16, 1), (17, 2), (64, 2)] {
        assert_eq!(coeff_base_bob_ctx(c, 64), e);
    }
}
#[test]
fn coeff_base_bob_zero_segment_eob() {
    eqs! { coeff_base_bob_ctx(0, 0) => 0; coeff_base_bob_ctx(1, 0) => 2; }
}
#[test]
fn coeff_br_contexts_cover_neighbour_and_plane_rules() {
    type BrCase<'a> = (&'a [(usize, u8)], (usize, usize, bool, usize), usize);
    #[rustfmt::skip]
    const CS: &[BrCase<'_>] = &[
        (&[(1, 7), (4, 2), (5, 10)], (0, 0, false, 0), 6), (&[(6, 5), (9, 5), (10, 5)], (5, 0, false, 0), 6),
        (&[], (0, 0, false, 2), 7), (&[], (5, 0, true, 0), 7), (&[], (5, 0, false, 0), 0),
        (&[(1, 5), (4, 5), (5, 5)], (0, 1, false, 0), 3), (&[(6, 1), (9, 1), (13, 4)], (5, 1, false, 2), 1),
    ];
    for &(ents, (pos, pl, lf, tc), exp) in CS {
        assert_eq!(br(pos, pl, lf, tc).ctx(&grid(4, ents)), exp);
    }
    let full: Vec<_> = (0..16).map(|i| (i, 9)).collect();
    let mut low = [0u8; LEVEL_GRID_LEN];
    low[1] = 9;
    eqs! { br(15, 0, false, 0).ctx(&grid(4, &full)) => 0; br(0, 0, false, 0).ctx(&low) => 3; }
}
#[test]
fn coeff_br_is_total_for_pathological_geometry() {
    let (z, m) = ([0u8; LEVEL_GRID_LEN], usize::MAX);
    for (plane, is_lf, tx_class) in [(0, false, 9), (1, true, 2)] {
        let _ = CoeffBrContext {
            row: m,
            col: m,
            stride: m,
            plane,
            is_lf,
            tx_class,
        }
        .ctx(&z);
    }
}
#[test]
fn coeff_base_idtx_sums_clamped_left_and_above() {
    eqs! { coeff_base_idtx_ctx(&a16(&[(4, 1), (1, 9)]), 1, 1, 4) => 4; }
}
#[test]
fn coeff_idtx_contexts_cover_missing_neighbours_and_clamps() {
    let (l7, l9) = ([7u8; 16], [9u8; 16]);
    eqs! {
        coeff_base_idtx_ctx(&l7, 0, 0, 4) => 0; coeff_base_idtx_ctx(&l7, 0, 1, 4) => 3;
        coeff_base_idtx_ctx(&l7, 1, 0, 4) => 3; coeff_br_idtx_ctx(&l9, 1, 1, 4) => 6;
        coeff_br_idtx_ctx(&l9, 0, 1, 4) => 5;
    }
}
#[test]
fn coeff_idtx_is_total_for_short_slice_and_pathological_geometry() {
    let m = usize::MAX;
    eqs! { coeff_base_idtx_ctx(&[3u8, 3], 1, 1, 4) => 3; }
    let _ = (
        coeff_base_idtx_ctx(&[0; 4], m, m, m),
        coeff_br_idtx_ctx(&[0; 4], m, m, m),
    );
}
#[test]
fn coeff_base_luma_hf_2d_position_buckets() {
    let z = grid(8, &[]);
    for (pos, c, ctx) in [(0, 0, 0), (27, 5, 5), (36, 5, 10)] {
        assert_eq!(cb8(pos, 0, false, false, c, 0).select(&z), S::Hf { ctx });
    }
}
#[test]
fn coeff_base_luma_hf_non_2d_adds_fifteen() {
    eqs! { cb8(0, 0, false, false, 1, 2).select(&grid(8, &[])) => S::Hf { ctx: 15 }; }
}
#[test]
fn coeff_base_luma_lf_covers_2d_and_directional_branches() {
    #[rustfmt::skip]
    const CS: [(usize, usize, usize, usize); 7] = [
        (0, 0, 0, 0), (1, 1, 0, 9), (9, 1, 0, 16), (0, 1, 1, 21), (1, 1, 1, 28), (0, 1, 2, 21), (9, 1, 2, 28),
    ];
    let z = grid(8, &[]);
    for (pos, c, tc, ctx) in CS {
        assert_eq!(cb8(pos, 0, true, false, c, tc).select(&z), S::Lf { ctx });
    }
}
#[test]
fn coeff_base_chroma_uv_branches() {
    let z = grid(8, &[]);
    eqs! {
        cb8(0, 1, false, false, 1, 0).select(&z) => S::Uv { ctx: 0 }; cb8(0, 2, false, false, 1, 0).select(&z) => S::Uv { ctx: 4 };
        cb8(0, 1, false, false, 1, 2).select(&z) => S::Uv { ctx: 8 }; cb8(0, 1, true, false, 1, 0).select(&z) => S::LfUv { ctx: 0 };
    }
}
#[test]
fn coeff_base_sums_clamped_neighbours_into_hf() {
    let g = grid(8, &[(1, 9), (8, 9), (9, 9), (2, 9), (16, 9)]);
    eqs! { cb8(0, 0, false, false, 0, 0).select(&g) => S::Hf { ctx: 4 }; }
}
#[test]
fn coeff_base_low_frequency_maglimit_raises_to_five() {
    eqs! { cb8(0, 0, true, false, 0, 0).select(&grid(8, &[(1, 9)])) => S::Lf { ctx: 3 }; }
}
#[test]
fn coeff_base_parity_hidden_overrides_and_caps_maglimit() {
    eqs! { cb8(0, 0, true, true, 0, 0).select(&grid(8, &[(1, 9)])) => S::Ph { ctx: 2 }; }
}
#[test]
fn coeff_base_chroma_2d_reads_three_neighbours_not_five() {
    let mut low = [0u8; LEVEL_GRID_LEN];
    low[1] = 9;
    eqs! {
        cb8(0, 1, false, false, 1, 0).select(&grid(8, &[(9, 9), (2, 9)])) => S::Uv { ctx: 2 };
        cb8(0, 0, false, false, 0, 0).select(&low) => S::Hf { ctx: 2 };
    }
    let (m, mut c) = (usize::MAX, cb8(0, 0, true, false, 0, 9));
    (c.row, c.col, c.stride) = (m, m, m);
    let _ = c.select(&[0u8; LEVEL_GRID_LEN]);
}
#[test]
fn dc_sign_ctx_nets_above_and_left_votes() {
    let (z2, pos, neg) = (dc_line([0, 0]), dc_line([2, 2]), dc_line([1, 1]));
    for (a, l, e) in [
        (pos, neg, 0),
        (dc_line([1, 0]), z2, 1),
        (z2, pos, 2),
        ([0, 0], [0, 0], 0),
    ] {
        assert_eq!(dc_sign_ctx(&a, &l, 0, 0, 2, 2), e);
    }
    let cats: Vec<u8> = (0..80u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8 % 5)
        .collect();
    let line: Vec<u8> = cats
        .iter()
        .zip(0u8..)
        .map(|(&c, l)| (c << DC_CATEGORY_SHIFT) | (l % 5))
        .collect();
    for len in [0, 1, 2, 4, 8, 16, 32, 5] {
        for start in [0, 3, 40, 70] {
            let want: i32 = cats
                .iter()
                .skip(start)
                .take(len)
                .map(|&c| i32::from(c == 2) - i32::from(c == 1))
                .sum();
            assert_eq!(super::dc_sign_votes(&line, start, len), want);
        }
    }
}
#[test]
fn dc_sign_ctx_honours_the_position_offset_and_max_bounds() {
    let z = [0u8; LEVEL_GRID_LEN];
    eqs! { dc_sign_ctx(&dc_line([1, 2, 2]), &z, 1, 0, 2, 0) => 2; dc_sign_ctx(&dc_line([2]), &z, 0, 0, 4, 0) => 2; }
}
#[test]
fn dc_sign_ctx_is_total_for_pathological_geometry() {
    let (a, l, m) = (dc_line([2; 4]), dc_line([1; 4]), usize::MAX);
    let _ = dc_sign_ctx(&a, &l, m, m, m, m);
    eqs! { dc_sign_ctx(&a, &l, m, m, 4, 4) => 0; }
}
#[test]
fn idtx_sign_ctx_maps_signc_to_base_context() {
    #[rustfmt::skip]
    const CS: &[(&[(usize, i8)], usize)] = &[
        (&[(0, 1), (1, 1), (4, 1)], 5), (&[(0, -1), (1, -1), (4, -1)], 6),
        (&[(1, 1)], 1), (&[(1, -1)], 2), (&[], 0),
    ];
    let zl = [0u8; 16];
    for &(ents, exp) in CS {
        assert_eq!(idtx_sign_ctx(&a16(ents), &zl, 1, 1, 4), exp);
    }
}
#[test]
fn idtx_sign_ctx_level_threshold_raises_nonzero_context() {
    let (p1, hi, eq) = (a16(&[(1, 1i8)]), a16(&[(5, 4u8)]), a16(&[(5, 3u8)]));
    eqs! { idtx_sign_ctx(&p1, &hi, 1, 1, 4) => 3; idtx_sign_ctx(&p1, &eq, 1, 1, 4) => 1; idtx_sign_ctx(&[0; 16], &hi, 1, 1, 4) => 0; }
}
#[test]
fn idtx_sign_ctx_skips_missing_edge_neighbours() {
    let (zl, one) = ([0u8; 16], a16(&[(0, 1i8)]));
    eqs! { idtx_sign_ctx(&[1; 16], &zl, 0, 0, 4) => 0; idtx_sign_ctx(&one, &zl, 0, 1, 4) => 1; idtx_sign_ctx(&one, &zl, 1, 0, 4) => 1; }
}
#[test]
fn idtx_sign_ctx_is_total_for_short_slices_and_pathological_geometry() {
    let m = usize::MAX;
    let _ = (
        idtx_sign_ctx(&[1, 1], &[9], 1, 1, 4),
        idtx_sign_ctx(&[1, 1], &[9], m, m, m),
    );
}
