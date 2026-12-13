// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint, selected_case};
use std::hint::black_box;

fn blend_sample(a: i32, b: i32, depth: BitDepth, weight: i16) -> u16 {
    super::super::block::blend(a, b, i32::from(weight), i32::from(depth.max_sample())) as u16
}

#[test]
fn search_windows_sads_and_bilinear_u8_match_scalar() {
    let backend = crate::test_backend();
    let (rw, rh) = (72usize, 64usize);
    let tex: Vec<u8> = (0..rw * rh)
        .map(|i| ((i * 73 + i / rw * 29 + (i * i) % 7) % 256) as u8)
        .collect();
    let view = PlaneSlice::from_contiguous(&tex, rw, rh).unwrap();
    for (w, h) in [(16, 16), (16, 24), (24, 16), (24, 24)] {
        for (x0, y0) in [(-1i32, -1i32), (5, 9), (rw as i32 - w as i32, 30)] {
            for phase in 0..256 {
                let p = SubpelPredictParams {
                    start_x: (x0 << 10) + ((phase % 16) << 6),
                    start_y: (y0 << 10) + ((phase / 16) << 6),
                    first_x: x0 + 1,
                    last_x: x0 + w as i32 - 1,
                    first_y: y0 + 1,
                    last_y: y0 + h as i32 - 1,
                    ..full_pel_params(InterpolationFilter::Bilinear, w, h, 0, 0, 1, 1)
                };
                let (mut exp, mut act, mut generic) =
                    (vec![0u16; w * h], vec![0u8; w * h], vec![0u8; w * h]);
                subpel_predict_block_strided_into_with(backend, &view, &p, &mut exp, w).unwrap();
                assert!(search_window::subpel_predict_bilinear_search_window_u8(
                    backend, &view, &p, &mut act
                ));
                let at = [(y0 + 1) as usize * rw + (x0 + 1) as usize, rw];
                baseline_simd!(simd => search_window::generic::window(simd, &tex, at, [w, h], [phase as u8 % 16, phase as u8 / 16], &mut generic));
                assert_eq!(generic, act);
                assert!(
                    act[..w * (h - 1)]
                        .iter()
                        .map(|&s| u16::from(s))
                        .eq(exp[..w * (h - 1)].iter().copied())
                );
            }
        }
    }
    for seed in 0..15usize {
        let noise = |i: usize, salt: usize| ((i * 37 + i / 5 + seed * salt) % 256) as u8;
        let wins: [Vec<u8>; 2] = match seed {
            12 => [vec![u8::MAX; 576], vec![0; 576]],
            13 => [
                (0..576).map(|i| u8::MAX * u8::from(i % 2 == 0)).collect(),
                (0..576).map(|i| u8::MAX * u8::from(i % 3 == 0)).collect(),
            ],
            14 => [vec![0; 576], vec![0; 576]],
            _ => [
                (0..576).map(|i| noise(i, 11)).collect(),
                (0..576)
                    .map(|i| {
                        if seed % 3 == 0 {
                            noise(i, 11) / 2 + 3
                        } else {
                            noise(i * 91 + 13, 7)
                        }
                    })
                    .collect(),
            ],
        };
        for (sw, sh) in [(12, 12), (12, 20), (20, 12), (20, 20)] {
            let st = sw + 4;
            let pair = [&wins[0][..], &wins[1][..]];
            for allow in [false, true] {
                let best = super::refinemv_windows::scalar_search(pair, [st, sh + 4], allow, 0).0;
                assert_eq!(
                    refinemv_window::search_bytes(backend, pair, [st, sh], allow),
                    best
                );
                assert_eq!(
                    baseline_simd!(simd => search_window::generic::search(simd, pair, [st, sh], allow)),
                    best
                );
            }
        }
    }
    for (bd, max) in [(BitDepth::Eight, 255u16), (BitDepth::Ten, 1023)] {
        for seed in 0..8usize {
            let noise =
                |i: usize, salt: usize| ((i * 37 + i / 5 + seed * salt) % 4096) as u16 & max;
            let wins: [Vec<u16>; 2] = match seed {
                4 => [vec![max; 576], vec![0; 576]],
                5 => [vec![7; 576], vec![7; 576]],
                6 => [
                    (0..576)
                        .map(|i| if (64..80).contains(&i) { u16::MAX } else { 0 })
                        .collect(),
                    vec![0; 576],
                ],
                7 => [vec![6000; 576], vec![0; 576]],
                _ => [
                    (0..576).map(|i| noise(i, 11)).collect(),
                    (0..576).map(|i| noise(i * 91 + 13, 7 + seed)).collect(),
                ],
            };
            for (sw, sh) in [(12, 12), (12, 20), (20, 12), (20, 20)] {
                let (st, shift) = (sw + 4, u32::from(bd.bits() - 8));
                let pair = [&wins[0][..st * (sh + 4)], &wins[1][..]];
                for allow in [false, true] {
                    assert_eq!(
                        refinemv_window::search_words(backend, pair, [st, sh], allow, shift),
                        super::refinemv_windows::scalar_search(pair, [st, sh + 4], allow, shift).0
                    );
                }
            }
        }
    }
    for [w, h] in [[12, 12], [12, 20], [20, 12], [20, 20]] {
        for corners in [[[0, 0], [3, 7]], [[rw - w, rh - h], [9, 1]]] {
            let scalar: u32 = (0..h)
                .step_by(2)
                .flat_map(|r| (0..w).map(move |c| (r, c)))
                .map(|(r, c)| {
                    u32::from(
                        tex[(corners[0][1] + r) * rw + corners[0][0] + c]
                            .abs_diff(tex[(corners[1][1] + r) * rw + corners[1][0] + c]),
                    )
                })
                .sum();
            assert_eq!(
                refinemv_area_sad_u8_with(backend, [&view; 2], corners, [w, h]),
                Some(scalar)
            );
        }
    }
    let bp = |x0: i32, y0: i32, phase: i32, [w, h]: [usize; 2]| SubpelPredictParams {
        start_x: (x0 << 10) + ((phase % 16) << 6),
        start_y: (y0 << 10) + ((phase / 16) << 6),
        first_x: x0 - 3,
        first_y: y0 - 3,
        last_x: x0 + w as i32 + 3,
        last_y: y0 + h as i32 + 3,
        ..full_pel_params(InterpolationFilter::Bilinear, w, h, 0, 0, 1, 1)
    };
    for size in [[8, 8], [16, 8], [8, 16], [32, 16], [24, 6]] {
        let st = size[0] + 8;
        for (x0, y0) in [(0, 0), (9, 4), (rw as i32 - 1 - size[0] as i32, 26)] {
            for phase in (0..256).step_by(7) {
                let p = bp(x0, y0, phase, size);
                let (mut exp, mut act) =
                    (vec![0x5a5au16; st * size[1]], vec![0x5a5au16; st * size[1]]);
                subpel_predict_block_strided_into_with(backend, &view, &p, &mut exp, st).unwrap();
                assert!(subpel_predict_bilinear_u8_with(
                    backend, &view, &p, &mut act, st
                ));
                assert_eq!(act, exp);
            }
        }
    }
    assert!(!subpel_predict_bilinear_u8_with(
        backend,
        &view,
        &SubpelPredictParams {
            last_x: 39,
            ..bp(32, 4, 7, [8, 8])
        },
        &mut [0; 64],
        8
    ));
}

