// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use TileCoeffStateError as E;
use splot_core::headers::sequence::ChromaFormatIdc;

macro_rules! eqs { ($($a:expr => $b:expr);* $(;)?) => { $(assert_eq!($a, $b);)* }; }
macro_rules! ok { ($($c:expr);* $(;)?) => { $(assert!($c);)* }; }
macro_rules! bad_upd { ($s:expr, $b:expr; $($u:expr => $pat:pat),* $(,)?) => { $(ok! { matches!($s.update_after_coeffs($u).unwrap_err(), $pat); $s == $b; })* }; }

fn upd(plane: usize, x4: usize, y4: usize, w4: usize, h4: usize) -> CoeffContextUpdate {
    CoeffContextUpdate {
        plane,
        x4,
        y4,
        w4,
        h4,
        cul_level: 4,
        dc_category: 2,
    }
}
fn rst(
    plane: usize,
    c: usize,
    r: usize,
    w4: usize,
    h4: usize,
    sub_x: u32,
    sub_y: u32,
) -> CoeffContextReset {
    CoeffContextReset {
        plane,
        c,
        r,
        w4,
        h4,
        sub_x,
        sub_y,
    }
}
fn st444(r: usize, c: usize) -> TileCoeffContextState {
    TileCoeffContextState::new_for_tile_chroma(0..r, 0..c, ChromaFormatIdc::Yuv444).unwrap()
}

#[test]
fn update_after_coeffs_writes_above_and_left_ranges_only() {
    let mut s = st444(5, 6);
    s.update_after_coeffs(upd(0, 2, 1, 3, 2)).unwrap();
    eqs! {
        s.above_level(0).unwrap() => &[0, 0, 4, 4, 4, 0]; s.above_dc(0).unwrap() => &[0, 0, 2, 2, 2, 0];
        s.left_level(0).unwrap() => &[0, 4, 4, 0, 0]; s.left_dc(0).unwrap() => &[0, 2, 2, 0, 0];
        s.above_level(1).unwrap() => &[0; 6]; s.left_dc(2).unwrap() => &[0; 5];
    }
}

#[test]
fn update_after_coeffs_rejects_bad_facts_without_mutation() {
    let mut s = st444(2, 2);
    let before = s.clone();
    let mut dc3 = upd(0, 0, 0, 1, 1);
    dc3.dc_category = 3;
    bad_upd! { s, before;
        upd(3, 0, 0, 1, 1) => E::InvalidPlane { plane: 3 }, dc3 => E::InvalidDcCategory { dc_category: 3 },
        upd(0, 2, 0, 1, 1) => E::ContextRangeOutOfBounds { context: "above", start: 2, end: 3, len: 2 },
        upd(0, 0, 2, 1, 1) => E::ContextRangeOutOfBounds { context: "left", start: 2, end: 3, len: 2 },
        upd(0, 0, 0, 0, 1) => E::EmptyContextRange { axis: "columns" }, upd(0, 0, 0, 1, 0) => E::EmptyContextRange { axis: "rows" },
        upd(0, 1, 0, usize::MAX, 1) => E::CoordinateOverflow { coordinate: "above", base: 1, offset: usize::MAX },
        upd(0, 0, 1, 1, usize::MAX) => E::CoordinateOverflow { coordinate: "left", base: 1, offset: usize::MAX },
    }
}

