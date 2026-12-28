// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::super::cdf::block_context::{IntraJointMode, IntraYMode, MrlSelection};
use super::*;
use splot_core::symbol::Symbol;

const B4: usize = 0;
const B8: usize = 3;
const B16X8: usize = 5;
const B64: usize = 12;
const B256: usize = 18;
const CLR: u8 = CLEAR_PARTITION_CONTEXT;

macro_rules! eqs { ($($a:expr => $b:expr);* $(;)?) => { $(assert_eq!($a, $b);)* }; }
macro_rules! ok { ($($c:expr);* $(;)?) => { $(assert!($c);)* }; }

fn blk(i: usize) -> BlockSize {
    BlockSize::new(i).unwrap()
}
fn st(r: usize, c: usize) -> TileMiSizeState {
    let mut s = TileMiSizeState::new_for_tile(0..r, 0..c, blk(B64), None).unwrap();
    s.enter_sb_row();
    s
}
fn sq(n4: usize) -> BlockSize {
    blk(match n4 {
        1 => B4,
        2 => B8,
        4 => 6,
        8 => 9,
        16 => B64,
        _ => B256,
    })
}
fn jnt(v: usize) -> IntraJointMode {
    IntraJointMode::try_new(v).unwrap()
}
fn fcs(j: IntraJointMode, fsc: u8, dip: bool, mrl: MrlSelection) -> IntraFacts {
    IntraFacts::luma(j, IntraYMode::Dc, 0, fsc, mrl).with_dip(dip)
}
fn rec(s: &mut TileMiSizeState, (r, c): (usize, usize), n4: usize, leaf: Option<IntraFacts>) {
    s.update_luma_block(r, c, sq(n4), leaf, None).unwrap();
}
fn rec_j(s: &mut TileMiSizeState, pos: (usize, usize), n4: usize, v: usize) {
    rec(
        s,
        pos,
        n4,
        Some(fcs(jnt(v), 0, false, MrlSelection::Disabled)),
    );
}
fn mrl(sec: u8) -> MrlSelection {
    MrlSelection::from_symbols(1, Some(sec)).unwrap()
}

