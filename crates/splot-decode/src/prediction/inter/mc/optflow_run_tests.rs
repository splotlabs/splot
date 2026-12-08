// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::super::tests::frame_for;
use super::*;
use splot_recon::{BitDepth, DecodedFrame, PixelFormat};

const WIDTH: usize = 64;
const HEIGHT: usize = 32;

fn mv(row: i32, col: i32) -> MotionVector {
    MotionVector { row, col }
}

fn reference<T: ReconSample>(
    bd: BitDepth,
    format: PixelFormat,
    (w, h): (usize, usize),
    seed: usize,
) -> DecodedFrame<T> {
    let max = usize::from(bd.max_sample());
    let mk = |len: usize, salt: usize| {
        (0..len)
            .map(|i| T::try_from_u16(((i * seed + salt * 7 + i / 5) % (max + 1)) as u16).unwrap())
            .collect()
    };
    let chroma_len =
        w.div_ceil(1 << format.subsampling_x()) * h.div_ceil(1 << format.subsampling_y());
    frame_for(
        bd,
        format,
        w,
        h,
        mk(w * h, 1),
        mk(chroma_len, 2),
        mk(chroma_len, 3),
    )
}

fn predict<T: ReconSample + Send>(
    references: &[DecodedFrame<T>; 2],
    rect: McBlockRect,
    (cells, columns, unit_size): (&[MotionCell], usize, usize),
    (refine, merge, implicit_mask): (bool, bool, bool),
) -> Vec<u16> {
    let info = references[0].info();
    let first = cells[0].base_mvs;
    let block = InterBlockParams::compound_average(
        ReferenceSamples::settled(&references[0]),
        ReferenceSamples::settled(&references[1]),
        rect,
        first[0],
        first[1],
        InterpolationFilter::EightTap,
        CompoundBlend::average_with_implicit_mask(implicit_mask),
    )
    .with_refinemv(refine)
    .with_optflow_distances((unit_size != 16).then_some([1, -1]))
    .into_compound()
    .unwrap();
    let mut ws = super::super::tests::workspace_for::<T>(
        info.bit_depth(),
        info.pixel_format(),
        WIDTH,
        HEIGHT,
    );
    let mut units = RefinedUnits::with_cells(cells.to_vec(), columns, unit_size, merge);
    crate::test_support::with_auto_backend!(b => predict_refined_block(b, &mut CurrentFrameSurface::Frame(&mut ws), &block, &mut units, ByteOffset::new(0))).unwrap();
    let frame = ws.freeze().unwrap();
    super::super::mc_planes(info.pixel_format())
        .into_iter()
        .filter_map(|(p, ..)| frame.plane(p))
        .flat_map(|p| {
            p.visible_rows()
                .flat_map(|r| r.iter().map(|s| s.to_u16()))
                .collect::<Vec<_>>()
        })
        .collect()
}

