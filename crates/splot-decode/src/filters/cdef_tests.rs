// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::filters::deblock::{DeblockBlock, DeblockPredictionUnit};
use crate::filters::lossless::LosslessBlockGrid;
use crate::test_support::with_auto_backend;
use splot_recon::{BitDepth, PixelFormat, PlaneId};

const DIRS: [[(i8, i8); 2]; 8] = [
    [(-1, 1), (-2, 2)],
    [(0, 1), (-1, 2)],
    [(0, 1), (0, 2)],
    [(0, 1), (1, 2)],
    [(1, 1), (2, 2)],
    [(1, 0), (2, 1)],
    [(1, 0), (2, 0)],
    [(1, 0), (2, -1)],
];
const PRI: [[i32; 2]; 2] = [[4, 2], [3, 3]];
const SEC: [i32; 2] = [2, 1];

macro_rules! t_items { ($($i:item)*) => { $($i)* }; }

t_items! {
fn constrain(d: i32, t: i32, damp: i32) -> i32 {
    if t == 0 { return 0; }
    let sh = (damp - (31 - t.leading_zeros() as i32)).max(0);
    (if d < 0 { -1 } else { 1 }) * d.abs().min((t - (d.abs() >> sh)).max(0))
}

fn scalar_cdef<T: ReconSample>(
    src: &[T], (w, h): (usize, usize), (sx, sy): (usize, usize), (mr, mc): (usize, usize),
    lk: &CdefLookup<'_>, dirs: &[(usize, i32)], plane: PlaneId,
) -> Vec<T> {
    let (mut out, bw, bh, bc) = (src.to_vec(), 8 >> sx, 8 >> sy, mc.div_ceil(STEP4));
    for r in (0..mr).step_by(STEP4) {
        let (tr0, tr1) = tile_span(lk.tile_row_starts, r, mr);
        let (sy0, sy1) = ((tr0 * MI_SIZE) >> sy, ((tr1 * MI_SIZE) >> sy).min(h));
        for c in (0..mc).step_by(STEP4) {
            let Some(idx) = lk.grid.strength_for_mi(r, c).unwrap() else { continue; };
            let lossless = |id| lk.lossless_grid.is_some_and(|g| (0..4).any(|i| g.plane_sample_lossless(id, (c + i % 2) * MI_SIZE, (r + i / 2) * MI_SIZE, 0, 0)));
            if lk.skip_grid.is_some_and(|g| g.all_skipped_8x8(r, c).unwrap()) || lossless(PlaneId::Y) || (plane != PlaneId::Y && lossless(PlaneId::U)) { continue; }
            let (yd, var) = dirs[(r / STEP4) * bc + (c / STEP4)];
            let [yf, uvf] = cdef_strengths(lk.strengths[idx], lk.coeff_shift, (lk.sub_x, lk.sub_y)).filters(yd, var);
            let f = if plane == PlaneId::Y { yf } else { uvf };
            if f.pri_str == 0 && f.sec_str == 0 { continue; }
            let (tc0, tc1) = tile_span(lk.tile_col_starts, c, mc);
            let (sx0, sx1) = ((tc0 * MI_SIZE) >> sx, ((tc1 * MI_SIZE) >> sx).min(w));
            let (x0, y0) = ((c * MI_SIZE) >> sx, (r * MI_SIZE) >> sy);
            let at = |x: isize, y: isize| (x >= sx0 as isize && x < sx1 as isize && y >= sy0 as isize && y < sy1 as isize).then(|| i32::from(src[y as usize * w + x as usize].to_u16()));
            for dy in 0..bh.min(h.saturating_sub(y0)) {
                for dx in 0..bw.min(w.saturating_sub(x0)) {
                    let (px, py) = ((x0 + dx) as isize, (y0 + dy) as isize);
                    let ctr = i32::from(src[(y0 + dy) * w + (x0 + dx)].to_u16());
                    let (mut sum, mut lo, mut hi) = (0, ctr, ctr);
                    for k in 0..2 {
                        for sgn in [-1isize, 1] {
                            let (oy, ox) = DIRS[f.dir][k];
                            if let Some(p) = at(px + sgn * ox as isize, py + sgn * oy as isize) {
                                sum += PRI[usize::from(((f.pri_str >> f.coeff_shift) & 1) != 0)][k] * constrain(p - ctr, f.pri_str, f.damping);
                                (lo, hi) = (lo.min(p), hi.max(p));
                            }
                            for off in [2usize, 6] {
                                let (syo, sxo) = DIRS[(f.dir + off) & 7][k];
                                if let Some(s) = at(px + sgn * sxo as isize, py + sgn * syo as isize) {
                                    sum += SEC[k] * constrain(s - ctr, f.sec_str, f.damping);
                                    (lo, hi) = (lo.min(s), hi.max(s));
                                }
                            }
                        }
                    }
                    let v = (ctr + ((8 + sum - i32::from(sum < 0)) >> 4)).clamp(lo, hi);
                    out[(y0 + dy) * w + (x0 + dx)] = T::try_from_u16(v as u16).unwrap();
                }
            }
        }
    }
    out
}

fn noise<T: ReconSample>(len: usize, max: u16, mut s: u32) -> Vec<T> {
    (0..len).map(|i| {
        s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let v = if (i / 64).is_multiple_of(5) { (max / 2).min(max) } else { ((s >> 16) as u16) % (max + 1) };
        T::try_from_u16(v).unwrap()
    }).collect()
}
fn strip<T>(buf: &[T], w: usize, h: usize, y0: usize, y1: usize) -> PlaneStrip<'_, T> {
    PlaneStrip { samples: &buf[y0 * w..y1 * w], width: w, stride: w, frame_height: h, origin_y: y0, rows: y1 - y0 }
}
fn strip_mut<T>(buf: &mut [T], w: usize, h: usize, y0: usize, y1: usize) -> PlaneStripMut<'_, T> {
    PlaneStripMut { samples: &mut buf[y0 * w..y1 * w], width: w, stride: w, frame_height: h, origin_y: y0, rows: y1 - y0 }
}

