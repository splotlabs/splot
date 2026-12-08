// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! One-call refine-MV search windows against general prediction and scalar search.

use super::*;

fn plane(seed: u32, [w, h, stride]: [usize; 3], max: u16) -> Vec<u16> {
    let mut state = seed.wrapping_mul(2_654_435_761) | 1;
    (0..(h - 1) * stride + w)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 16) as u16 & max
        })
        .collect()
}

fn window_params(
    [w, h]: [usize; 2],
    [x0, y0]: [i32; 2],
    [hp, vp]: [i32; 2],
    [pw, ph]: [usize; 2],
    bd: BitDepth,
) -> SubpelPredictParams {
    let cl = |v: i32, sz: usize| v.clamp(0, sz as i32 - 1);
    SubpelPredictParams {
        start_x: (x0 << 10) + (hp << 6) + 32,
        start_y: (y0 << 10) + (vp << 6) + 32,
        first_x: cl(x0 + 1, pw),
        last_x: cl(x0 + w as i32 - 1, pw),
        first_y: cl(y0 + 1, ph),
        last_y: cl(y0 + h as i32 - 1, ph),
        bit_depth: bd,
        ..full_pel_params(InterpolationFilter::Bilinear, w, h, 0, 0, 1, 1)
    }
}

fn scalar_search(
    windows: [&[u16]; 2],
    [w, h]: [usize; 2],
    allow_center: bool,
    shift: u32,
) -> ((i32, i32), bool) {
    let sad = |dx: i32, dy: i32| -> u32 {
        let tot: u32 = (0..h - 4)
            .step_by(2)
            .flat_map(|r| (0..w - 4).map(move |c| (r, c)))
            .map(|(r, c)| {
                u32::from(
                    windows[0][((2 + dy) as usize + r) * w + (2 + dx) as usize + c]
                        .abs_diff(windows[1][((2 - dy) as usize + r) * w + (2 - dx) as usize + c]),
                )
            })
            .sum();
        tot >> shift
    };
    let (mut best, mut best_sad) = ((0, 0), u32::MAX);
    if allow_center {
        let center = sad(0, 0);
        best_sad = center - (center >> 3);
        if best_sad < (2 * (w - 4) * (h - 4)) as u32 {
            return (best, true);
        }
    }
    for &(dy, dx) in &REFINEMV_NEIGHBORS {
        if sad(dx, dy) < best_sad {
            (best, best_sad) = ((dx, dy), sad(dx, dy));
        }
    }
    (best, false)
}

fn check<T: ReconSample, P: ReconSample + Into<u16>>(
    planes: [&[T]; 2],
    [w, h, stride]: [usize; 3],
    params: [SubpelPredictParams; 2],
    bd: BitDepth,
) {
    let views = planes.map(|p| PlaneSlice::from_strided(p, stride, w, h).unwrap());
    let size = [params[0].w, params[0].h];
    let expected: [Vec<u16>; 2] = [0, 1].map(|i| {
        let mut win = vec![0u16; size[0] * size[1]];
        subpel_predict_block_strided_into(&views[i], &params[i], &mut win, size[0]).unwrap();
        win.truncate(size[0] * (size[1] - 1));
        win
    });
    let (shift, pair) = (
        u32::from(bd.bits() - 8),
        [&expected[0][..], &expected[1][..]],
    );
    for allow_center in [false, true] {
        let (want_off, centre_hit) = scalar_search(pair, size, allow_center, shift);
        let centre = allow_center && P::u16_slice(&[]).is_some() && centre_hit;
        let inside = |at: usize| {
            !centre
                || (2..size[1] - 2).contains(&(at / size[0]))
                    && (2..size[0] - 2).contains(&(at % size[0]))
        };
        let mut windows = [[P::default(); REFINEMV_SEARCH_AREA]; 2];
        assert_eq!(
            refinemv_search_windows(
                [&views[0], &views[1]],
                [&params[0], &params[1]],
                allow_center,
                bd,
                windows.each_mut()
            ),
            Some(want_off)
        );
        for (win, exp) in windows.iter().zip(&expected) {
            assert!(
                win[..exp.len()]
                    .iter()
                    .map(|&s| s.into())
                    .zip(exp)
                    .enumerate()
                    .all(|(i, (a, &b))| !inside(i) || a == b)
            );
        }
    }
    let lanes = if T::u8_slice(&[]).is_some() { 16 } else { 8 };
    for (view, (params, exp)) in views.iter().zip(params.iter().zip(&expected)) {
        let plan = refinemv_window::plan(view, params, lanes).unwrap();
        let mut win = [P::default(); REFINEMV_SEARCH_AREA];
        refinemv_window::predict_window(crate::test_backend(), view, &plan, size, &mut win);
        assert!(
            win[..exp.len()]
                .iter()
                .map(|&s| s.into())
                .eq(exp.iter().copied())
        );
        baseline_simd!(simd => refinemv_window::generic::window(simd, view.samples(), &plan, size, &mut win));
        assert!(
            win[..exp.len()]
                .iter()
                .map(|&s| s.into())
                .eq(exp.iter().copied())
        );
    }
}