#[test]
fn block_entries_and_cells_match_oracle() {
    fn check_block<T: ReconSample>(bd: BitDepth) {
        let backend = crate::test_backend();
        let (fw, fh, max) = (40usize, 32usize, u32::from(bd.max_sample()));
        let sizes = [(fw, fh), (20, 16), (20, 16)];
        let refs: [[Vec<T>; 3]; 2] = [0, 1].map(|r| {
            core::array::from_fn(|p| {
                (0..sizes[p].0 * sizes[p].1)
                    .map(|i| {
                        T::try_from_u16(
                            ((i * 73 + i / sizes[p].0 * 29 + (3 * r + p) * 17) as u32 % (max + 1))
                                as u16,
                        )
                        .unwrap()
                    })
                    .collect()
            })
        });
        let views = refs.each_ref().map(|ps| {
            core::array::from_fn::<_, 3, _>(|p| {
                PlaneSlice::from_contiguous(&ps[p], sizes[p].0, sizes[p].1).unwrap()
            })
        });
        let info = crate::DecodedFrameInfo::new(
            crate::OutputIndex::new(0),
            bd,
            crate::PixelFormat::Yuv420,
            crate::PlaneSize::new(fw, fh).unwrap(),
            crate::PlaneRect::new(0, 0, fw, fh).unwrap(),
        )
        .unwrap();
        let interp = InterpolationFilter::EightTapSharp;
        for (x, y, w, h) in [
            (8, 8, 8, 8),
            (16, 8, 16, 8),
            (0, 0, 8, 16),
            (32, 24, 8, 8),
            (4, 12, 4, 4),
        ] {
            for (phase, off) in [(0, 0), (37, 0), (133, -5), (90, 7), (255, -12)] {
                let put = |p: usize, r: usize| {
                    let (sub, ph) = (u32::from(p != 0), phase + 5 * r as i32);
                    UnscaledPut {
                        rect: crate::PlaneRect::new(x >> sub, y >> sub, w >> sub, h >> sub)
                            .unwrap(),
                        start: [
                            (((x >> sub) as i32 + off) << 10) + ((ph % 16) << 6),
                            (((y >> sub) as i32 - off) << 10) + ((ph / 16 % 16) << 6),
                        ],
                        last: [sizes[p].0 as i32 - 1, sizes[p].1 as i32 - 1],
                    }
                };
                for compound in [false, true] {
                    let mut ws =
                        crate::CurrentFrameWorkspace::<T>::new(info, T::default()).unwrap();
                    let mut surface = crate::CurrentFrameSurface::Frame(&mut ws);
                    let written = if compound {
                        subpel_compound_block_with(
                            backend,
                            &mut surface,
                            interp,
                            6,
                            ([&views[0][0], &views[1][0]], [put(0, 0), put(0, 1)]),
                            Some((
                                [[&views[0][1], &views[1][1]], [&views[0][2], &views[1][2]]],
                                [put(1, 0), put(1, 1)],
                            )),
                        )
                    } else {
                        subpel_put_block_with(
                            backend,
                            &mut surface,
                            interp,
                            (&views[0][0], put(0, 0)),
                            Some(([&views[0][1], &views[0][2]], put(1, 0))),
                        )
                    };
                    assert_eq!(written, [true; 2]);
                    for (p, pid) in [crate::PlaneId::Y, crate::PlaneId::U, crate::PlaneId::V]
                        .into_iter()
                        .enumerate()
                    {
                        let rect = put(p, 0).rect;
                        let mk_p = |r| {
                            let u = put(p, r);
                            SubpelPredictParams {
                                start_x: u.start[0],
                                start_y: u.start[1],
                                bit_depth: bd,
                                ..full_pel_params(
                                    interp,
                                    rect.width(),
                                    rect.height(),
                                    0,
                                    0,
                                    u.last[0] + 1,
                                    u.last[1] + 1,
                                )
                            }
                        };
                        let mut want = vec![T::default(); rect.width() * rect.height()];
                        if compound {
                            assert!(
                                subpel_predict_block_compound_average_fast_validated_strided_into_with(
                                    backend,
                                    &views[0][p],
                                    &mk_p(0),
                                    &views[1][p],
                                    &mk_p(1),
                                    6,
                                    &mut want,
                                    rect.width()
                                )
                                .unwrap()
                            );
                        } else {
                            subpel_predict_block_strided_into_with(
                                backend,
                                &views[0][p],
                                &mk_p(0),
                                &mut want,
                                rect.width(),
                            )
                            .unwrap();
                        }
                        let plane = ws.plane(pid).unwrap();
                        for r in 0..rect.height() {
                            for c in 0..rect.width() {
                                assert_eq!(
                                    plane
                                        .reconstructed_sample(rect.x() + c, rect.y() + r)
                                        .unwrap()
                                        .to_u16(),
                                    want[r * rect.width() + c].to_u16()
                                );
                            }
                        }
                    }
                }
            }
        }
    }
    let backend = crate::test_backend();
    check_block::<u8>(BitDepth::Eight);
    check_block::<u16>(BitDepth::Ten);

    let (rw, rh) = (40usize, 32usize);
    let bytes: Vec<u8> = (0..rw * rh)
        .map(|i| ((i * 73 + i / rw * 29) % 256) as u8)
        .collect();
    let (view, short) = (
        PlaneSlice::from_contiguous(&bytes, rw, rh).unwrap(),
        PlaneSlice::from_published_strided(&bytes, rw, rw, rh, 20).unwrap(),
    );
    let mut seed = 7u32;
    let mut next = |range: i32| {
        seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        (seed >> 8) as i32 % range
    };
    for interp in [
        InterpolationFilter::EightTapSharp,
        InterpolationFilter::Bilinear,
    ] {
        for size in [4usize, 8] {
            let (st, mut prog, mut placed) = (6 * size, CompoundCells::default(), Vec::new());
            for cell in 0..19 {
                let mut pl = || -> CellPlacement {
                    let [x, y, fx, fy] = [next(48) - 4, next(40) - 4, next(40) - 2, next(32) - 2];
                    (
                        [(x << 10) + (next(16) << 6), (y << 10) + (next(16) << 6)],
                        [fx, fy, fx + next(30) - 3, fy + next(30) - 3],
                    )
                };
                let (pls, pos) = ([pl(), pl()], [(cell / 6) * size, (cell % 6) * size]);
                assert!(prog.push(pos, pls));
                placed.push((pos, pls));
            }
            let (mut want, mut got, mut exp) =
                (vec![0u8; 4 * size * st], vec![0u8; 4 * size * st], 0u64);
            for (i, ([r, c], pls)) in placed.iter().enumerate() {
                if subpel_compound_cell(
                    [&view, &short],
                    interp,
                    size,
                    *pls,
                    (11, BitDepth::Eight),
                    &mut want[r * st + c..],
                    st,
                ) {
                    exp |= 1 << i;
                }
            }
            assert_eq!(
                subpel_compound_cells_with(
                    backend,
                    [Some((&[view, short], &mut got[..], st)), None],
                    interp,
                    size,
                    &mut prog,
                    (11, BitDepth::Eight)
                )[0],
                [exp, 0, 0, 0]
            );
            assert!(exp.count_ones() > 4 && exp.count_ones() < 19);
            assert_eq!(got, want);
        }
    }
    let mut full = CompoundCells::default();
    while full.push([0, 0], [([0; 2], [0; 4]); 2]) {}
    assert_eq!(full.len(), 256);
    let pl = ([8 << 10, 8 << 10], [0, 0, 39, 31]);
    let mut out = vec![0u8; 256];
    assert!(!subpel_compound_cell(
        [&view; 2],
        InterpolationFilter::EightTapSharp,
        16,
        [pl; 2],
        (8, BitDepth::Eight),
        &mut out,
        16
    ));
    assert!(!subpel_compound_cell(
        [&view; 2],
        InterpolationFilter::EightTapSharp,
        8,
        [pl; 2],
        (8, BitDepth::Eight),
        &mut out[..60],
        8
    ));

    let (fw, fh, interp) = (24usize, 20usize, InterpolationFilter::EightTapSharp);
    let tex: [Vec<u8>; 2] = [
        (0..fw * fh).map(|i| ((i * 17 + 3) % 256) as u8).collect(),
        (0..fw * fh)
            .map(|i| {
                if (i + i / fw) % 3 == 0 {
                    255
                } else {
                    (i % 7) as u8
                }
            })
            .collect(),
    ];
    let vs = tex
        .each_ref()
        .map(|b| PlaneSlice::from_contiguous(b, fw, fh).unwrap());
    for (w, h) in [(4, 4), (8, 8), (16, 8), (24, 2), (8, 16), (4, 8)] {
        let last = [(fw - w) as i32, (fh - h) as i32];
        let origins: &[(i32, i32)] = if w == h {
            &[(3, 5), (0, 0), (last[0], last[1]), (last[0] - 1, 2)]
        } else {
            &[(3, 5)]
        };
        for &(x, y) in origins {
            let pls: [CellPlacement; 2] = [(x, y), (last[0] - x, last[1] - y)]
                .map(|(x, y)| ([x << 10, y << 10], [0, 0, 23, 19]));
            let ps = pls.map(|([sx, sy], _)| SubpelPredictParams {
                start_x: sx,
                start_y: sy,
                ..full_pel_params(interp, w, h, 0, 0, 24, 20)
            });
            let preds =
                [0, 1].map(|r| subpel_predict_block_compound_intermediate(&vs[r], &ps[r]).unwrap());
            for weight in [-4i16, 0, 8, 11, 16, 20] {
                let want =
                    blend_compound_average_weighted(&preds[0], &preds[1], BitDepth::Eight, weight)
                        .unwrap();
                let (st, mut got) = (w + 3, vec![u8::MAX; (w + 3) * h]);
                if w == h && (0..=16).contains(&weight) {
                    assert!(subpel_compound_cell(
                        [&vs[0], &vs[1]],
                        interp,
                        w,
                        pls,
                        (weight, BitDepth::Eight),
                        &mut got,
                        st
                    ));
                } else {
                    subpel_predict_block_compound_average_fast_validated_strided_into_with(
                        backend, &vs[0], &ps[0], &vs[1], &ps[1], weight, &mut got, st,
                    )
                    .unwrap();
                }
                for r in 0..h {
                    assert!(
                        got[r * st..][..w]
                            .iter()
                            .copied()
                            .eq(want[r * w..][..w].iter().map(|&v| v as u8))
                    );
                    assert!(got[r * st + w..][..3].iter().all(|&v| v == u8::MAX));
                }
            }
        }
    }
    let tex10: Vec<u16> = (0..fw * fh)
        .map(|i| {
            if i % 5 == 0 {
                1023
            } else {
                ((i * 73) % 1024) as u16
            }
        })
        .collect();
    let v10 = PlaneSlice::from_contiguous(&tex10, fw, fh).unwrap();
    for size in [4usize, 8] {
        let starts = [[3, 5], [fw - size, fh - size]];
        let pls: [CellPlacement; 2] =
            starts.map(|[x, y]| ([(x as i32) << 10, (y as i32) << 10], [0, 0, 23, 19]));
        for weight in [20i16, -4] {
            let st = size + 3;
            let want: Vec<u16> = (0..st * size)
                .map(|at| {
                    let (r, c) = (at / st, at % st);
                    if c >= size {
                        0
                    } else {
                        let [a, b] =
                            starts.map(|[x, y]| i32::from(tex10[(y + r) * fw + x + c]) << 4);
                        blend_sample(a, b, BitDepth::Ten, weight)
                    }
                })
                .collect();
            let (mut got, mut pgot, mut prog) = (
                vec![0u16; st * size],
                vec![0u16; st * size],
                CompoundCells::default(),
            );
            assert!(subpel_compound_cell(
                [&v10; 2],
                InterpolationFilter::EightTap,
                size,
                pls,
                (weight, BitDepth::Ten),
                &mut got,
                st
            ));
            assert!(prog.push([0, 0], pls));
            assert_eq!(
                subpel_compound_cells_with(
                    backend,
                    [Some((&[v10, v10], &mut pgot[..], st)), None],
                    InterpolationFilter::EightTap,
                    size,
                    &mut prog,
                    (weight, BitDepth::Ten)
                )[0][0],
                1
            );
            assert_eq!((got, pgot), (want.clone(), want));
        }
    }
    fullpel_cells(backend, None);
}