#[test]
fn block_state_and_tile_coeff_context_invariants() {
    use ChromaFormatIdc as C;
    #[rustfmt::skip]
    const CHS: [C; 4] = [C::Monochrome, C::Yuv420, C::Yuv422, C::Yuv444];
    #[rustfmt::skip]
    const SUB: [(u32, u32, [u8; 6], [u8; 6]); 2] = [
        (1, 1, [4, 0, 0, 4, 4, 4], [2, 0, 0, 2, 2, 2]),
        (1, 0, [4, 4, 0, 0, 0, 0], [2, 2, 0, 0, 0, 0]),
    ];
    let mut blk = TransformCoeffBlockState::new(4, 3).unwrap();
    let (stride, pad_len) = (
        blk.level_stride(),
        blk.level_stride() * (3 + LEVEL_GRID_PAD),
    );
    eqs! { (blk.width(), blk.height(), stride) => (4, 3, LEVEL_STRIDE); blk.quant_sign() => vec![0; pad_len].as_slice(); }
    ok! { blk.level().iter().all(|&l| l == 0); blk.quant_sign.is_empty(); }
    blk.set_level(2, 1, 7).unwrap();
    blk.set_quant_sign(2, 1, -1).unwrap();
    eqs! {
        (blk.level_at(2, 1).unwrap(), blk.quant_sign_at(2, 1).unwrap()) => (7, -1);
        (blk.level()[2 * stride + 1], blk.quant_sign()[2 * stride + 1]) => (7, -1);
    }
    assert!(!blk.quant_sign.is_empty());

    let mut lg = TransformCoeffBlockState::new(32, 32).unwrap();
    lg.set_level(31, 31, 5).unwrap();
    drop(lg);
    ok! { TransformCoeffBlockState::new(4, 4).unwrap().level().iter().all(|&l| l == 0); }

    let mut fsc = TransformCoeffBlockState::new(4, 3).unwrap();
    fsc.quant_sign.reserve(pad_len);
    let ptr = fsc.quant_sign.as_ptr();
    fsc.ensure_quant_sign();
    ok! { fsc.quant_sign.as_ptr() == ptr; fsc.quant_sign == vec![0; pad_len]; }

    let mut blk4 = TransformCoeffBlockState::new(4, 4).unwrap();
    ok! {
        matches!(TransformCoeffBlockState::new(0, 4).unwrap_err(), E::InvalidAdjustedTransformExtent { axis: "width", value: 0 });
        matches!(TransformCoeffBlockState::new(33, 4).unwrap_err(), E::InvalidAdjustedTransformExtent { axis: "width", value: 33 });
        matches!(blk4.level_at(4, 0).unwrap_err(), E::TransformCoordinateOutOfBounds { row: 4, col: 0, height: 4, width: 4 });
        matches!(blk4.set_quant_sign(4, 0, 1).unwrap_err(), E::TransformCoordinateOutOfBounds { row: 4, col: 0, height: 4, width: 4 });
        blk4.quant_sign.is_empty(); TransformCoeffBlockState::allocation(32, 32).unwrap() == 1024; TileCoeffContextState::allocation(6, 8).is_ok();
    }

    let max_mi = 2 * (((1_usize << 16) + 7) >> 3);
    for ch in CHS {
        ok! { TileCoeffContextState::new_for_tile_chroma(0..max_mi, 0..max_mi, ch).is_ok(); }
    }
    let zero = st444(2, 3);
    for plane in 0..3 {
        eqs! { zero.above_level(plane).unwrap() => [0; 3]; zero.above_dc(plane).unwrap() => [0; 3]; zero.left_level(plane).unwrap() => [0; 2]; zero.left_dc(plane).unwrap() => [0; 2]; }
    }

    let mut sub = TileCoeffContextState::new_for_tile_chroma(0..72, 0..88, C::Yuv420).unwrap();
    sub.update_after_coeffs(upd(1, 32, 0, 16, 8)).unwrap();
    let (sal, sll) = (sub.above_level(1).unwrap(), sub.left_level(1).unwrap());
    ok! { sal.len() == 44; sal[32..44].iter().all(|&v| v == 4); sll.len() == 36; sll[0..8].iter().all(|&v| v == 4); }

    let mut abs = TileCoeffContextState::new_for_tile_chroma(4..8, 8..12, C::Yuv420).unwrap();
    abs.update_after_coeffs(upd(0, 9, 5, 2, 2)).unwrap();
    eqs! {
        abs.above_level(0).unwrap() => [0, 4, 4, 0]; abs.left_level(0).unwrap() => [0, 4, 4, 0];
        (abs.above_level(1).unwrap().len(), abs.left_level(1).unwrap().len()) => (2, 2);
    }

    let (mut bot, mut ub) = (st444(270, 480), upd(0, 0, 256, 16, 16));
    (ub.cul_level, ub.dc_category) = (3, 2);
    bot.update_after_coeffs(ub).unwrap();
    let (bll, bld) = (bot.left_level(0).unwrap(), bot.left_dc(0).unwrap());
    let bal = bot.above_level(0).unwrap();
    ok! {
        (bll.len(), bld.len()) == (270, 270);
        bll.iter().zip(&bld).enumerate().all(|(row, (&lvl, &dc))| (lvl, dc) == if row >= 256 { (3, 2) } else { (0, 0) });
        bal[..16].iter().all(|&v| v == 3); bal[16] == 0;
    }

    let (mut rgt, mut ur) = (st444(270, 480), upd(0, 466, 0, 16, 16));
    (ur.cul_level, ur.dc_category) = (4, 1);
    rgt.update_after_coeffs(ur).unwrap();
    let (ral, rll) = (rgt.above_level(0).unwrap(), rgt.left_level(0).unwrap());
    ok! { ral.len() == 480; ral.iter().enumerate().all(|(col, &lvl)| lvl == if col >= 466 { 4 } else { 0 }); rll[..16].iter().all(|&v| v == 4); rll[16] == 0; }

    for (sx, sy, ll, ld) in SUB {
        let mut st = st444(6, 8);
        st.update_after_coeffs(upd(1, 0, 0, 8, 6)).unwrap();
        st.reset_block_context_plane(rst(1, 2, 2, 4, 4, sx, sy))
            .unwrap();
        eqs! {
            st.above_level(1).unwrap() => [4, 0, 0, 4, 4, 4, 4, 4]; st.above_dc(1).unwrap() => [2, 0, 0, 2, 2, 2, 2, 2];
            st.left_level(1).unwrap() => ll; st.left_dc(1).unwrap() => ld;
        }
    }

    let mut er = st444(2, 2);
    er.reset_block_context_plane(rst(2, 0, 0, 1, 1, 1, 1))
        .unwrap();
    eqs! { er.above_level(2).unwrap() => [0, 0]; er.left_dc(2).unwrap() => [0, 0]; }
    let mut ov = st444(270, 16);
    ov.above[0].fill(7 | 3 << DC_CATEGORY_SHIFT);
    ov.left[0].fill(7 | 3 << DC_CATEGORY_SHIFT);
    ov.reset_block_context_plane(rst(0, 0, 256, 16, 16, 0, 0))
        .unwrap();
    let mut ro = st444(8, 8);
    ro.above[0].fill(5 | 1 << DC_CATEGORY_SHIFT);
    ro.reset_block_context_plane(rst(0, 6, 0, 4, 1, 0, 0))
        .unwrap();
    let mut oob = st444(4, 4);
    eqs! { ro.above_level(0).unwrap() => [5, 5, 5, 5, 5, 5, 0, 0]; ro.above_dc(0).unwrap() => [1, 1, 1, 1, 1, 1, 0, 0]; }
    ok! {
        ov.above_level(0).unwrap().iter().all(|&v| v == 0); ov.above_dc(0).unwrap().iter().all(|&v| v == 0);
        ov.left_level(0).unwrap().into_iter().zip(ov.left_dc(0).unwrap()).enumerate().all(|(r, p)| p == if r >= 256 { (0, 0) } else { (7, 3) });
        matches!(er.reset_block_context_plane(rst(0, usize::MAX, 0, 1, 1, 0, 0)).unwrap_err(), E::CoordinateOverflow { coordinate: "column", base: usize::MAX, offset: 1 });
        matches!(er.reset_block_context_plane(rst(0, 0, 0, 1, 1, 2, 0)).unwrap_err(), E::InvalidSubsampling { axis: "x", value: 2 });
        matches!(oob.reset_block_context_plane(rst(0, 4, 0, 1, 1, 0, 0)).unwrap_err(), E::ContextRangeOutOfBounds { context: "above reset", start: 4, len: 4, .. });
        matches!(oob.reset_block_context_plane(rst(0, 0, 4, 1, 1, 0, 0)).unwrap_err(), E::ContextRangeOutOfBounds { context: "left reset", start: 4, len: 4, .. });
        matches!(TileCoeffContextState::new_for_tile_chroma(0..0, 0..1, C::Yuv444).unwrap_err(), E::EmptyTileDimensions { mi_rows: 0, mi_cols: 1 });
        matches!(st444(1, 1).above_dc(3).unwrap_err(), E::InvalidPlane { plane: 3 });
    }
}
