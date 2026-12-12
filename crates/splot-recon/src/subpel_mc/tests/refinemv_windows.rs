// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! One-call refine-MV search windows against general prediction and scalar search.

use super::*;
use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint, selected_case};
use std::hint::black_box;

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

pub(super) fn scalar_search<T: Copy + Into<u16>>(
    windows: [&[T]; 2],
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
                        .into()
                        .abs_diff(
                            windows[1][((2 - dy) as usize + r) * w + (2 - dx) as usize + c].into(),
                        ),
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
        let candidate = sad(dx, dy);
        if candidate < best_sad {
            (best, best_sad) = ((dx, dy), candidate);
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
    let backend = crate::test_backend();
    let views = planes.map(|p| PlaneSlice::from_strided(p, stride, w, h).unwrap());
    let size = [params[0].w, params[0].h];
    let expected: [Vec<u16>; 2] = [0, 1].map(|i| {
        let mut win = vec![0u16; size[0] * size[1]];
        subpel_predict_block_strided_into_with(backend, &views[i], &params[i], &mut win, size[0])
            .unwrap();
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
            refinemv_search_windows_with(
                backend,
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
        refinemv_window::predict_window(backend, view, &plan, size, &mut win);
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
    let backend = crate::test_backend();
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
                    refinemv_search_windows_with(
                        backend,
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
            refinemv_search_windows_with(
                backend,
                [&bv, &bv],
                [&params, &case],
                true,
                BitDepth::Eight,
                bwins.each_mut()
            ),
            None
        );
        assert_eq!(
            refinemv_search_windows_with(
                backend,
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
        refinemv_search_windows_with(
            backend,
            [&bv, &partial],
            [&params, &low],
            true,
            BitDepth::Eight,
            bwins.each_mut()
        ),
        None
    );
    assert_eq!(
        refinemv_search_windows_with(
            backend,
            [&wv, &wv],
            [&params, &params],
            true,
            BitDepth::Ten,
            bwins.each_mut()
        ),
        None
    );
    assert_eq!(
        refinemv_search_windows_with(
            backend,
            [&bv, &bv],
            [&params, &params],
            true,
            BitDepth::Ten,
            bwins.each_mut()
        ),
        None
    );
    assert!(
        refinemv_search_windows_with(
            backend,
            [&bv, &bv],
            [&params, &params],
            true,
            BitDepth::Eight,
            bwins.each_mut()
        )
        .is_some()
    );
}

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_refinemv_bytes() {
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let backend = resolved.backend();
    let selection = (policy.as_str(), resolved.name());
    let isa = backend.kind().as_str();
    splot_core::with_simd!(backend, simd => {
        byte_cases(selection, ("generic", &format!("generic.{isa}"), KernelSource::generic(isa)), simd,
            search_window::generic::window, search_window::generic::search);
    });
    #[cfg(target_arch = "aarch64")]
    if let Some(t) = backend.neon_token() {
        byte_cases(
            selection,
            ("neon", "neon", KernelSource::NativeSimd("neon")),
            t,
            search_window::neon::window,
            search_window::neon::search,
        );
    }
    #[cfg(target_arch = "x86_64")]
    if let Some(t) = backend.avx2_token() {
        byte_cases(
            selection,
            ("avx2", "avx2", KernelSource::NativeSimd("avx2")),
            t,
            search_window::avx2::window,
            search_window::avx2::search,
        );
    }
}

const STRIDE: usize = 40;
const GUARD: u16 = 165;
type Variant<'a> = (&'a str, &'a str, KernelSource<'a>);

fn byte_cases<T: Copy>(
    (policy, resolved): (&str, &str),
    (variant, body, source): Variant<'_>,
    token: T,
    window: impl Fn(T, &[u8], [usize; 2], [usize; 2], [u8; 2], &mut [u8]),
    search: impl Fn(T, [&[u8]; 2], [usize; 2], bool) -> (i32, i32),
) {
    let words = plane(3, [STRIDE; 3], 255);
    let bytes: Vec<_> = words.iter().map(|&s| s as u8).collect();
    for size @ [w, h] in [[16, 16], [16, 24], [24, 16], [24, 24]] {
        let workload = format!("refinemv/8/window-{w}x{h}");
        let descriptor = format!(
            r#"{{"version":1,"parity":true,"bit_depth":8,"shape":[{w},{h}],"source_shape":[40,40],"stride":{STRIDE},"origin":[6,3],"phase":[3,9],"seed":3,"guard":{GUARD},"pixels_per_call":{}}}"#,
            w * (h - 1)
        );
        let implementation = format!("refinemv.byte.window.{body}");
        let fixture = Fixture {
            workload_id: &workload,
            descriptor: &descriptor,
            input_fingerprint: fingerprint(bytes.iter().copied()),
            requested_policy: policy,
            resolved_backend: resolved,
            implementation: &implementation,
            source,
            production_dispatch: false,
        };
        let p = window_params(size, [5, 2], [3, 9], [STRIDE; 2], BitDepth::Eight);
        check_window(&fixture, variant, &words, &p, |out| {
            let at = [3 * STRIDE + 6, STRIDE];
            let (src, at, size, phases) = black_box((bytes.as_slice(), at, size, [3, 9]));
            window(token, src, at, size, phases, out);
        });
        let windows = [3, 11].map(|seed| {
            plane(seed, [w, h, w], 255)
                .into_iter()
                .map(|s| s as u8)
                .collect::<Vec<_>>()
        });
        for (case, second, allow) in [("neighbors", 1, false), ("center", 0, true)] {
            let pair = [windows[0].as_slice(), windows[second].as_slice()];
            let workload = format!("refinemv/8/prepared-{case}-{w}x{h}");
            let implementation = format!("refinemv.byte.search.{body}");
            let descriptor = format!(
                r#"{{"version":1,"parity":true,"bit_depth":8,"shape":[{w},{h}],"stride":{w},"input":"prepared-byte-windows","row_step":2,"allow_center":{allow}}}"#
            );
            let fixture = Fixture {
                workload_id: &workload,
                descriptor: &descriptor,
                implementation: &implementation,
                input_fingerprint: fingerprint(pair.into_iter().flatten().copied()),
                ..fixture
            };
            checked_case(
                &format!("{workload}/{variant}"),
                &fixture,
                &mut (),
                |()| {
                    let (inputs, geometry, allow) = black_box((pair, [w, h - 4], allow));
                    search(token, inputs, geometry, allow)
                },
                |(), offset| assert_eq!(offset, scalar_search(pair, size, allow, 0).0),
            );
        }
    }
}

fn check_window<T: ReconSample>(
    fixture: &Fixture<'_>,
    variant: &str,
    words: &[u16],
    p: &SubpelPredictParams,
    mut run: impl FnMut(&mut [T]),
) {
    let label = format!("{}/{variant}", fixture.workload_id);
    if !selected_case(&label) {
        return;
    }
    let area = p.w * p.h;
    let written = area - p.w;
    let mut output = vec![T::try_from_u16(GUARD).unwrap(); area + 2];
    let reference = std::env::var_os("SPLOT_KERNEL_VERIFY")
        .is_some()
        .then(|| reference_subpel(words, STRIDE, STRIDE, p));
    if let Some(reference) = &reference {
        for (sample, &value) in output[1..=written].iter_mut().zip(reference) {
            *sample = T::try_from_u16(value ^ 1).unwrap();
        }
    }
    checked_case(
        &label,
        fixture,
        output.as_mut_slice(),
        |out| run(&mut out[1..=area]),
        |out, ()| {
            let reference = reference.unwrap();
            assert_eq!(out[0].to_u16(), GUARD);
            for (i, sample) in out[1..=written].iter().enumerate() {
                assert_eq!(sample.to_u16(), reference[i], "sample {i}");
            }
            assert!(out[written + 1..].iter().all(|s| s.to_u16() == GUARD));
        },
    );
}

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_refinemv_planned_windows() {
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let backend = resolved.backend();
    let selection = (policy.as_str(), resolved.name());
    let isa = backend.kind().as_str();
    let body = format!("generic.{isa}");
    splot_core::with_simd!(backend, simd => {
        let variant = ("generic", body.as_str(), KernelSource::generic(isa));
        planned_cases::<u8, _>(selection, variant, simd, refinemv_window::generic::window);
        let source = if cfg!(target_arch = "aarch64") { KernelSource::Composite } else { variant.2 };
        planned_cases::<u16, _>(selection, ("generic", &body, source), simd, refinemv_window::generic::window);
    });
    #[cfg(target_arch = "x86_64")]
    if let Some(t) = backend.avx2_token() {
        let variant = ("avx2", "avx2", KernelSource::NativeSimd("avx2"));
        planned_cases(selection, variant, t, refinemv_window::avx2::window_u8);
        planned_cases(selection, variant, t, refinemv_window::avx2::window_u16);
    }
}

fn planned_cases<P: ReconSample, T: Copy>(
    (policy, resolved): (&str, &str),
    (variant, body, source): Variant<'_>,
    token: T,
    window: impl Fn(T, &[P], &refinemv_window::Plan, [usize; 2], &mut [P]),
) {
    let byte = P::MAX_VALUE == 255;
    let (depth, lanes) = if byte {
        (BitDepth::Eight, 16)
    } else {
        (BitDepth::Ten, 8)
    };
    let bits = depth.bits();
    let words = plane(3, [STRIDE; 3], depth.max_sample());
    let pixels: Vec<_> = words.iter().map(|&s| P::try_from_u16(s).unwrap()).collect();
    let view = PlaneSlice::from_contiguous(&pixels, STRIDE, STRIDE).unwrap();
    let implementation = format!("refinemv.{}.planned-window.{body}", P::TYPE_NAME);
    for size @ [w, h] in [[16, 16], [16, 24], [24, 16], [24, 24]] {
        let p = window_params(size, [-5, 2], [3, 9], [STRIDE; 2], depth);
        let plan = refinemv_window::plan(&view, &p, lanes).unwrap();
        let input = fingerprint(
            pixels
                .iter()
                .flat_map(|s| s.to_u16().to_le_bytes().into_iter().take(size_of::<P>()))
                .chain(plan.rows.into_iter().flat_map(i32::to_le_bytes))
                .chain(plan.stride.to_le_bytes())
                .chain(plan.loads.into_iter().flatten().flat_map(i32::to_le_bytes))
                .chain(
                    plan.taps
                        .into_iter()
                        .flatten()
                        .flatten()
                        .map(|tap| tap as u8),
                )
                .chain(plan.phases),
        );
        let workload = format!("refinemv/{bits}/planned-window-{w}x{h}");
        let descriptor = format!(
            r#"{{"version":1,"parity":true,"bit_depth":{bits},"shape":[{w},{h}],"source_shape":[40,40],"stride":{STRIDE},"start":[-5,2],"phase":[3,9],"clip":[{},{},{},{}],"seed":3,"guard":{GUARD},"pixels_per_call":{}}}"#,
            p.first_x,
            p.first_y,
            p.last_x,
            p.last_y,
            w * (h - 1)
        );
        let fixture = Fixture {
            workload_id: &workload,
            descriptor: &descriptor,
            input_fingerprint: input,
            requested_policy: policy,
            resolved_backend: resolved,
            implementation: &implementation,
            source,
            production_dispatch: false,
        };
        check_window(&fixture, variant, &words, &p, |out| {
            let (src, plan, size) = black_box((pixels.as_slice(), &plan, size));
            window(token, src, plan, size, out);
        });
    }
}