const CELL_SRC_STRIDE: usize = 12;
const CELL_SRC_ROWS: usize = 10;
const CELL_DST_STRIDE: usize = 11;
const CELL_ORIGINS: [usize; 2] = [CELL_SRC_STRIDE + 1, 2 * CELL_SRC_STRIDE];

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_fullpel_cells() {
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let backend = resolved.backend();
    let fixture = Fixture {
        workload_id: "",
        descriptor: "",
        input_fingerprint: 0,
        requested_policy: policy.as_str(),
        resolved_backend: resolved.name(),
        implementation: "",
        source: KernelSource::generic(backend.kind().as_str()),
        production_dispatch: false,
    };
    fullpel_cells(backend, Some(&fixture));
}

fn fullpel_cells(backend: SimdBackend, fixture: Option<&Fixture<'_>>) {
    let registration = fixture.map(|base| (base, backend.kind().as_str()));
    let weights: &[i16] = if fixture.is_some() {
        &[8, 11]
    } else {
        &[-5, -1, 0, 8, 11, 16, 17, 40]
    };
    for depth in [BitDepth::Eight, BitDepth::Ten] {
        let max = depth.max_sample();
        let words = [1, 4].map(|salt| {
            std::array::from_fn(|i| match (i * 7 + salt) % 5 {
                0 => 0,
                1 => max,
                _ => ((i * 37 + salt * 101) % (usize::from(max) + 1)) as u16,
            })
        });
        let bytes = words.map(|plane| plane.map(|sample| sample as u8));
        for size in [4, 8] {
            for &weight in weights {
                let case = (depth, size, weight);
                if depth == BitDepth::Eight {
                    check_fullpel_cell(case, &bytes, 0xa5, registration, |sources, dst| {
                        super::super::cell::fullpel_u8(
                            backend,
                            sources,
                            CELL_ORIGINS,
                            size,
                            i32::from(weight),
                            dst,
                            CELL_DST_STRIDE,
                        )
                    });
                }
                if depth == BitDepth::Ten || fixture.is_none() {
                    check_fullpel_cell(case, &words, 0xabcd, registration, |sources, dst| {
                        super::super::cell::fullpel_u16(
                            backend,
                            sources,
                            CELL_ORIGINS,
                            size,
                            (i32::from(weight), max),
                            dst,
                            CELL_DST_STRIDE,
                        )
                    });
                }
            }
        }
    }
}