#[test]
fn merged_and_uniform_fullpel_runs_match_per_cell_prediction() {
    fn check<T: ReconSample + Send>(bd: BitDepth, format: PixelFormat) {
        let refs = [13, 29].map(|s| reference::<T>(bd, format, (WIDTH, HEIGHT), s));
        let (still, shifted, subpel, outside) = (
            [mv(0, 0); 2],
            [mv(16, -32), mv(-16, 32)],
            [mv(3, -5), mv(-2, 7)],
            [mv(-64, 0), mv(64, 0)],
        );
        let (right, left) = ([mv(0, 48); 2], [mv(0, -48); 2]);
        let cells = [
            still, still, still, shifted, shifted, shifted, shifted, shifted, shifted, subpel,
            outside, outside, right, right, left, left, still, still,
        ]
        .map(|mvs| MotionCell {
            base_mvs: still,
            mvs: mvs.map(|v| [v.row * 2, v.col * 2]),
        });
        for rect in [
            McBlockRect::from_luma_rect(8, 8, 48, 24),
            McBlockRect::from_luma_rect(0, 0, 48, 24),
            McBlockRect::from_luma_rect(WIDTH - 48, HEIGHT - 24, 48, 24),
        ] {
            for (refine, mask) in [(false, false), (true, false), (false, true), (true, true)] {
                assert_eq!(
                    predict(&refs, rect, (&cells, 6, 8), (refine, true, mask)),
                    predict(&refs, rect, (&cells, 6, 8), (refine, false, mask))
                );
            }
        }
        assert!(fullpel_run_pairs(&cells, 6));
        assert!(!fullpel_run_pairs(
            &[
                MotionCell::from_refinemv(subpel),
                MotionCell::from_refinemv(shifted)
            ],
            2
        ));

        if format == PixelFormat::Yuv422 {
            return;
        }
        let rects = [
            McBlockRect::from_luma_rect(16, 8, 32, 16),
            McBlockRect::from_luma_rect(0, 0, 32, 16),
            McBlockRect::from_luma_rect(WIDTH - 32, HEIGHT - 16, 32, 16),
            McBlockRect::from_luma_rect(24, 8, 8, 16),
        ];
        let candidates = [
            [mv(0, 0); 2],
            [mv(16, -16), mv(-16, 16)],
            [mv(-64, 0), mv(64, 0)],
        ];
        for (rect, cand, delta) in rects.into_iter().flat_map(|r| {
            candidates
                .into_iter()
                .flat_map(move |c| [[0, 0], [32, -32], [0, 96]].map(|d| (r, c, d)))
        }) {
            let cell = MotionCell::from_optflow(cand, [delta; 2]);
            for (unit, refine) in [(16, true), (8, true), (8, false), (4, false)] {
                if rect.luma_w < unit {
                    continue;
                }
                let cols = rect.luma_w / unit;
                let ucells = vec![cell; cols * (rect.luma_h / unit)];
                assert_eq!(
                    predict(&refs, rect, (&ucells, cols, unit), (refine, true, false)),
                    predict(&refs, rect, (&ucells, cols, unit), (refine, false, false))
                );
                let block = InterBlockParams::compound_average(
                    ReferenceSamples::settled(&refs[0]),
                    ReferenceSamples::settled(&refs[1]),
                    rect,
                    cand[0],
                    cand[1],
                    InterpolationFilter::EightTap,
                    CompoundBlend::default(),
                )
                .into_compound()
                .unwrap();
                let pred = super::super::compound_subpel_plane(
                    &block,
                    PlaneId::Y,
                    0,
                    0,
                    ByteOffset::new(0),
                )
                .unwrap();
                let rslice = if refine {
                    (core::slice::from_ref(&cand), 0, 16)
                } else {
                    (&[][..], 0, 0)
                };
                let params = uniform_fullpel_params(
                    &pred,
                    &ucells,
                    rslice,
                    (0, 0),
                    (
                        bd,
                        InterpolationFilter::EightTap,
                        (unit == 8).then_some((8, 8)),
                    ),
                    (false, CWP_EQUAL, (WIDTH, HEIGHT)),
                );
                if cand == candidates[0] && rect.luma_y == 8 && rect.luma_w == 32 {
                    assert_eq!(params.is_none(), delta[1] == 96 && (refine || unit == 8));
                }
            }
        }
    }
    check::<u8>(BitDepth::Eight, PixelFormat::Yuv420);
    check::<u16>(BitDepth::Ten, PixelFormat::Yuv420);
    check::<u8>(BitDepth::Eight, PixelFormat::Yuv444);
    check::<u8>(BitDepth::Eight, PixelFormat::Yuv422);
}