fn run_case<T: ReconSample + PartialEq + core::fmt::Debug>(
    (w, h): (usize, usize), fmt: PixelFormat, bd: BitDepth, tiles: Option<(&[u32], &[u32])>, skip: bool, lossless: bool, seed: u32,
) {
    let (sx, sy, has_uv) = (usize::from(fmt.subsampling_x()), usize::from(fmt.subsampling_y()), fmt != PixelFormat::Monochrome);
    let (cw, ch, mr, mc, max) = (w.div_ceil(1 << sx), h.div_ceil(1 << sy), h.div_ceil(MI_SIZE), w.div_ceil(MI_SIZE), bd.max_sample());
    let (y_src, u_src, v_src): (Vec<T>, Vec<T>, Vec<T>) = (
        noise(w * h, max, seed),
        if has_uv { noise(cw * ch, max, seed ^ 0x5555) } else { Vec::new() },
        if has_uv { noise(cw * ch, max, seed ^ 0xAAAA) } else { Vec::new() },
    );
    let fp = |y_pri, y_sec, uv_pri, uv_sec, damping| CdefFrameParams { y_pri, y_sec, uv_pri, uv_sec, damping };
    let strengths = [fp(7, 2, 5, 1, 5), fp(11, 4, 0, 2, 6), fp(0, 0, 0, 0, 5)];
    let (ur, uc) = (mr.div_ceil(CDEF_UNIT_MI), mc.div_ceil(CDEF_UNIT_MI));
    let grid = CdefUnitGrid::new(ur, uc, (0..ur * uc).map(|i| (i % 3) as u8).collect()).unwrap();
    let skip_grid = skip.then(|| CdefSkipGrid::from_8x8(mr, mc, (0..mr).step_by(STEP4).flat_map(|r| (0..mc).step_by(STEP4).map(move |c| {
        u8::from([r, (r + 1).min(mr - 1)].into_iter().all(|rr| [c, (c + 1).min(mc - 1)].into_iter().all(|cc| ((rr * mc + cc) / 2 + (rr * mc + cc) / mc).is_multiple_of(3))))
    })).collect()).unwrap());
    let ll_grid = lossless.then(|| {
        let block = |(r, c, n4)| DeblockBlock { r, c, n4w: n4, n4h: n4, tx: 0, flags: DeblockBlock::flags(Some(false), true), qindex: 0, prediction: DeblockPredictionUnit::new(0, 0), sub_pu_size: None };
        LosslessBlockGrid::from_deblock_blocks(mr, mc, &[(0, 0, 2), (4, 8, 4), (9, 5, 1)].map(block), &[(4, 4, 4), (4, 10, 4)].map(block)).unwrap()
    });
    let (cs, mut units) = (u32::from(bd.bits()) - 8, [None; 8]);
    fill_cdef_units(&mut units, &strengths, cs, (sx, sy));
    let lk = CdefLookup {
        strengths: &strengths, grid: &grid, tile_row_starts: tiles.map(|t| t.0), tile_col_starts: tiles.map(|t| t.1),
        skip_grid: skip_grid.as_ref(), lossless_grid: ll_grid.as_ref(), mi_rows: mr, mi_cols: mc, sub_x: sx, sub_y: sy, coeff_shift: cs, units: &units,
    };
    let (mut y_out, mut u_out, mut v_out, mut scratch) = (y_src.clone(), u_src.clone(), v_src.clone(), CdefStripScratch::default());
    with_auto_backend!(backend => {
        let mut dirs = Vec::new();
        for r in (0..mr).step_by(STEP4) {
            for c in (0..mc).step_by(STEP4) {
                let (x0, y0, mut pad) = (c * MI_SIZE, r * MI_SIZE, [0u16; CDEF_PADDED_AREA]);
                for dy in 0..8 {
                    let syy = y0 + dy.min(8.min(h - y0) - 1);
                    for dx in 0..8 { pad[(dy + 2) * CDEF_PADDED_SIDE + dx + 2] = y_src[syy * w + x0 + dx.min(8.min(w - x0) - 1)].to_u16(); }
                }
                dirs.push(cdef_direction_padded_with(backend, &pad, cs));
            }
        }
        for sy0 in (0..h).step_by(8) {
            let sy1 = (sy0 + 8).min(h);
            let (ry0, ry1) = (sy0.saturating_sub(2), (sy1 + 2).min(h));
            let (su, sv, du, dv) = if has_uv {
                let (c0, c1) = (sy0 >> sy, sy1.div_ceil(1 << sy));
                let (cr0, cr1) = (c0.saturating_sub(2), (c1 + 2).min(ch));
                (Some(strip(&u_src, cw, ch, cr0, cr1)), Some(strip(&v_src, cw, ch, cr0, cr1)), Some(strip_mut(&mut u_out, cw, ch, c0, c1)), Some(strip_mut(&mut v_out, cw, ch, c0, c1)))
            } else { (None, None, None, None) };
            cdef_filter_range(backend, &lk, sy0 / MI_SIZE..sy1.div_ceil(MI_SIZE).min(mr), (strip(&y_src, w, h, ry0, ry1), su, sv), (Some(strip_mut(&mut y_out, w, h, sy0, sy1)), du, dv), &mut scratch).unwrap();
        }
        assert_eq!(y_out, scalar_cdef(&y_src, (w, h), (0, 0), (mr, mc), &lk, &dirs, PlaneId::Y));
        if has_uv {
            assert_eq!(u_out, scalar_cdef(&u_src, (cw, ch), (sx, sy), (mr, mc), &lk, &dirs, PlaneId::U));
            assert_eq!(v_out, scalar_cdef(&v_src, (cw, ch), (sx, sy), (mr, mc), &lk, &dirs, PlaneId::V));
        }
    });
}

