// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::filters::deblock::{DeblockBlock, DeblockPredictionUnit};
use crate::filters::lossless::LosslessBlockGrid;
use crate::test_support::with_auto_backend;
use splot_recon::{BitDepth, PixelFormat, PlaneId};

const CDEF_DIR_OFFSETS: [[(i8, i8); 2]; 8] = [
    [(-1, 1), (-2, 2)],
    [(0, 1), (-1, 2)],
    [(0, 1), (0, 2)],
    [(0, 1), (1, 2)],
    [(1, 1), (2, 2)],
    [(1, 0), (2, 1)],
    [(1, 0), (2, 0)],
    [(1, 0), (2, -1)],
];
const CDEF_PRI_TAPS: [[i32; 2]; 2] = [[4, 2], [3, 3]];
const CDEF_SEC_TAPS: [i32; 2] = [2, 1];

fn cdef_constrain(diff: i32, threshold: i32, damping: i32) -> i32 {
    if threshold == 0 {
        return 0;
    }
    let shift = (damping - (31 - threshold.leading_zeros() as i32)).max(0);
    let sign = if diff < 0 { -1 } else { 1 };
    sign * diff.abs().min((threshold - (diff.abs() >> shift)).max(0))
}

fn scalar_cdef_plane<T: ReconSample>(
    src: &[T],
    (w, h): (usize, usize),
    (sub_x, sub_y): (usize, usize),
    (mi_rows, mi_cols): (usize, usize),
    lookup: &CdefLookup<'_>,
    y_dirs: &[(usize, i32)],
    plane: PlaneId,
) -> Vec<T> {
    let mut out = src.to_vec();
    let bw = 8 >> sub_x;
    let bh = 8 >> sub_y;
    let bcols = mi_cols.div_ceil(STEP4);
    for r in (0..mi_rows).step_by(STEP4) {
        let (tr0, tr1) = tile_span(lookup.tile_row_starts, r, mi_rows);
        let (sy0, sy1) = ((tr0 * MI_SIZE) >> sub_y, ((tr1 * MI_SIZE) >> sub_y).min(h));
        for c in (0..mi_cols).step_by(STEP4) {
            let Some(idx) = lookup.grid.strength_for_mi(r, c).unwrap() else {
                continue;
            };
            let params = lookup.strengths[idx];
            let Some(planes) = lookup.block_planes(r, c, true).unwrap() else {
                continue;
            };
            if (plane == PlaneId::Y && !planes.luma) || (plane != PlaneId::Y && !planes.chroma) {
                continue;
            }
            let (y_dir, var) = y_dirs[(r / STEP4) * bcols + (c / STEP4)];
            let [yf, uvf] =
                cdef_strengths(params, lookup.coeff_shift, (lookup.sub_x, lookup.sub_y))
                    .filters(y_dir, var);
            let f = if plane == PlaneId::Y { yf } else { uvf };
            if f.pri_str == 0 && f.sec_str == 0 {
                continue;
            }
            let (tc0, tc1) = tile_span(lookup.tile_col_starts, c, mi_cols);
            let (sx0, sx1) = ((tc0 * MI_SIZE) >> sub_x, ((tc1 * MI_SIZE) >> sub_x).min(w));
            let (x0, y0) = ((c * MI_SIZE) >> sub_x, (r * MI_SIZE) >> sub_y);
            let (w_blk, h_blk) = (bw.min(w.saturating_sub(x0)), bh.min(h.saturating_sub(y0)));
            let sample = |x: isize, y: isize| -> Option<i32> {
                if x < sx0 as isize || x >= sx1 as isize || y < sy0 as isize || y >= sy1 as isize {
                    return None;
                }
                Some(i32::from(src[y as usize * w + x as usize].to_u16()))
            };
            for dy in 0..h_blk {
                for dx in 0..w_blk {
                    let (px, py) = ((x0 + dx) as isize, (y0 + dy) as isize);
                    let center = i32::from(src[(y0 + dy) * w + (x0 + dx)].to_u16());
                    let (mut sum, mut min_v, mut max_v) = (0i32, center, center);
                    for k in 0..2 {
                        for sign in [-1isize, 1] {
                            let (oy, ox) = CDEF_DIR_OFFSETS[f.dir][k];
                            if let Some(p) =
                                sample(px + sign * ox as isize, py + sign * oy as isize)
                            {
                                sum += CDEF_PRI_TAPS
                                    [usize::from(((f.pri_str >> f.coeff_shift) & 1) != 0)][k]
                                    * cdef_constrain(p - center, f.pri_str, f.damping);
                                min_v = min_v.min(p);
                                max_v = max_v.max(p);
                            }
                            for dir_off in [2usize, 6] {
                                let (sy, sx) = CDEF_DIR_OFFSETS[(f.dir + dir_off) & 7][k];
                                if let Some(s) =
                                    sample(px + sign * sx as isize, py + sign * sy as isize)
                                {
                                    sum += CDEF_SEC_TAPS[k]
                                        * cdef_constrain(s - center, f.sec_str, f.damping);
                                    min_v = min_v.min(s);
                                    max_v = max_v.max(s);
                                }
                            }
                        }
                    }
                    let val = (center + ((8 + sum - i32::from(sum < 0)) >> 4)).clamp(min_v, max_v);
                    out[(y0 + dy) * w + (x0 + dx)] = T::try_from_u16(val as u16).unwrap();
                }
            }
        }
    }
    out
}