#[test]
fn fullpel_center_sad_matches_the_search_windows() {
    let seeded = |s| reference::<u8>(BitDepth::Eight, PixelFormat::Yuv420, (WIDTH, HEIGHT), s);
    let mut decisions = [0; 2];
    for refs in [[seeded(13), seeded(29)], [seeded(13), seeded(13)]] {
        let info = refs[0].info();
        for (unit, x, y) in [(16, 24, 8), (8, 16, 8), (16, 0, 0)] {
            for cands in [
                [mv(0, 0); 2],
                [mv(8, -16), mv(-8, 16)],
                [mv(3, 0), mv(0, 0)],
                [mv(-64, 0), mv(64, 0)],
            ] {
                let block = InterBlockParams::compound_average(
                    ReferenceSamples::settled(&refs[0]),
                    ReferenceSamples::settled(&refs[1]),
                    McBlockRect::from_luma_rect(x, y, unit, unit),
                    cands[0],
                    cands[1],
                    InterpolationFilter::EightTap,
                    CompoundBlend::default(),
                )
                .into_compound()
                .unwrap();
                let rect = McBlockRect::from_luma_rect(x, y, unit + 8, unit + 8);
                let mut luma = LumaReference::pair(info, &block, ByteOffset::new(0));
                let ends = crate::test_support::with_auto_backend!(b => fullpel_center_ends_search(b, &mut luma, rect, cands)).unwrap();
                let mut windows = [[0u8; 24 * 24]; 2];
                crate::test_support::with_auto_backend!(b => search_windows(b, &mut luma, rect, cands, true, windows.each_mut())).unwrap();
                if cands.iter().any(|v| (v.row | v.col) & 7 != 0) {
                    assert_eq!(ends, None);
                    continue;
                }
                let Some(ends) = ends else { continue };
                let (stride, sad_h) = (unit + 8, unit + 4);
                let sad: u32 = (0..sad_h)
                    .step_by(2)
                    .flat_map(|r| (0..stride - 4).map(move |c| (2 + r) * stride + 2 + c))
                    .map(|i| u32::from(windows[0][i].abs_diff(windows[1][i])))
                    .sum();
                let expected = sad - (sad >> 3) < (2 * (stride - 4) * sad_h) as u32;
                assert_eq!(ends, expected);
                decisions[usize::from(expected)] += 1;
            }
        }
    }
    assert!(decisions.iter().all(|&c| c > 0));
}

fn lcg(s: &mut u64) -> u64 {
    *s = s
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    *s >> 33
}

fn noisy_ramps<T: ReconSample>(
    bd: BitDepth,
    (w, h): (usize, usize),
    noise: u64,
    noisy: impl Fn(usize) -> bool,
    s: &mut u64,
) -> [DecodedFrame<T>; 2] {
    let max = u64::from(bd.max_sample());
    let base: Vec<u64> = (0..w * h)
        .map(|i| ((i % w) as u64 * 5 + (i / w) as u64 * 3 + lcg(s) % 3) % (max + 1))
        .collect();
    let other: Vec<u64> = (0..base.len())
        .map(|i| base[i] + u64::from(noisy(i % w)) * (lcg(s) % (noise + 1)))
        .collect();
    [base, other].map(|luma| {
        let mk = |v: u64| T::try_from_u16(v.min(max) as u16).unwrap();
        let chroma = vec![mk(64); (w / 2) * (h / 2)];
        frame_for(
            bd,
            PixelFormat::Yuv420,
            w,
            h,
            luma.into_iter().map(mk).collect(),
            chroma.clone(),
            chroma,
        )
    })
}