#[test]
fn layout_allocation_updates_neighbours_palettes_and_uv_edges() {
    let mut kept = st(80, 80);
    let pal = LumaPalette::from_size_symbol(Symbol::new(0), [11, 17, 0, 0, 0, 0, 0, 0]);
    kept.palettes.push(pal);
    kept.above.fill(!CLR);
    kept.above_facts.fill(IntraFacts::ABSENT);
    let ptrs = |s: &TileMiSizeState| {
        (
            s.above.as_ptr(),
            s.above_facts.as_ptr(),
            s.palettes.as_ptr(),
        )
    };
    let retired = ptrs(&kept);
    let next = |kept| TileMiSizeState::new_for_tile(0..18, 0..18, blk(B256), kept).unwrap();
    let reused = next(Some(kept));
    ok! { ptrs(&reused) == retired; reused == next(None); }
    let init = st(2, 3);
    for p in 0..2 {
        ok! { (0..2).all(|r| init.left_at(p, r) == CLR); (0..3).all(|c| init.above_plane(p)[c] == CLR); }
    }
    let al = TileMiSizeState::allocation(18, 18, blk(B64)).unwrap();
    eqs! { init.above_plane(0).len() => 16; (al.padded_rows(), al.padded_cols(), al.entry_count()) => (32, 32, 128); }
    for (rs, cs) in [(0, 1), (1, 0)] {
        let e = TileMiSizeState::new_for_tile(0..rs, 0..cs, blk(B64), None).unwrap_err();
        ok! { matches!(e, TileMiSizeStateError::EmptyDimensions { mi_rows, mi_cols } if (mi_rows, mi_cols) == (rs, cs)); }
    }
    let mut luma = st(6, 6);
    luma.update_luma_block(1, 2, blk(B16X8), None, None)
        .unwrap();
    let ll = partition_context_left(B16X8).unwrap();
    let la = partition_context_above(B16X8).unwrap();
    ok! { (1..3).all(|r| luma.left_at(0, r) == ll); (2..6).all(|c| luma.above_plane(0)[c] == la); luma.left_at(0, 0) == CLR; luma.above_plane(0)[1] == CLR; }
    let mut chr = st(4, 4);
    chr.update_chroma_block(1, 1, blk(B8), 0).unwrap();
    let (cl, ca) = (
        partition_context_left(B8).unwrap(),
        partition_context_above(B8).unwrap(),
    );
    for i in 1..3 {
        eqs! { (chr.left_at(1, i), chr.left_at(0, i)) => (cl, CLR); (chr.above_plane(1)[i], chr.above_plane(0)[i]) => (ca, CLR); }
    }
    let mut edge = st(18, 18);
    edge.enter_sb_row();
    edge.update_luma_block(16, 16, blk(B64), None, None)
        .unwrap();
    let (el, ea) = (
        partition_context_left(B64).unwrap(),
        partition_context_above(B64).unwrap(),
    );
    ok! { (16..32).all(|i| edge.left_at(0, i) == el && edge.above_plane(0)[i] == ea); }
    let mut origin = TileMiSizeState::new_for_tile(16..32, 16..32, blk(B64), None).unwrap();
    let (mut big, mut ovf) = (st(16, 16), st(2, 2));
    let (b_o, b_b, b_v) = (origin.clone(), big.clone(), ovf.clone());
    ok! {
        matches!(origin.update_luma_block(0, 16, blk(B4), None, None).unwrap_err(), TileMiSizeStateError::BlockOutOfBounds { plane: 0, r: 0, c: 16 });
        matches!(big.update_luma_block(0, 0, blk(B256), None, None).unwrap_err(), TileMiSizeStateError::BlockOutOfBounds { plane: 0, r: 0, c: 0 });
        matches!(ovf.update_chroma_block(usize::MAX, 0, blk(B4), 0).unwrap_err(), TileMiSizeStateError::BlockOutOfBounds { plane: 1, r: usize::MAX, c: 0 });
        origin == b_o; big == b_b; ovf == b_v;
    }
    let mut nb = st(16, 16);
    nb.update_luma_block(0, 0, blk(B64), None, None).unwrap();
    nb.update_chroma_block(4, 4, blk(B8), 0).unwrap();
    let ln = nb.partition_neighbours(0, 0, 0, 8, 8).unwrap();
    let cn = nb.partition_neighbours(1, 4, 4, 1, 1).unwrap();
    eqs! {
        ln.left => [nb.left_at(0, 0), nb.left_at(0, 8)]; ln.above => [nb.above_plane(0)[0], nb.above_plane(0)[8]];
        cn.left => [nb.left_at(1, 4), nb.left_at(1, 5)]; cn.above => [nb.above_plane(1)[4], nb.above_plane(1)[5]];
        (cn.luma_left, cn.luma_above) => (nb.left_at(0, 4), nb.above_plane(0)[4]);
    }
    ok! { nb.check_extent(0, 0, 16, 16).is_ok(); nb.check_extent(0, 0, 17, 16).is_err(); nb.check_extent(0, 1, 16, 16).is_err(); }
    let mut s = TileMiSizeState::new_for_tile(0..32, 0..32, blk(B256), None).unwrap();
    eqs! { s.intra_neighbours(0, 0, 16, 16).y_mode_index_ctx() => 0; }
    rec_j(&mut s, (0, 16), 16, 36);
    rec_j(&mut s, (16, 0), 16, 36);
    let both = s.intra_neighbours(16, 16, 16, 16);
    let mut sm = TileMiSizeState::new_for_tile(0..8, 0..8, blk(B256), None).unwrap();
    rec_j(&mut sm, (3, 1), 1, 36);
    rec_j(&mut sm, (1, 3), 1, 4);
    eqs! { (both.joint_modes(), both.y_mode_index_ctx()) => ([jnt(36); 2], 2); sm.intra_neighbours(2, 2, 2, 2).joint_modes() => [jnt(36), jnt(4)]; }
    let mut row = st(64, 64);
    rec_j(&mut row, (0, 0), 16, 36);
    eqs! { row.intra_neighbours(0, 16, 16, 16).joint_modes()[0] => jnt(36); }
    rec(&mut row, (16, 0), 16, None);
    eqs! { row.intra_neighbours(32, 0, 16, 16).joint_modes() => [IntraJointMode::DC; 2]; }
    row.enter_sb_row();
    eqs! { row.intra_neighbours(16, 16, 16, 16).joint_modes()[0] => IntraJointMode::DC; }
    let (mut tile, plain) = (
        st(6, 6),
        fcs(IntraJointMode::DC, 0, false, MrlSelection::Disabled),
    );
    let fsc = fcs(IntraJointMode::DC, 1, false, MrlSelection::Disabled);
    eqs! { tile.intra_neighbours(0, 0, 4, 4).fsc_mode_ctx() => 0; }
    rec(&mut tile, (0, 4), 4, Some(plain));
    rec(&mut tile, (4, 0), 4, Some(plain));
    rec(&mut tile, (7, 3), 1, Some(fsc));
    rec(&mut tile, (3, 7), 1, Some(fsc));
    eqs! { tile.intra_neighbours(4, 4, 4, 4).fsc_mode_ctx() => 0; }
    rec(&mut tile, (4, 3), 1, Some(fsc));
    eqs! { tile.intra_neighbours(4, 4, 4, 4).fsc_mode_ctx() => 1; }
    let mut npos = st(32, 32);
    for (pos, sec) in [((15, 16), 1), ((15, 31), 1), ((31, 15), 0)] {
        rec(
            &mut npos,
            pos,
            1,
            Some(fcs(IntraJointMode::DC, 1, true, mrl(sec))),
        );
    }
    let a = npos.intra_neighbours(16, 16, 16, 16);
    let mut fbs = st(16, 16);
    for (pos, sec) in [((7, 3), 0), ((7, 0), 1)] {
        rec(
            &mut fbs,
            pos,
            1,
            Some(fcs(IntraJointMode::DC, 0, false, mrl(sec))),
        );
    }
    let fb = fbs.intra_neighbours(8, 0, 4, 4);
    eqs! {
        (a.mrl_index_ctx(), a.mrl_sec_index_ctx(), a.fsc_mode_ctx(), a.use_dip_ctx()) => (1, 0, 1, 1);
        (fb.mrl_index_ctx(), fb.mrl_sec_index_ctx()) => (2, 1);
    }
    let mut smo = st(8, 8);
    let dis = MrlSelection::Disabled;
    let sm_f = IntraFacts::luma(IntraJointMode::DC, IntraYMode::Smooth, 0, 0, dis);
    eqs! { smo.intra_neighbours(0, 0, 4, 4).smoothness() => (false, false); }
    rec(&mut smo, (0, 4), 4, Some(sm_f));
    rec(&mut smo, (4, 0), 4, Some(IntraFacts::NONE));
    eqs! { smo.intra_neighbours(4, 4, 4, 4).smoothness() => (true, false); }
    let mut pal = st(32, 32);
    let above = LumaPalette::from_size_symbol(Symbol::new(2), [7, 11, 19, 23, 0, 0, 0, 0]);
    let left = LumaPalette::from_size_symbol(Symbol::new(0), [11, 17, 0, 0, 0, 0, 0, 0]);
    for (r, c, p) in [(0, 1, above), (1, 0, left)] {
        pal.update_luma_block(r, c, sq(1), Some(plain), Some(p))
            .unwrap();
    }
    let (cache, len) = pal.palette_cache(1, 1);
    pal.update_luma_block(15, 4, sq(1), Some(plain), Some(above))
        .unwrap();
    eqs! { &cache[..len] => &[7, 11, 11, 17, 19, 23]; pal.palette_cache(16, 4).1 => 0; pal.palettes => [above, left, above]; }
    let mut uv = st(32, 32);
    eqs! { uv.uv_edges(0, 0).cfl_ctx() => 0; }
    uv.update_chroma_block(0, 0, sq(4), UV_CFL).unwrap();
    eqs! { uv.uv_edges(0, 4).cfl_ctx() => 1; }
    uv.update_chroma_block(0, 4, sq(4), UV_SMOOTH).unwrap();
    uv.update_chroma_block(4, 0, sq(4), UV_CFL | UV_SMOOTH)
        .unwrap();
    eqs! {
        (uv.uv_edges(4, 4).cfl_ctx(), uv.uv_edges(4, 4).smoothness()) => (1, (true, true));
        uv.left_at(1, 4) & !(UV_CFL | UV_SMOOTH) => PARTITION_CONTEXT_LEFT[6];
    }
    uv.enter_sb_row();
    assert_eq!(uv.uv_edges(4, 4).cfl_ctx(), 0);
}