fn luma_directions<T: ReconSample>(
    backend: SimdBackend,
    y: &[T],
    (w, h): (usize, usize),
    (mi_rows, mi_cols): (usize, usize),
    coeff_shift: u32,
) -> Vec<(usize, i32)> {
    let mut dirs = Vec::new();
    for r in (0..mi_rows).step_by(STEP4) {
        for c in (0..mi_cols).step_by(STEP4) {
            let (x0, y0) = (c * MI_SIZE, r * MI_SIZE);
            let (bw, bh) = (8.min(w - x0), 8.min(h - y0));
            let mut pad = [0u16; CDEF_PADDED_AREA];
            for dy in 0..8 {
                let sy = y0 + dy.min(bh - 1);
                for dx in 0..8 {
                    let sx = x0 + dx.min(bw - 1);
                    pad[(dy + 2) * CDEF_PADDED_SIDE + dx + 2] = y[sy * w + sx].to_u16();
                }
            }
            dirs.push(cdef_direction_padded_with(backend, &pad, coeff_shift));
        }
    }
    dirs
}

fn make_noise<T: ReconSample>(len: usize, max: u16, mut seed: u32) -> Vec<T> {
    (0..len)
        .map(|i| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let v = if (i / 64).is_multiple_of(5) {
                (max / 2).min(max)
            } else {
                ((seed >> 16) as u16) % (max + 1)
            };
            T::try_from_u16(v).unwrap()
        })
        .collect()
}