fn check_tip_grid<T: ReconSample>(
    refs: &[DecodedFrame<T>; 2],
    mvs: &[[MotionVector; 2]],
    (threshold, refine, search): (Option<u32>, bool, bool),
    pool: Option<&splot_parallel::WorkerPool>,
) {
    let info = refs[0].info();
    let (w, h) = (
        info.coded_luma_size().width(),
        info.coded_luma_size().height(),
    );
    let cols = w / 8;
    let urect = |i: usize| McBlockRect::from_luma_rect(i % cols * 8, i / cols * 8, 8, 8);
    let block = InterBlockParams::compound_average(
        ReferenceSamples::settled(&refs[0]),
        ReferenceSamples::settled(&refs[1]),
        urect(0),
        mvs[0][0],
        mvs[0][1],
        InterpolationFilter::EightTap,
        CompoundBlend::default(),
    )
    .with_optflow_distances(Some([1, -1]))
    .with_optflow_sad_threshold(threshold)
    .with_refinemv(refine)
    .with_refinemv_search(search)
    .into_compound()
    .unwrap();
    let mut ws =
        super::super::tests::workspace_for::<T>(info.bit_depth(), PixelFormat::Yuv420, w, h);
    let (sink, offset) = (CurrentFrameSurface::Frame(&mut ws), ByteOffset::new(0));
    let run = || {
        let mut units = TipUnits::default();
        crate::test_support::with_auto_backend!(b => refine_tip_units(b, &sink, &block, mvs, &mut units, (cols, 8), offset)).unwrap();
        units
    };
    let grid = pool.map_or_else(run, |p| p.install(run));
    let expected: Vec<MotionCell> = (0..mvs.len()).map(|i| {
        let mut unit = block;
        (unit.rect, unit.mv0, unit.mv1, unit.has_chroma) = (urect(i), mvs[i][0], mvs[i][1], false);
        let mut luma = LumaReference::pair(sink.info(), &unit, offset);
        crate::test_support::with_auto_backend!(b => {
            super::super::refinemv::tip_refinemv_optflow_motion_cell(b, &unit, (unit.rect, [unit.mv0, unit.mv1]), &mut super::super::TipSearchScratch::default(), &mut luma, &mut Default::default())
        }).unwrap().map_or_else(|| crate::test_support::with_auto_backend!(b => tip_unit_motion_cell(b, &sink, &unit, (unit.rect, [unit.mv0, unit.mv1]), &mut luma)), Ok).unwrap()
    }).collect();
    assert_eq!(grid.cells, expected);
    let fullpel = mvs
        .iter()
        .any(|&v| super::super::refinemv::fullpel_candidates(v));
    assert_eq!(
        grid.fullpel_runs,
        fullpel && fullpel_run_pairs(&grid.cells, cols)
    );
}

#[test]
fn tip_motion_grids_match_per_unit_cells() {
    fn check<T: ReconSample>(bd: BitDepth, mut s: u64) {
        let count = WIDTH / 8 * (HEIGHT / 8);
        let edges =
            |s: &mut u64, sz| noisy_ramps::<T>(bd, sz, 9, |x| x % 64 < 8 || x % 64 >= 56, s);
        let repeated = |n: usize, s: &mut u64| {
            let mut comp =
                || (lcg(s) % 21) as i32 * 8 - 80 + i32::from(lcg(s).is_multiple_of(6)) * 3;
            let pal: Vec<[MotionVector; 2]> = (0..4)
                .map(|_| {
                    let a = mv(comp(), comp());
                    [a, mv(-a.row, -a.col)]
                })
                .collect();
            (0..n)
                .map(|_| pal[(lcg(s) % 4) as usize])
                .collect::<Vec<_>>()
        };
        check_tip_grid(
            &edges(&mut s, (WIDTH, HEIGHT)),
            &vec![[mv(0, 0); 2]; count],
            (Some(6), true, true),
            None,
        );
        let pool = splot_parallel::WorkerPool::new(splot_parallel::ThreadCount::Fixed(
            2.try_into().unwrap(),
        ))
        .unwrap();
        let large = edges(&mut s, (256, 256));
        check_tip_grid(
            &large,
            &vec![[mv(0, 0); 2]; 1024],
            (Some(6), true, true),
            Some(&pool),
        );
        let mvs = repeated(1024, &mut s);
        check_tip_grid(&large, &mvs, (Some(6), true, false), Some(&pool));
        for iter in 0..16 {
            let refs = noisy_ramps::<T>(
                bd,
                (WIDTH, HEIGHT),
                [0, 1, 3, 9][iter % 4],
                |_| true,
                &mut s,
            );
            let mvs = repeated(count, &mut s);
            check_tip_grid(
                &refs,
                &mvs,
                (
                    [None, Some(6), Some(40)][iter % 3],
                    iter % 4 != 3,
                    iter % 2 == 0,
                ),
                None,
            );
        }
    }
    check::<u8>(BitDepth::Eight, 5);
    check::<u16>(BitDepth::Ten, 9);
}