#[test]
fn cdef_strip_oracle_and_stripe_identity() {
    let (tr, tc) = ([0u32, 16, 32], [0u32, 16, 36]);
    for (sz, fmt, tiles, skip, ll, seed) in [
        ((144, 128), PixelFormat::Yuv420, None, false, false, 1),
        ((144, 128), PixelFormat::Yuv420, Some((&tr[..], &tc[..])), true, true, 2),
        ((72, 36), PixelFormat::Yuv422, None, false, false, 4),
        ((68, 28), PixelFormat::Monochrome, None, true, false, 5),
    ] { run_case::<u8>(sz, fmt, BitDepth::Eight, tiles, skip, ll, seed); }
    run_case::<u16>((132, 68), PixelFormat::Yuv420, BitDepth::Ten, None, true, true, 3);
    for w in [12, 39, 46].into_iter().chain(57..64).chain(81..89).chain(133..136) {
        let tiles = (w > 64).then_some((&tr[..], &tc[..]));
        run_case::<u8>((w, 28), PixelFormat::Yuv420, BitDepth::Eight, tiles, w % 2 == 0, false, w as u32);
        run_case::<u16>((w, 28), PixelFormat::Yuv420, BitDepth::Ten, tiles, true, false, w as u32);
    }

    let set = |y_pri, uv_pri| CdefFrameParams { y_pri, y_sec: 0, uv_pri, uv_sec: 0, damping: 5 };
    let grid = CdefUnitGrid::new(1, 2, vec![0, 1]).unwrap();
    let skip_all = CdefSkipGrid::from_8x8(8, 32, vec![1; 4 * 16]).unwrap();
    for (s, sk, exp) in [
        ([set(0, 0), set(0, 0)], None, [true, true]),
        ([set(0, 4), set(0, 0)], None, [true, false]),
        ([set(4, 0), set(0, 0)], None, [false, true]),
        ([set(4, 4), set(4, 4)], Some(&skip_all), [true, true]),
    ] {
        assert_eq!(cdef_stripe_identity(Some(&s), Some(&grid), sk, (8, 32), (0, 32)), exp);
    }
}
}