fn run_strip_oracle_case<T: ReconSample + PartialEq + core::fmt::Debug>(
    (w, h): (usize, usize),
    fmt: PixelFormat,
    bd: BitDepth,
    tiles: Option<(&[u32], &[u32])>,
    with_skip: bool,
    with_lossless: bool,
    seed: u32,
) {
    let (sub_x, sub_y) = (
        usize::from(fmt.subsampling_x()),
        usize::from(fmt.subsampling_y()),
    );
    let has_chroma = fmt != PixelFormat::Monochrome;
    let (cw, ch) = (w.div_ceil(1 << sub_x), h.div_ceil(1 << sub_y));
    let (mi_rows, mi_cols) = (h.div_ceil(MI_SIZE), w.div_ceil(MI_SIZE));
    let max = bd.max_sample();
    let y_src: Vec<T> = make_noise(w * h, max, seed);
    let u_src: Vec<T> = if has_chroma {
        make_noise(cw * ch, max, seed ^ 0x5555)
    } else {
        Vec::new()
    };
    let v_src: Vec<T> = if has_chroma {
        make_noise(cw * ch, max, seed ^ 0xAAAA)
    } else {
        Vec::new()
    };
    let strengths = [
        CdefFrameParams {
            y_pri: 7,
            y_sec: 2,
            uv_pri: 5,
            uv_sec: 1,
            damping: 5,
        },
        CdefFrameParams {
            y_pri: 0,
            y_sec: 0,
            uv_pri: 0,
            uv_sec: 0,
            damping: 5,
        },
        CdefFrameParams {
            y_pri: 11,
            y_sec: 4,
            uv_pri: 0,
            uv_sec: 2,
            damping: 6,
        },
    ];
    let (ur, uc) = (
        mi_rows.div_ceil(CDEF_UNIT_MI),
        mi_cols.div_ceil(CDEF_UNIT_MI),
    );
    let grid = CdefUnitGrid::new(ur, uc, (0..ur * uc).map(|i| (i % 3) as u8).collect()).unwrap();
    let skip_grid = with_skip.then(|| {
        CdefSkipGrid::new(
            mi_rows,
            mi_cols,
            (0..mi_rows * mi_cols)
                .map(|i| u8::from((i / 2 + i / mi_cols).is_multiple_of(3)))
                .collect(),
        )
        .unwrap()
    });
    let lossless_grid = with_lossless.then(|| {
        LosslessBlockGrid::from_deblock_blocks(
            mi_rows,
            mi_cols,
            &[DeblockBlock {
                r: 0,
                c: 0,
                n4w: 2,
                n4h: 2,
                tx: 0,
                skip: false,
                lossless: true,
                qindex: 0,
                prediction: DeblockPredictionUnit::new(0, 0, 0),
                sub_pu_size: None,
            }],
            &[],
        )
        .unwrap()
    });
    let coeff_shift = u32::from(bd.bits()) - 8;
    let units = cdef_units(&strengths, coeff_shift, (sub_x, sub_y));
    let lookup = CdefLookup {
        strengths: &strengths,
        grid: &grid,
        tile_row_starts: tiles.map(|(r, _)| r),
        tile_col_starts: tiles.map(|(_, c)| c),
        skip_grid: skip_grid.as_ref(),
        lossless_grid: lossless_grid.as_ref(),
        mi_rows,
        mi_cols,
        sub_x,
        sub_y,
        coeff_shift,
        units: &units,
    };
    let (mut y_out, mut u_out, mut v_out) = (y_src.clone(), u_src.clone(), v_src.clone());
    let mut scratch = CdefStripScratch::default();
    with_auto_backend!(backend => {
        let dirs = luma_directions(backend, &y_src, (w, h), (mi_rows, mi_cols), coeff_shift);
        for strip_y in (0..h).step_by(8) {
            let strip_end = (strip_y + 8).min(h);
            let y_ring_start = strip_y.saturating_sub(2);
            let y_ring_end = (strip_end + 2).min(h);
            let src_y = PlaneStrip {
                samples: &y_src[y_ring_start * w..y_ring_end * w],
                width: w,
                stride: w,
                frame_height: h,
                origin_y: y_ring_start,
                rows: y_ring_end - y_ring_start,
            };
            let dst_y = PlaneStripMut {
                samples: &mut y_out[strip_y * w..strip_end * w],
                width: w,
                stride: w,
                frame_height: h,
                origin_y: strip_y,
                rows: strip_end - strip_y,
            };
            let (src_u, src_v, dst_u, dst_v) = if has_chroma {
                let (c0, c1) = (strip_y >> sub_y, strip_end.div_ceil(1 << sub_y));
                let (cr0, cr1) = (c0.saturating_sub(2), (c1 + 2).min(ch));
                (
                    Some(PlaneStrip {
                        samples: &u_src[cr0 * cw..cr1 * cw],
                        width: cw,
                        stride: cw,
                        frame_height: ch,
                        origin_y: cr0,
                        rows: cr1 - cr0,
                    }),
                    Some(PlaneStrip {
                        samples: &v_src[cr0 * cw..cr1 * cw],
                        width: cw,
                        stride: cw,
                        frame_height: ch,
                        origin_y: cr0,
                        rows: cr1 - cr0,
                    }),
                    Some(PlaneStripMut {
                        samples: &mut u_out[c0 * cw..c1 * cw],
                        width: cw,
                        stride: cw,
                        frame_height: ch,
                        origin_y: c0,
                        rows: c1 - c0,
                    }),
                    Some(PlaneStripMut {
                        samples: &mut v_out[c0 * cw..c1 * cw],
                        width: cw,
                        stride: cw,
                        frame_height: ch,
                        origin_y: c0,
                        rows: c1 - c0,
                    }),
                )
            } else {
                (None, None, None, None)
            };
            cdef_filter_strip(
                backend,
                &lookup,
                strip_y / MI_SIZE,
                (src_y, src_u, src_v),
                (Some(dst_y), dst_u, dst_v),
                &mut scratch,
            )
            .unwrap();
        }
        assert_eq!(
            y_out,
            scalar_cdef_plane(&y_src, (w, h), (0, 0), (mi_rows, mi_cols), &lookup, &dirs, PlaneId::Y)
        );
        if has_chroma {
            assert_eq!(
                u_out,
                scalar_cdef_plane(&u_src, (cw, ch), (sub_x, sub_y), (mi_rows, mi_cols), &lookup, &dirs, PlaneId::U)
            );
            assert_eq!(
                v_out,
                scalar_cdef_plane(&v_src, (cw, ch), (sub_x, sub_y), (mi_rows, mi_cols), &lookup, &dirs, PlaneId::V)
            );
        }
    });
}