#[test]
fn search_windows_match_the_general_prediction_and_search() {
    let geom = [37, 29, 48];
    let phases: Vec<[i32; 2]> = (0..16)
        .map(|h| [h, (h * 7 + 3) % 16])
        .chain((0..16).map(|v| [(v * 5 + 1) % 16, v]))
        .collect();
    for (bits, max) in [(BitDepth::Eight, 255), (BitDepth::Ten, 1023)] {
        let planes = [plane(3, geom, max), plane(11, geom, max)];
        let bytes = planes
            .each_ref()
            .map(|p| p.iter().map(|&s| s as u8).collect::<Vec<_>>());
        for size in [[16, 16], [16, 24], [24, 16], [24, 24]] {
            let ends = |sz: usize, ext: usize| {
                let far = ext as i32 - sz as i32;
                [
                    -40,
                    -(sz as i32),
                    -5,
                    -1,
                    0,
                    3,
                    far - 2,
                    far,
                    far + 2,
                    far + 6,
                    ext as i32 + 9,
                ]
            };
            for (k, x0) in ends(size[0], 37).into_iter().enumerate() {
                for (m, y0) in ends(size[1], 29).into_iter().enumerate() {
                    let ph = phases[(k * 11 + m * 3) % phases.len()];
                    let at = [[x0, y0], [x0 + (k as i32 % 3) - 1, y0 - (m as i32 % 3) + 1]];
                    let params = [0, 1].map(|i| {
                        window_params(
                            size,
                            at[i],
                            if i == 0 { ph } else { [ph[1], ph[0]] },
                            [37, 29],
                            bits,
                        )
                    });
                    if bits == BitDepth::Eight {
                        check::<u8, u8>([&bytes[0], &bytes[1]], geom, params, bits);
                        check::<u8, u16>([&bytes[0], &bytes[1]], geom, params, bits);
                    }
                    check::<u16, u16>([&planes[0], &planes[1]], geom, params, bits);
                }
            }
            for &ph in &phases {
                let params =
                    [ph, [ph[1], ph[0]]].map(|p| window_params(size, [5, 2], p, [37, 29], bits));
                if bits == BitDepth::Eight {
                    check::<u8, u8>([&bytes[0], &bytes[1]], geom, params, bits);
                }
                check::<u16, u16>([&planes[0], &planes[1]], geom, params, bits);
            }
        }
    }
}

