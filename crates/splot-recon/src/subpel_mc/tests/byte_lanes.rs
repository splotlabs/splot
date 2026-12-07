// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The byte-lane eight-bit kernels against the § 7.13.3.18 oracle.

use super::*;

fn blend_sample(a: i32, b: i32, depth: BitDepth, weight: i16) -> u16 {
    super::super::block::blend(a, b, i32::from(weight), i32::from(depth.max_sample())) as u16
}

#[test]
fn byte_and_word_search_windows_and_sads_match_scalar() {
    let (ref_w, ref_h) = (72usize, 64usize);
    let texture: Vec<u8> = (0..ref_w * ref_h)
        .map(|i| ((i * 73 + i / ref_w * 29 + (i * i) % 7) % 256) as u8)
        .collect();
    let view = PlaneSlice::from_contiguous(&texture, ref_w, ref_h).unwrap();
    for (w, h) in [(16, 16), (16, 24), (24, 16), (24, 24)] {
        for (x0, y0) in [(-1i32, -1i32), (5, 9), (ref_w as i32 - w as i32, 30)] {
            for phase in 0..256 {
                let params = SubpelPredictParams {
                    start_x: (x0 << 10) + ((phase % 16) << 6),
                    start_y: (y0 << 10) + ((phase / 16) << 6),
                    first_x: x0 + 1,
                    last_x: x0 + w as i32 - 1,
                    first_y: y0 + 1,
                    last_y: y0 + h as i32 - 1,
                    ..full_pel_params(InterpolationFilter::Bilinear, w, h, 0, 0, 1, 1)
                };
                let (mut expected, mut actual, mut generic) =
                    (vec![0u16; w * h], vec![0u8; w * h], vec![0u8; w * h]);
                subpel_predict_block_strided_into(&view, &params, &mut expected, w).unwrap();
                assert!(search_window::subpel_predict_bilinear_search_window_u8(
                    crate::test_backend(),
                    &view,
                    &params,
                    &mut actual
                ));
                let at = [(y0 + 1) as usize * ref_w + (x0 + 1) as usize, ref_w];
                baseline_simd!(simd => search_window::generic::window(simd, &texture, at, [w, h], [phase as u8 % 16, phase as u8 / 16], &mut generic));
                assert_eq!(generic, actual);
                assert!(
                    actual[..w * (h - 1)]
                        .iter()
                        .map(|&s| u16::from(s))
                        .eq(expected[..w * (h - 1)].iter().copied())
                );
            }
        }
    }
    let best_scalar =
        |sad: &dyn Fn(i32, i32) -> u32, sad_w: usize, sad_h: usize, allow_center: bool| {
            let center = sad(0, 0);
            let (mut best, mut best_sad) = (
                (0, 0),
                if allow_center {
                    center - (center >> 3)
                } else {
                    u32::MAX
                },
            );
            if !allow_center || best_sad >= (2 * sad_w * sad_h) as u32 {
                for &(dy, dx) in &REFINEMV_NEIGHBORS {
                    if sad(dy, dx) < best_sad {
                        (best, best_sad) = ((dx, dy), sad(dy, dx));
                    }
                }
            }
            best
        };
    for seed in 0..15usize {
        let noise = |i: usize, salt: usize| ((i * 37 + i / 5 + seed * salt) % 256) as u8;
        let extreme = |p: usize| {
            (0..576)
                .map(move |i| u8::MAX * u8::from(i % p == 0))
                .collect()
        };
        let windows: [Vec<u8>; 2] = match seed {
            12 => [vec![u8::MAX; 576], vec![0; 576]],
            13 => [extreme(2), extreme(3)],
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
        for (sad_w, sad_h) in [(12, 12), (12, 20), (20, 12), (20, 20)] {
            let stride = sad_w + 4;
            let sad = |dy: i32, dx: i32| -> u32 {
                (0..sad_h)
                    .step_by(2)
                    .flat_map(|r| (0..sad_w).map(move |c| (r, c)))
                    .map(|(r, c)| {
                        u32::from(
                            windows[0][((2 + dy) as usize + r) * stride + (2 + dx) as usize + c]
                                .abs_diff(
                                    windows[1]
                                        [((2 - dy) as usize + r) * stride + (2 - dx) as usize + c],
                                ),
                        )
                    })
                    .sum()
            };
            let pair = [&windows[0][..], &windows[1][..]];
            for allow_center in [false, true] {
                let best = best_scalar(&sad, sad_w, sad_h, allow_center);
                assert_eq!(
                    refinemv_window::search_bytes(
                        crate::test_backend(),
                        pair,
                        [stride, sad_h],
                        allow_center
                    ),
                    best
                );
                assert_eq!(
                    baseline_simd!(simd => search_window::generic::search(simd, pair, [stride, sad_h], allow_center)),
                    best
                );
            }
        }
    }
    for (depth, max) in [(BitDepth::Eight, 255u16), (BitDepth::Ten, 1023)] {
        for seed in 0..8usize {
            let noise =
                |i: usize, salt: usize| ((i * 37 + i / 5 + seed * salt) % 4096) as u16 & max;
            let windows: [Vec<u16>; 2] = match seed {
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
            for (sad_w, sad_h) in [(12, 12), (12, 20), (20, 12), (20, 20)] {
                let (stride, shift) = (sad_w + 4, u32::from(depth.bits() - 8));
                let sad = |dy: i32, dx: i32| -> u32 {
                    let tot: u32 = (0..sad_h)
                        .step_by(2)
                        .flat_map(|r| (0..sad_w).map(move |c| (r, c)))
                        .map(|(r, c)| {
                            u32::from(
                                windows[0]
                                    [((2 + dy) as usize + r) * stride + (2 + dx) as usize + c]
                                    .abs_diff(
                                        windows[1][((2 - dy) as usize + r) * stride
                                            + (2 - dx) as usize
                                            + c],
                                    ),
                            )
                        })
                        .sum();
                    tot >> shift
                };
                let pair = [&windows[0][..stride * (sad_h + 4)], &windows[1][..]];
                for allow_center in [false, true] {
                    assert_eq!(
                        refinemv_window::search_words(
                            crate::test_backend(),
                            pair,
                            [stride, sad_h],
                            allow_center,
                            shift
                        ),
                        best_scalar(&sad, sad_w, sad_h, allow_center)
                    );
                }
            }
        }
    }
    for [w, h] in [[12, 12], [12, 20], [20, 12], [20, 20]] {
        for corners in [[[0, 0], [3, 7]], [[ref_w - w, ref_h - h], [9, 1]]] {
            let scalar: u32 = (0..h)
                .step_by(2)
                .flat_map(|r| (0..w).map(move |c| (r, c)))
                .map(|(r, c)| {
                    u32::from(
                        texture[(corners[0][1] + r) * ref_w + corners[0][0] + c]
                            .abs_diff(texture[(corners[1][1] + r) * ref_w + corners[1][0] + c]),
                    )
                })
                .sum();
            assert_eq!(
                refinemv_area_sad_u8_with(crate::test_backend(), [&view; 2], corners, [w, h]),
                Some(scalar)
            );
        }
    }
}

#[test]
fn byte_bilinear_blocks_match_the_general_path() {
    let (ref_w, ref_h) = (72usize, 60usize);
    let texture: Vec<u8> = (0..ref_w * ref_h)
        .map(|i| ((i * 7919 + i / ref_w * 104_729) % 256) as u8)
        .collect();
    let view = PlaneSlice::from_contiguous(&texture, ref_w, ref_h).unwrap();
    let params = |x0: i32, y0: i32, phase: i32, [w, h]: [usize; 2]| SubpelPredictParams {
        start_x: (x0 << 10) + ((phase % 16) << 6),
        start_y: (y0 << 10) + ((phase / 16) << 6),
        first_x: x0 - 3,
        first_y: y0 - 3,
        last_x: x0 + w as i32 + 3,
        last_y: y0 + h as i32 + 3,
        ..full_pel_params(InterpolationFilter::Bilinear, w, h, 0, 0, 1, 1)
    };
    for size in [[8, 8], [16, 8], [8, 16], [32, 16], [24, 6]] {
        let stride = size[0] + 8;
        for (x0, y0) in [(0, 0), (9, 4), (ref_w as i32 - 1 - size[0] as i32, 26)] {
            for phase in (0..256).step_by(7) {
                let p = params(x0, y0, phase, size);
                let (mut expected, mut actual) = (
                    vec![0x5a5au16; stride * size[1]],
                    vec![0x5a5au16; stride * size[1]],
                );
                subpel_predict_block_strided_into(&view, &p, &mut expected, stride).unwrap();
                assert!(subpel_predict_bilinear_u8_with(
                    crate::test_backend(),
                    &view,
                    &p,
                    &mut actual,
                    stride
                ));
                assert_eq!(actual, expected);
            }
        }
    }
    let mut output = [0; 64];
    let clamped = SubpelPredictParams {
        last_x: 39,
        ..params(32, 4, 7, [8, 8])
    };
    assert!(!subpel_predict_bilinear_u8_with(
        crate::test_backend(),
        &view,
        &clamped,
        &mut output,
        8
    ));
}

#[test]
fn block_entries_match_the_plane_entries() {
    fn check<T: ReconSample>(bit_depth: BitDepth) {
        let (fw, fh, max) = (40usize, 32usize, u32::from(bit_depth.max_sample()));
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
            bit_depth,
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
            for (phase, offset) in [(0, 0), (37, 0), (133, -5), (90, 7), (255, -12)] {
                let put = |p: usize, r: usize| {
                    let (sub, ph) = (u32::from(p != 0), phase + 5 * r as i32);
                    UnscaledPut {
                        rect: crate::PlaneRect::new(x >> sub, y >> sub, w >> sub, h >> sub)
                            .unwrap(),
                        start: [
                            (((x >> sub) as i32 + offset) << 10) + ((ph % 16) << 6),
                            (((y >> sub) as i32 - offset) << 10) + ((ph / 16 % 16) << 6),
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
                            crate::test_backend(),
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
                            crate::test_backend(),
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
                                bit_depth,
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
                                subpel_predict_block_compound_average_fast_validated_strided_into(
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
                            subpel_predict_block_strided_into(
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
    check::<u8>(BitDepth::Eight);
    check::<u16>(BitDepth::Ten);
}

#[test]
fn compound_cell_programs_and_placements_match_compound_entry() {
    let (ref_w, ref_h) = (40usize, 32usize);
    let bytes: Vec<u8> = (0..ref_w * ref_h)
        .map(|i| ((i * 73 + i / ref_w * 29) % 256) as u8)
        .collect();
    let view = PlaneSlice::from_contiguous(&bytes, ref_w, ref_h).unwrap();
    let short = PlaneSlice::from_published_strided(&bytes, ref_w, ref_w, ref_h, 20).unwrap();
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
            let stride = 6 * size;
            let (mut program, mut placed) = (CompoundCells::default(), Vec::new());
            for cell in 0..19 {
                let mut pl = || -> CellPlacement {
                    let [x, y, fx, fy] = [next(48) - 4, next(40) - 4, next(40) - 2, next(32) - 2];
                    (
                        [(x << 10) + (next(16) << 6), (y << 10) + (next(16) << 6)],
                        [fx, fy, fx + next(30) - 3, fy + next(30) - 3],
                    )
                };
                let (pls, pos) = ([pl(), pl()], [(cell / 6) * size, (cell % 6) * size]);
                assert!(program.push(pos, pls));
                placed.push((pos, pls));
            }
            let (mut want, mut got, mut expected) = (
                vec![0u8; 4 * size * stride],
                vec![0u8; 4 * size * stride],
                0u64,
            );
            for (i, ([r, c], pls)) in placed.iter().enumerate() {
                if subpel_compound_cell(
                    [&view, &short],
                    interp,
                    size,
                    *pls,
                    (11, BitDepth::Eight),
                    &mut want[r * stride + c..],
                    stride,
                ) {
                    expected |= 1 << i;
                }
            }
            let written = subpel_compound_cells(
                [Some((&[view, short], &mut got[..], stride)), None],
                interp,
                size,
                &mut program,
                (11, BitDepth::Eight),
            );
            assert_eq!(written[0], [expected, 0, 0, 0]);
            assert!(expected.count_ones() > 4 && expected.count_ones() < 19);
            assert_eq!(got, want);
        }
    }
    let mut full = CompoundCells::default();
    while full.push([0, 0], [([0; 2], [0; 4]); 2]) {}
    assert_eq!(full.len(), 256);
    let interp = InterpolationFilter::EightTapSharp;
    let pl = ([8 << 10, 8 << 10], [0, 0, 39, 31]);
    let mut out = vec![0u8; 256];
    assert!(!subpel_compound_cell(
        [&view, &view],
        interp,
        16,
        [pl; 2],
        (8, BitDepth::Eight),
        &mut out,
        16
    ));
    assert!(!subpel_compound_cell(
        [&view, &view],
        interp,
        8,
        [pl; 2],
        (8, BitDepth::Eight),
        &mut out[..60],
        8
    ));
}

#[test]
fn full_sample_cells_and_extrapolated_weights_match_oracle() {
    let (ref_w, ref_h, interp) = (24usize, 20usize, InterpolationFilter::EightTapSharp);
    let textures: [Vec<u8>; 2] = [
        (0..ref_w * ref_h)
            .map(|i| ((i * 17 + 3) % 256) as u8)
            .collect(),
        (0..ref_w * ref_h)
            .map(|i| {
                if (i + i / ref_w) % 3 == 0 {
                    255
                } else {
                    (i % 7) as u8
                }
            })
            .collect(),
    ];
    let views = textures
        .each_ref()
        .map(|b| PlaneSlice::from_contiguous(b, ref_w, ref_h).unwrap());
    let check_u8 = |got: &[u8], want: &[u16], w: usize, h: usize| {
        let stride = w + 3;
        for r in 0..h {
            assert!(
                got[r * stride..][..w]
                    .iter()
                    .copied()
                    .eq(want[r * w..][..w].iter().map(|&v| v as u8))
            );
            assert!(got[r * stride + w..][..3].iter().all(|&v| v == u8::MAX));
        }
    };
    for (w, h) in [(4, 4), (8, 8), (16, 8), (24, 2), (8, 16), (4, 8)] {
        let last = [(ref_w - w) as i32, (ref_h - h) as i32];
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
            let preds = [0, 1]
                .map(|r| subpel_predict_block_compound_intermediate(&views[r], &ps[r]).unwrap());
            for weight in [-4i16, 0, 8, 11, 16, 20] {
                let want =
                    blend_compound_average_weighted(&preds[0], &preds[1], BitDepth::Eight, weight)
                        .unwrap();
                let (stride, mut got) = (w + 3, vec![u8::MAX; (w + 3) * h]);
                if w == h && (0..=16).contains(&weight) {
                    assert!(subpel_compound_cell(
                        [&views[0], &views[1]],
                        interp,
                        w,
                        pls,
                        (weight, BitDepth::Eight),
                        &mut got,
                        stride
                    ));
                } else {
                    subpel_predict_block_compound_average_fast_validated_strided_into_with(
                        crate::test_backend(),
                        &views[0],
                        &ps[0],
                        &views[1],
                        &ps[1],
                        weight,
                        &mut got,
                        stride,
                    )
                    .unwrap();
                }
                check_u8(&got, &want, w, h);
            }
        }
    }
    let tex10: Vec<u16> = (0..ref_w * ref_h)
        .map(|i| {
            if i % 5 == 0 {
                1023
            } else {
                ((i * 73) % 1024) as u16
            }
        })
        .collect();
    let v10 = PlaneSlice::from_contiguous(&tex10, ref_w, ref_h).unwrap();
    for size in [4usize, 8] {
        let starts = [[3, 5], [ref_w - size, ref_h - size]];
        let pls: [CellPlacement; 2] =
            starts.map(|[x, y]| ([(x as i32) << 10, (y as i32) << 10], [0, 0, 23, 19]));
        for weight in [20i16, -4] {
            let stride = size + 3;
            let want: Vec<u16> = (0..stride * size)
                .map(|at| {
                    let (r, c) = (at / stride, at % stride);
                    if c >= size {
                        0
                    } else {
                        let [a, b] =
                            starts.map(|[x, y]| i32::from(tex10[(y + r) * ref_w + x + c]) << 4);
                        blend_sample(a, b, BitDepth::Ten, weight)
                    }
                })
                .collect();
            let (mut got, mut pgot, mut prog) = (
                vec![0u16; stride * size],
                vec![0u16; stride * size],
                CompoundCells::default(),
            );
            assert!(subpel_compound_cell(
                [&v10; 2],
                InterpolationFilter::EightTap,
                size,
                pls,
                (weight, BitDepth::Ten),
                &mut got,
                stride
            ));
            assert!(prog.push([0, 0], pls));
            assert_eq!(
                subpel_compound_cells(
                    [Some((&[v10, v10], &mut pgot[..], stride)), None],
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
    let (step, stride) = (12usize, 11usize);
    for (depth, max) in [(BitDepth::Eight, 255u16), (BitDepth::Ten, 1023)] {
        let mk = |seed: usize| {
            (0..step * 10)
                .map(|i| match (i * 7 + seed) % 5 {
                    0 => 0,
                    1 => max,
                    _ => ((i * 37 + seed * 101) % (usize::from(max) + 1)) as u16,
                })
                .collect::<Vec<_>>()
        };
        let t = [mk(1), mk(4)];
        let b = t
            .each_ref()
            .map(|x| x.iter().map(|&v| v as u8).collect::<Vec<_>>());
        for size in [4usize, 8] {
            let origins = [step + 1, 2 * step];
            for weight in [-5, -1, 0, 8, 16, 17, 40] {
                let (mut got, mut narrow) = (
                    vec![0xabcd_u16; stride * size],
                    vec![0xa5_u8; stride * size],
                );
                let stored = super::super::cell::fullpel_u16(
                    crate::test_backend(),
                    [(&t[0][..], step), (&t[1][..], step)],
                    origins,
                    size,
                    (weight, max),
                    &mut got,
                    stride,
                );
                let narrow_stored = depth == BitDepth::Eight
                    && super::super::cell::fullpel_u8(
                        crate::test_backend(),
                        [(&b[0][..], step), (&b[1][..], step)],
                        origins,
                        size,
                        weight,
                        &mut narrow,
                        stride,
                    );
                let valid = (0..=16).contains(&weight);
                assert_eq!(
                    (stored, narrow_stored),
                    (valid, valid && depth == BitDepth::Eight)
                );
                for (at, &v) in got.iter().enumerate() {
                    let (r, c) = (at / stride, at % stride);
                    let want = if valid && c < size {
                        let [x, y] =
                            [0, 1].map(|k| i32::from(t[k][origins[k] + r * step + c]) << 4);
                        blend_sample(x, y, depth, weight as i16)
                    } else {
                        0xabcd
                    };
                    assert_eq!(v, want);
                    if depth == BitDepth::Eight {
                        assert_eq!(
                            narrow[at],
                            if valid && c < size { want as u8 } else { 0xa5 }
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn byte_lanes_match_the_portable_kernels() {
    #[cfg(target_arch = "aarch64")]
    {
        let dot = std::arch::is_aarch64_feature_detected!("dotprod");
        let i8mm = dot && std::arch::is_aarch64_feature_detected!("i8mm");
        for families in [0, 1, 2] {
            if families == 0 || (families == 1 && dot) || i8mm {
                eight_bit::neon::dot::FAMILIES.with(|cap| cap.set(families));
                check_byte_lanes();
            }
        }
        eight_bit::neon::dot::FAMILIES.with(|cap| cap.set(2));
    }
    #[cfg(not(target_arch = "aarch64"))]
    check_byte_lanes();
}

fn check_byte_lanes() {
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
                let taps = |phase: usize| block::TAPS[filter][phase].as_ref();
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
                        if !neon || !eight_bit::predict(crate::test_backend(), &block, sink) {
                            assert!(!neon || !fits);
                            portable::predict(crate::test_backend(), &block, sink, stage);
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
                    eight_bit::put(crate::test_backend(), &block, &mut direct[0], out_s);
                    assert_eq!(direct[0], put[0]);
                    let [a, b] = &mut direct;
                    eight_bit::put_pair(
                        crate::test_backend(),
                        [&block, &block],
                        [(&mut a[..], out_s), (&mut b[..], out_s)],
                    );
                    assert_eq!(direct, [put[0].clone(), put[0].clone()]);
                    let pred0: Vec<i32> =
                        (0..w * h).map(|i| (i as i32 * 397) % 8200 - 1100).collect();
                    let pred0_n: Vec<i16> = pred0.iter().map(|&v| v as i16).collect();
                    let other = block::Block {
                        horizontal: taps(yp),
                        vertical: taps(xp),
                        origin: block.origin + stride + 1,
                        ..block
                    };
                    if !fits || !eight_bit::fits(&other) {
                        continue;
                    }
                    for forward in [8, 0, 5, 16] {
                        let mut avg = [vec![9u8; out_s * h], vec![9u8; out_s * h]];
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
                        assert_eq!(avg[0], avg[1]);
                        let mut avgn = vec![9u8; out_s * h];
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
                        assert_eq!(avg[0], avgn);
                        let (mut fused, mut first, mut other_stage) = (
                            [vec![3u8; out_s * h], vec![3u8; out_s * h]],
                            vec![0i16; w * h],
                            vec![0i16; 4096],
                        );
                        portable::predict(
                            crate::test_backend(),
                            &block,
                            &mut block::Sink::PrepNarrow {
                                output: &mut first,
                                stride: w,
                            },
                            &mut stage,
                        );
                        portable::predict(
                            crate::test_backend(),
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
                            crate::test_backend(),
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

#[test]
fn register_compound_cells_match_the_oracle_at_both_depths() {
    fn check<T: ReconSample + PartialEq + core::fmt::Debug>(depth: BitDepth, widths: &[usize]) {
        let (ref_w, ref_h, max) = (48usize, 40usize, depth.max_sample());
        let mut seed = if depth == BitDepth::Eight {
            99u32
        } else {
            5u32
        };
        let mut next = |range: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (seed >> 8) % range
        };
        let textures = [
            (0..ref_w * ref_h)
                .map(|_| next(u32::from(max) + 1) as u16)
                .collect::<Vec<_>>(),
            (0..ref_w * ref_h)
                .map(|i| max * u16::from((i % ref_w + i / ref_w) % 2 == 0))
                .collect(),
            (0..ref_w * ref_h)
                .map(|i| max * u16::from((i % ref_w / 2) % 2 == 0))
                .collect(),
            vec![0; ref_w * ref_h],
            vec![max; ref_w * ref_h],
        ];
        for (texture, &w) in textures
            .iter()
            .flat_map(|t| widths.iter().map(move |w| (t, w)))
        {
            let samples: Vec<T> = texture[..w * ref_h]
                .iter()
                .map(|&s| T::try_from_u16(s).unwrap())
                .collect();
            let view = PlaneSlice::from_contiguous(&samples, w, ref_h).unwrap();
            for interp in [
                InterpolationFilter::EightTap,
                InterpolationFilter::EightTapSmooth,
                InterpolationFilter::EightTapSharp,
                InterpolationFilter::Bilinear,
            ] {
                for size in [4usize, 8] {
                    for forward in [8i16, 3, 16] {
                        let stride = 16 * size;
                        let mut program = CompoundCells::default();
                        let (mut want, mut got) = (
                            vec![T::default(); 16 * size * stride],
                            vec![T::default(); 16 * size * stride],
                        );
                        for phase in 0..256i32 {
                            let mut pl = |ph: i32| -> CellPlacement {
                                let (x, y) = (
                                    w as i32 / 2 - 4 + next(15) as i32 - 7,
                                    16 + next(15) as i32 - 7,
                                );
                                let bounds = if ph % 3 == 0 {
                                    [0, 0, w as i32 - 1, ref_h as i32 - 1]
                                } else {
                                    [x - 2, 12, x + size as i32 + 2, 15 + size as i32]
                                };
                                (
                                    [(x << 10) + ((ph % 16) << 6), (y << 10) + ((ph / 16) << 6)],
                                    bounds,
                                )
                            };
                            let pls = [pl(phase), pl((phase * 7 + 3) % 256)];
                            let [p0, p1] = pls.map(|([sx, sy], [fx, fy, lx, ly])| {
                                reference_subpel_compound(
                                    texture,
                                    w,
                                    ref_h,
                                    &SubpelPredictParams {
                                        start_x: sx,
                                        start_y: sy,
                                        first_x: fx,
                                        first_y: fy,
                                        last_x: lx,
                                        last_y: ly,
                                        bit_depth: depth,
                                        ..full_pel_params(
                                            interp,
                                            size,
                                            size,
                                            0,
                                            0,
                                            w as i32,
                                            ref_h as i32,
                                        )
                                    },
                                )
                            });
                            let [row, col] =
                                [(phase as usize / 16) * size, (phase as usize % 16) * size];
                            let at = row * stride + col;
                            for (i, (&a, &b)) in p0.iter().zip(&p1).enumerate() {
                                want[at + i / size * stride + i % size] =
                                    T::try_from_u16(blend_sample(a, b, depth, forward)).unwrap();
                            }
                            let mut placed = vec![T::default(); size * size];
                            assert!(subpel_compound_cell(
                                [&view, &view],
                                interp,
                                size,
                                pls,
                                (forward, depth),
                                &mut placed,
                                size
                            ));
                            for (i, &s) in placed.iter().enumerate() {
                                assert_eq!(s, want[at + i / size * stride + i % size]);
                            }
                            assert!(program.push([row, col], pls));
                            if program.len() == 256 {
                                assert_eq!(
                                    subpel_compound_cells(
                                        [Some((&[view, view], &mut got[..], stride)), None],
                                        interp,
                                        size,
                                        &mut program,
                                        (forward, depth)
                                    )[0],
                                    [u64::MAX; 4]
                                );
                                program.clear();
                            }
                        }
                        assert_eq!(got, want);
                    }
                }
            }
        }
    }
    check::<u8>(BitDepth::Eight, &[48]);
    check::<u16>(BitDepth::Ten, &[48, 12]);
}