#[test]
fn cdef_strip_matches_scalar_oracle_across_formats_depths_tiles_and_masks() {
    let tr = [0u32, 16, 32];
    let tc = [0u32, 16, 36];
    run_strip_oracle_case::<u8>(
        (144, 128),
        PixelFormat::Yuv420,
        BitDepth::Eight,
        None,
        false,
        false,
        1,
    );
    run_strip_oracle_case::<u8>(
        (144, 128),
        PixelFormat::Yuv420,
        BitDepth::Eight,
        Some((&tr, &tc)),
        true,
        true,
        2,
    );
    run_strip_oracle_case::<u16>(
        (132, 68),
        PixelFormat::Yuv420,
        BitDepth::Ten,
        None,
        true,
        true,
        3,
    );
    run_strip_oracle_case::<u8>(
        (72, 36),
        PixelFormat::Yuv422,
        BitDepth::Eight,
        None,
        false,
        false,
        4,
    );
    run_strip_oracle_case::<u8>(
        (68, 28),
        PixelFormat::Monochrome,
        BitDepth::Eight,
        None,
        true,
        false,
        5,
    );
}

#[test]
fn stripe_identity_follows_strengths_and_skipped_blocks() {
    let set = |y_pri, uv_pri| CdefFrameParams {
        y_pri,
        y_sec: 0,
        uv_pri,
        uv_sec: 0,
        damping: 5,
    };
    let grid = CdefUnitGrid::new(1, 2, vec![0, 1]).unwrap();
    let skip_all = CdefSkipGrid::new(8, 32, vec![1; 8 * 32]).unwrap();
    assert_eq!(
        cdef_stripe_identity(
            Some(&[set(0, 0), set(0, 0)]),
            Some(&grid),
            None,
            (8, 32),
            (0, 32)
        ),
        [true, true]
    );
    assert_eq!(
        cdef_stripe_identity(
            Some(&[set(0, 4), set(0, 0)]),
            Some(&grid),
            None,
            (8, 32),
            (0, 32)
        ),
        [true, false]
    );
    assert_eq!(
        cdef_stripe_identity(
            Some(&[set(4, 0), set(0, 0)]),
            Some(&grid),
            None,
            (8, 32),
            (0, 32)
        ),
        [false, true]
    );
    assert_eq!(
        cdef_stripe_identity(
            Some(&[set(4, 4), set(4, 4)]),
            Some(&grid),
            Some(&skip_all),
            (8, 32),
            (0, 32),
        ),
        [true, true]
    );
}