#[test]
fn search_windows_ties_extremes_and_contract_rejections() {
    let geom = [40, 40, 40];
    for (bits, max) in [(BitDepth::Eight, 255u16), (BitDepth::Ten, 1023)] {
        let (flat, full, zero, noise) = (
            vec![max / 3; 1600],
            vec![max; 1600],
            vec![0; 1600],
            plane(5, geom, max),
        );
        for (size, at) in [[16, 16], [16, 24], [24, 16], [24, 24]]
            .into_iter()
            .flat_map(|s| [[6, 7], [-5, 30]].map(|a| (s, a)))
        {
            let params = [window_params(size, at, [3, 9], [40, 40], bits); 2];
            for (a, b) in [
                (&flat, &flat),
                (&full, &zero),
                (&noise, &noise),
                (&zero, &noise),
            ] {
                check::<u16, u16>([a, b], geom, params, bits);
                if bits == BitDepth::Eight {
                    let bs = [a, b].map(|p| p.iter().map(|&s| s as u8).collect::<Vec<_>>());
                    check::<u8, u8>([&bs[0], &bs[1]], geom, params, bits);
                }
            }
            let views = [&flat, &flat].map(|p| PlaneSlice::from_strided(p, 40, 40, 40).unwrap());
            for (allow_center, offset) in [(true, (0, 0)), (false, (-2, -2))] {
                let mut wins = [[0u16; REFINEMV_SEARCH_AREA]; 2];
                assert_eq!(
                    refinemv_search_windows(
                        [&views[0], &views[1]],
                        [&params[0], &params[1]],
                        allow_center,
                        bits,
                        wins.each_mut()
                    ),
                    Some(offset)
                );
            }
        }
    }
    let words = plane(7, geom, 1023);
    let bytes: Vec<u8> = words.iter().map(|&s| s as u8).collect();
    let (bv, wv) = (
        PlaneSlice::from_strided(&bytes, 40, 40, 40).unwrap(),
        PlaneSlice::from_strided(&words, 40, 40, 40).unwrap(),
    );
    let partial = PlaneSlice::from_published_strided(&bytes, 40, 40, 40, 30).unwrap();
    let params = window_params([24, 24], [6, 7], [3, 9], [40, 40], BitDepth::Eight);
    let (mut bwins, mut wwins) = (
        [[0u8; REFINEMV_SEARCH_AREA]; 2],
        [[0u16; REFINEMV_SEARCH_AREA]; 2],
    );
    for case in [
        SubpelPredictParams {
            step_x: 1100,
            ..params
        },
        SubpelPredictParams { w: 12, ..params },
        SubpelPredictParams { h: 20, ..params },
        SubpelPredictParams {
            interp: InterpolationFilter::EightTap,
            ..params
        },
        SubpelPredictParams {
            last_x: 40,
            ..window_params([24, 24], [20, 7], [3, 9], [40, 40], BitDepth::Eight)
        },
        SubpelPredictParams {
            first_x: -1,
            ..params
        },
        SubpelPredictParams {
            first_y: params.last_y + 1,
            ..params
        },
    ] {
        assert_eq!(
            refinemv_search_windows(
                [&bv, &bv],
                [&params, &case],
                true,
                BitDepth::Eight,
                bwins.each_mut()
            ),
            None
        );
        assert_eq!(
            refinemv_search_windows(
                [&wv, &wv],
                [&case, &params],
                true,
                BitDepth::Ten,
                wwins.each_mut()
            ),
            None
        );
    }
    let low = window_params([24, 24], [6, 10], [3, 9], [40, 40], BitDepth::Eight);
    assert_eq!(
        refinemv_search_windows(
            [&bv, &partial],
            [&params, &low],
            true,
            BitDepth::Eight,
            bwins.each_mut()
        ),
        None
    );
    assert_eq!(
        refinemv_search_windows(
            [&wv, &wv],
            [&params, &params],
            true,
            BitDepth::Ten,
            bwins.each_mut()
        ),
        None
    );
    assert_eq!(
        refinemv_search_windows(
            [&bv, &bv],
            [&params, &params],
            true,
            BitDepth::Ten,
            bwins.each_mut()
        ),
        None
    );
    assert!(
        refinemv_search_windows(
            [&bv, &bv],
            [&params, &params],
            true,
            BitDepth::Eight,
            bwins.each_mut()
        )
        .is_some()
    );
}