#[test]
fn tip_units_past_the_storage_edge_store_their_visible_samples() {
    fn check<T: ReconSample + Send>(bd: BitDepth, format: PixelFormat) {
        let (w, h, max) = (64, 48, usize::from(bd.max_sample()));
        let mk_frame = |(width, height): (usize, usize), seed: usize| {
            let plane = |sx: u8, sy: u8, salt: usize| -> Vec<T> {
                let pw = width.div_ceil(1 << sx);
                (0..pw * height.div_ceil(1 << sy))
                    .map(|i| {
                        T::try_from_u16(
                            (((i % pw) * seed
                                + (i / pw) * (seed + salt) * 3
                                + (i % pw) * (i / pw) % 7)
                                % (max + 1)) as u16,
                        )
                        .unwrap()
                    })
                    .collect()
            };
            let (sx, sy) = (format.subsampling_x(), format.subsampling_y());
            frame_for(
                bd,
                format,
                width,
                height,
                plane(0, 0, 1),
                plane(sx, sy, 2),
                plane(sx, sy, 5),
            )
        };
        for ((unit, optflow), ((x, y, bw, bh), [row, col])) in
            [(8, Some([1, -1])), (8, None), (16, None)]
                .into_iter()
                .flat_map(|m| {
                    [
                        ((16, h - 12, 32, 16), [-160, 0]),
                        ((w - 12, 8, 16, 32), [0, -160]),
                        ((16, h - 12, 32, 48), [-160, 0]),
                        ((w - 12, 8, 48, 16), [0, -160]),
                    ]
                    .map(|c| (m, c))
                })
        {
            let (rect, cols) = (McBlockRect::from_luma_rect(x, y, bw, bh), bw / unit);
            let cands: Vec<[MotionVector; 2]> = (0..(cols * (bh / unit)) as i32)
                .map(|i| [mv(row + 3 * i, col - 5), mv(row - 2 * i, col + 7)])
                .collect();
            let planes = [(w, h), (w + 48, h + 48)].map(|sz| {
                let refs = [13, 29].map(|s| mk_frame(sz, s));
                let block = InterBlockParams::compound_average(ReferenceSamples::settled(&refs[0]), ReferenceSamples::settled(&refs[1]), rect, cands[0][0], cands[0][1], InterpolationFilter::EightTapSharp, CompoundBlend::default())
                    .with_optflow_distances(optflow).with_optflow_sad_threshold(optflow.map(|_| 6)).with_refinemv(true).into_compound().unwrap();
                let mut ws = super::super::tests::workspace_for::<T>(bd, format, sz.0, sz.1);
                let mut sink = CurrentFrameSurface::Frame(&mut ws);
                let (mut units, mut mvs, grid, off) = (TipUnits::default(), cands.clone(), (cols, unit), ByteOffset::new(0));
                crate::test_support::with_auto_backend!(b => refine_tip_units(b, &sink, &block, &mvs, &mut units, grid, off)).unwrap();
                crate::test_support::with_auto_backend!(b => predict_tip_units(b, &mut sink, &block, &mut mvs, &mut units, grid, off)).unwrap();
                super::super::mc_planes(format).map(|(p, sx, sy)| {
                    let (st, s) = (ws.plane(p).unwrap().stride_samples(), ws.samples(p).unwrap());
                    let (pw, ph) = (w.div_ceil(1 << sx), h.div_ceil(1 << sy));
                    (0..ph).flat_map(|r| s[r * st..r * st + pw].iter().map(|v| v.to_u16())).collect::<Vec<_>>()
                })
            });
            assert_eq!(planes[0], planes[1]);
        }
    }
    for format in [
        PixelFormat::Yuv420,
        PixelFormat::Yuv422,
        PixelFormat::Yuv444,
    ] {
        check::<u8>(BitDepth::Eight, format);
        check::<u16>(BitDepth::Ten, format);
    }
}