fn check_fullpel_cell<T: Copy + Into<u16>>(
    (depth, size, weight): (BitDepth, usize, i16),
    input: &[[T; CELL_SRC_STRIDE * CELL_SRC_ROWS]; 2],
    guard: T,
    registration: Option<(&Fixture<'_>, &str)>,
    mut call: impl FnMut([(&[T], usize); 2], &mut [T]) -> bool,
) {
    let area = CELL_DST_STRIDE * size;
    let mut dst = vec![guard; area + 2];
    let sources = input.each_ref().map(|plane| (&plane[..], CELL_SRC_STRIDE));
    let mut run = |dst: &mut [T]| call(black_box(sources), &mut dst[1..]);
    let check = |dst: &[T], stored: bool| {
        let valid = (0..=16).contains(&weight);
        assert_eq!(stored, valid, "full-pel cell weight {weight}");
        assert_eq!(dst[0].into(), guard.into(), "leading guard");
        for (at, &sample) in dst[1..].iter().enumerate() {
            let (row, col) = (at / CELL_DST_STRIDE, at % CELL_DST_STRIDE);
            let expected = if valid && row < size && col < size {
                let [a, b] = [0, 1].map(|i| {
                    let sample = input[i][CELL_ORIGINS[i] + row * CELL_SRC_STRIDE + col].into();
                    i32::from(sample) << 4
                });
                blend_compound_average_weighted_sample(a, b, depth, weight)
            } else {
                guard.into()
            };
            assert_eq!(sample.into(), expected, "cell storage offset {}", at + 1);
        }
    };
    let Some((base, isa)) = registration else {
        let stored = run(&mut dst);
        check(&dst, stored);
        return;
    };
    let kind = if depth == BitDepth::Eight {
        "byte"
    } else {
        "word"
    };
    let mode = if weight == 8 { "equal" } else { "weighted" };
    let depth = depth.bits();
    let workload = format!("subpel/{depth}/{size}x{size}/{kind}-fullpel-cell/{mode}");
    let label = format!("{workload}/shared");
    if !selected_case(&label) {
        return;
    }
    let fixture = Fixture {
        workload_id: &workload,
        descriptor: &format!(
            r#"{{"version":1,"parity":true,"bit_depth":{depth},"shape":[{size},{size}],"source_shape":[{CELL_SRC_STRIDE},{CELL_SRC_ROWS}],"source_origins":{CELL_ORIGINS:?},"destination_stride":{CELL_DST_STRIDE},"destination_offset":1,"guard":{},"forward_weight":{weight},"pixels_per_call":{}}}"#,
            guard.into(),
            size * size,
        ),
        input_fingerprint: fingerprint(input.iter().flatten().flat_map(|&sample| {
            let bytes = sample.into().to_le_bytes();
            bytes.into_iter().take(std::mem::size_of::<T>())
        })),
        implementation: &format!("subpel.{kind}.fullpel-cell.{isa}"),
        ..*base
    };
    checked_case(&label, &fixture, &mut dst[..], run, check);
}

#[test]
fn byte_lanes_and_register_cells_match_oracles() {
    #[cfg(target_arch = "aarch64")]
    {
        let dot = std::arch::is_aarch64_feature_detected!("dotprod");
        let i8mm = dot && std::arch::is_aarch64_feature_detected!("i8mm");
        for families in [0, 1, 2] {
            if families == 0 || (families == 1 && dot) || i8mm {
                eight_bit::neon::dot::with_family_cap(families, check_byte_lanes);
            }
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    check_byte_lanes();
    check_reg::<u8>(BitDepth::Eight, &[48]);
    check_reg::<u16>(BitDepth::Ten, &[48, 12]);
}

fn check_reg<T: ReconSample + PartialEq + core::fmt::Debug>(bd: BitDepth, widths: &[usize]) {
    let (rw, rh, max) = (48usize, 40usize, bd.max_sample());
    let mut seed = if bd == BitDepth::Eight { 99u32 } else { 5u32 };
    let mut next = |range: u32| {
        seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        (seed >> 8) % range
    };
    let textures = [
        (0..rw * rh)
            .map(|_| next(u32::from(max) + 1) as u16)
            .collect::<Vec<_>>(),
        (0..rw * rh)
            .map(|i| max * u16::from((i % rw + i / rw) % 2 == 0))
            .collect(),
        (0..rw * rh)
            .map(|i| max * u16::from((i % rw / 2) % 2 == 0))
            .collect(),
        vec![0; rw * rh],
        vec![max; rw * rh],
    ];
    for (texture, &w) in textures
        .iter()
        .flat_map(|t| widths.iter().map(move |w| (t, w)))
    {
        let samples = |src: &[u16]| {
            src[..w * rh]
                .iter()
                .map(|&s| T::try_from_u16(s).unwrap())
                .collect::<Vec<_>>()
        };
        let first = samples(texture);
        let view = PlaneSlice::from_contiguous(&first, w, rh).unwrap();
        let other_sources = [&textures[0][..], &textures[1][..]];
        let second = other_sources.map(samples);
        let other = second
            .each_ref()
            .map(|src| PlaneSlice::from_contiguous(src, w, rh).unwrap());
        for interp in FILTERS {
            for size in [4usize, 8] {
                for forward in [8i16, 3, 16] {
                    let (st, mut prog) = (16 * size, CompoundCells::default());
                    let (mut want, mut got) = (
                        vec![T::default(); 16 * size * st],
                        vec![T::default(); 16 * size * st],
                    );
                    let mut other_want = vec![T::default(); st * (st + 1)];
                    for phase in 0..256i32 {
                        let mut pl = |ph: i32| -> CellPlacement {
                            let (x, y) = (
                                w as i32 / 2 - 4 + next(15) as i32 - 7,
                                16 + next(15) as i32 - 7,
                            );
                            let bounds = if ph % 3 == 0 {
                                [0, 0, w as i32 - 1, rh as i32 - 1]
                            } else {
                                [x - 2, 12, x + size as i32 + 2, 15 + size as i32]
                            };
                            (
                                [(x << 10) + ((ph % 16) << 6), (y << 10) + ((ph / 16) << 6)],
                                bounds,
                            )
                        };
                        let pls = [pl(phase), pl((phase * 7 + 3) % 256)];
                        let [row, col] =
                            [(phase as usize / 16) * size, (phase as usize % 16) * size];
                        let predict = |sources: [&[u16]; 2], target: &mut [T], stride: usize| {
                            let [p0, p1] = [0, 1].map(|i| {
                                let ([sx, sy], [fx, fy, lx, ly]) = pls[i];
                                reference_subpel_compound(
                                    sources[i],
                                    w,
                                    rh,
                                    &SubpelPredictParams {
                                        start_x: sx,
                                        start_y: sy,
                                        first_x: fx,
                                        first_y: fy,
                                        last_x: lx,
                                        last_y: ly,
                                        bit_depth: bd,
                                        ..full_pel_params(
                                            interp, size, size, 0, 0, w as i32, rh as i32,
                                        )
                                    },
                                )
                            });
                            let at = row * stride + col;
                            for (i, (&a, &b)) in p0.iter().zip(&p1).enumerate() {
                                target[at + i / size * stride + i % size] =
                                    T::try_from_u16(blend_sample(a, b, bd, forward)).unwrap();
                            }
                        };
                        predict([texture, texture], &mut want, st);
                        predict(other_sources, &mut other_want, st + 1);
                        let at = row * st + col;
                        let mut placed = vec![T::default(); size * size];
                        assert!(subpel_compound_cell(
                            [&view; 2],
                            interp,
                            size,
                            pls,
                            (forward, bd),
                            &mut placed,
                            size
                        ));
                        for (i, &s) in placed.iter().enumerate() {
                            assert_eq!(s, want[at + i / size * st + i % size]);
                        }
                        assert!(prog.push([row, col], pls));
                    }
                    assert_eq!(
                        subpel_compound_cells_with(
                            crate::test_backend(),
                            [Some((&[view, view], &mut got[..], st)), None],
                            interp,
                            size,
                            &mut prog,
                            (forward, bd)
                        )[0],
                        [u64::MAX; 4]
                    );
                    assert_eq!(got, want);
                    got.fill(T::default());
                    let mut paired = vec![T::default(); st * (st + 1)];
                    let written = subpel_compound_cells_with(
                        crate::test_backend(),
                        [
                            Some((&[view, view], &mut got, st)),
                            Some((&other, &mut paired, st + 1)),
                        ],
                        interp,
                        size,
                        &mut prog,
                        (forward, bd),
                    );
                    assert_eq!(written, [[u64::MAX; 4]; 2]);
                    assert_eq!(paired, other_want);
                    assert_eq!(got, want);
                }
            }
        }
    }
}

fn check_byte_lanes() {
    let backend = crate::test_backend();
    let (stride, rows) = (72usize, 44usize);
    let textures: [Vec<u8>; 4] = [
        (0..stride * rows)
            .map(|i| ((i * 7919 + i / stride * 104_729) % 256) as u8)
            .collect(),
        (0..stride * rows)
            .map(|i| if (i + i / stride) % 3 == 0 { 255 } else { 0 })
            .collect(),
        vec![u8::MAX; stride * rows],
        (0..stride * rows)
            .map(|i| if (i + i / stride) % 2 == 0 { 255 } else { 0 })
            .collect(),
    ];
    for source in &textures {
        for filter in 0..NUM_FILTER_TYPES {
            let phases = [[0, 0], [8, 8], [1, 15], [13, 4]]
                .into_iter()
                .chain((1..16).flat_map(|p| [[p, 0], [0, p], [p, p * 7 % 16]]));
            for (case, [xp, yp]) in phases.enumerate() {
                let taps = |ph: usize| block::TAPS[filter][ph].as_ref();
                for (w, h) in [
                    (4, 2),
                    (4, 4),
                    (4, 8),
                    (4, 16),
                    (8, 1),
                    (8, 2),
                    (8, 4),
                    (8, 8),
                    (8, 16),
                    (12, 2),
                    (12, 4),
                    (12, 8),
                    (14, 6),
                    (16, 4),
                    (16, 16),
                    (20, 8),
                    (24, 3),
                    (24, 4),
                    (32, 8),
                    (40, 2),
                    (48, 6),
                ] {
                    let block = block::Block {
                        source,
                        stride,
                        origin: 3 + case % 6 + (case % 6) * stride,
                        w,
                        h,
                        horizontal: taps(xp),
                        vertical: taps(yp),
                    };
                    let span = block.vertical.map_or(1, block::Taps::span);
                    let mut stage = vec![0i16; block::stage_len(h + span - 1, w, block.vertical)];
                    let fits = eight_bit::fits(&block);
                    let run = |sink: &mut block::Sink<'_>, stage: &mut [i16], neon: bool| {
                        if !neon || !eight_bit::predict(backend, &block, sink) {
                            assert!(!neon || !fits);
                            portable::predict(backend, &block, sink, stage);
                        }
                    };
                    let out_s = w + 5;
                    let (mut prep, mut narrow, mut put, mut wide) = (
                        [vec![0i32; out_s * h], vec![0i32; out_s * h]],
                        [vec![0i16; out_s * h], vec![0i16; out_s * h]],
                        [vec![7u8; out_s * h], vec![7u8; out_s * h]],
                        [vec![7u16; out_s * h], vec![7u16; out_s * h]],
                    );
                    for i in 0..2 {
                        let n = i == 1;
                        run(
                            &mut block::Sink::Prep {
                                output: &mut prep[i],
                                stride: out_s,
                            },
                            &mut stage,
                            n,
                        );
                        run(
                            &mut block::Sink::PrepNarrow {
                                output: &mut narrow[i],
                                stride: out_s,
                            },
                            &mut stage,
                            n,
                        );
                        run(
                            &mut block::Sink::Put {
                                output: &mut put[i],
                                stride: out_s,
                            },
                            &mut stage,
                            n,
                        );
                        run(
                            &mut block::Sink::PutWide {
                                output: &mut wide[i],
                                stride: out_s,
                                max: 255,
                            },
                            &mut stage,
                            n,
                        );
                    }
                    assert_eq!(
                        (&prep[0], &narrow[0], &put[0], &wide[0]),
                        (&prep[1], &narrow[1], &put[1], &wide[1])
                    );
                    let mut direct = [vec![7u8; out_s * h], vec![7u8; out_s * h]];
                    eight_bit::put(backend, &block, &mut direct[0], out_s);
                    assert_eq!(direct[0], put[0]);
                    let [a, b] = &mut direct;
                    eight_bit::put_pair(
                        backend,
                        [&block, &block],
                        [(&mut a[..], out_s), (&mut b[..], out_s)],
                    );
                    assert_eq!(direct, [put[0].clone(), put[0].clone()]);
                    let other = block::Block {
                        horizontal: taps(yp),
                        vertical: taps(xp),
                        origin: block.origin + stride + 1,
                        ..block
                    };
                    if !fits || !eight_bit::fits(&other) {
                        continue;
                    }
                    let pred0: Vec<i32> =
                        (0..w * h).map(|i| (i as i32 * 397) % 8200 - 1100).collect();
                    let pred0_n: Vec<i16> = pred0.iter().map(|&v| v as i16).collect();
                    for forward in [8, 0, 5, 16] {
                        let (mut avg, mut avgn) = (
                            [vec![9u8; out_s * h], vec![9u8; out_s * h]],
                            vec![9u8; out_s * h],
                        );
                        for i in 0..2 {
                            run(
                                &mut block::Sink::Average {
                                    pred0: &pred0,
                                    forward,
                                    output: &mut avg[i],
                                    stride: out_s,
                                },
                                &mut stage,
                                i == 1,
                            );
                        }
                        run(
                            &mut block::Sink::AverageNarrow {
                                pred0: &pred0_n,
                                forward,
                                output: &mut avgn,
                                stride: out_s,
                            },
                            &mut stage,
                            true,
                        );
                        assert_eq!((&avg[0], &avg[0]), (&avg[1], &avgn));
                        let (mut fused, mut first, mut other_stage) = (
                            [vec![3u8; out_s * h], vec![3u8; out_s * h]],
                            vec![0i16; w * h],
                            vec![0i16; 4096],
                        );
                        portable::predict(
                            backend,
                            &block,
                            &mut block::Sink::PrepNarrow {
                                output: &mut first,
                                stride: w,
                            },
                            &mut stage,
                        );
                        portable::predict(
                            backend,
                            &other,
                            &mut block::Sink::AverageNarrow {
                                pred0: &first,
                                forward,
                                output: &mut fused[0],
                                stride: out_s,
                            },
                            &mut other_stage,
                        );
                        eight_bit::compound(
                            backend,
                            [&block, &other],
                            forward,
                            &mut fused[1],
                            out_s,
                        );
                        assert_eq!(fused[0], fused[1]);
                    }
                }
            }
        }
    }
}
