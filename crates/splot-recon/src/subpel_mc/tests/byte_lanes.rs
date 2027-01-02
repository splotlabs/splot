// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint, selected_case};
use std::hint::black_box;
use subpel_predict_block_strided_into_with as put_strided;

const CELL_SRC_STRIDE: usize = 12;
const CELL_SRC_ROWS: usize = 10;
const CELL_DST_STRIDE: usize = 11;
const CELL_ORIGINS: [usize; 2] = [CELL_SRC_STRIDE + 1, 2 * CELL_SRC_STRIDE];

fn pat_u8(len: usize, width: usize, kind: usize) -> Vec<u8> {
    pat_u16(len, width, u8::MAX as u16, kind)
        .into_iter()
        .map(|v| v as u8)
        .collect()
}

fn check_area_sad(planes: [&[u8]; 2], stride: usize, offset: usize, size: [usize; 2]) {
    use search_window::generic::area_sad_u16 as words;
    let areas = [(planes[0], stride), (&planes[1][offset..], stride)];
    let diff = |i: usize| u32::from(planes[0][i].abs_diff(planes[1][i + offset]));
    let row = |y| (y * stride..y * stride + size[0]).map(diff).sum::<u32>();
    let sad: u32 = (0..size[1]).step_by(2).map(row).sum();
    let got = refinemv_area_sad_with(crate::test_backend(), areas, size);
    let portable = baseline_simd!(s => search_window::generic::area_sad(s, areas.map(|(p, _)| p), [stride; 2], size));
    assert_eq!((got, portable), (Some(sad), sad), "{size:?}");
    for scale in [4u16, 257] {
        let [a, b] =
            areas.map(|(p, _)| p.iter().map(|&x| u16::from(x) * scale).collect::<Vec<_>>());
        let wide = [&a[..], &b[..]];
        let expected = Some(sad * u32::from(scale));
        let portable = baseline_simd!(s => match size {
            [12, h] => words::<_, 16>(s, wide, [stride; 2], h),
            [_, h] => words::<_, 20>(s, wide, [stride; 2], h),
        });
        assert_eq!(portable, expected);
        if scale == 4 {
            let areas = wide.map(|s| (s, stride));
            for be in crate::wide_kernels::test_support::host_backends() {
                assert_eq!(refinemv_area_sad_with(be, areas, size), expected);
            }
        }
    }
}

#[test]
fn area_sad_matches_scalar_and_rejects_missing_samples() {
    const LEN: usize = 24 * 22;
    let (be, mut seed) = (crate::test_backend(), 0x00a2_2429);
    let mut random = || std::array::from_fn::<_, LEN, _>(|_| crate::lcg_next(&mut seed) as u8);
    let (a, b) = (random(), random());
    let edges = pat_u8(LEN, 24, 2);
    for size in [[12, 12], [20, 12], [12, 20], [20, 20]] {
        check_area_sad([&a, &b], 24, 27, size);
        check_area_sad([&edges; 2], 24, 1, size);
        check_area_sad([&[0; LEN], &[255; LEN]], 24, 0, size);
        let end = (size[1] - 2) * 24 + size[0].max(16);
        let sad = |end| refinemv_area_sad_with(be, [(&a[..end], 24), (&b, 24)], size);
        assert!(sad(end).is_some() && sad(end - 1).is_none());
        let min_end = (size[1] - 2) * size[0] + size[0].max(16);
        let min_sad = |n| refinemv_area_sad_with(be, [(&a[..n], size[0]), (&b, size[0])], size);
        assert!(min_sad(min_end).is_some() && min_sad(min_end - 1).is_none());
        for bad in [0, size[0] - 1, usize::MAX] {
            for pair in [[(&a[..], bad), (&b[..], 24)], [(&a[..], 24), (&b[..], bad)]] {
                assert_eq!(refinemv_area_sad_with(be, pair, size), None);
            }
        }
    }
    let (a16, b16) = ([0u16; LEN], [0u16; LEN]);
    for size in [[12, 12], [20, 12]] {
        let areas = [(&a16[..], size[0]), (&b16[..], size[0])];
        assert_eq!(refinemv_area_sad_with(be, areas, size), Some(0));
        for bad in [0, size[0] - 1, usize::MAX] {
            for pair in [
                [(&a16[..], bad), (&b16[..], 24)],
                [(&a16[..], 24), (&b16[..], bad)],
            ] {
                assert_eq!(refinemv_area_sad_with(be, pair, size), None);
            }
        }
    }
    for size in [[16, 12], [12, 6], [20, 22]] {
        let areas = [(&a[..], 24), (&b[..], 24)];
        assert_eq!(refinemv_area_sad_with(be, areas, size), None);
    }
}

#[test]
fn search_windows_sads_and_bilinear_u8_match_scalar() {
    host_backends().for_each(|be| {
        check_bilinear_areas::<u8>(be, BitDepth::Eight, None);
        check_bilinear_areas::<u16>(be, BitDepth::Ten, None);
    });
    let (be, rw, rh) = (crate::test_backend(), 72usize, 64usize);
    let bp = |px: i32, py: i32, ph: i32, [bw, bh]: [usize; 2], pad: i32| SubpelPredictParams {
        start_x: (px << 10) + ((ph % 16) << 6),
        start_y: (py << 10) + ((ph / 16) << 6),
        first_x: px + 1 - pad,
        last_x: px + bw as i32 - 1 + pad,
        first_y: py + 1 - pad,
        last_y: py + bh as i32 - 1 + pad,
        ..full_pel_params(InterpolationFilter::Bilinear, bw, bh, 0, 0, 1, 1)
    };
    for pat in 0..4 {
        let tex = pat_u8(rw * rh, rw, pat);
        let view = PlaneSlice::from_contiguous(&tex, rw, rh).unwrap();
        let wins = [pat_u8(576, 24, pat), pat_u8(576, 24, (pat + 1) % 4)];
        let pair = [&wins[0][..], &wins[1][..]];
        for [bw, bh] in [[16, 16], [16, 24], [24, 16], [24, 24]] {
            let ph = (pat as i32 * 53 + bw as i32) % 256;
            let prm = bp(5, 9, ph, [bw, bh], 0);
            let (mut exp, mut act, mut go) =
                (vec![0u16; bw * bh], vec![0u8; bw * bh], vec![0u8; bw * bh]);
            put_strided(be, &view, &prm, &mut exp, bw).unwrap();
            let plane = SearchPlane::new(&view, [rw as i32 - 1, rh as i32 - 1]);
            let start = [prm.start_x >> 6, prm.start_y >> 6];
            search_window::bilinear_window_u8(be, &plane, start, [bw, bh], &mut act).unwrap();
            let phs = [ph as u8 % 16, ph as u8 / 16];
            baseline_simd!(s => search_window::generic::window(s, &tex, [10 * rw + 6, rw], [bw, bh], phs, &mut go));
            assert_eq!(go, act);
            assert!(
                act[..bw * (bh - 1)]
                    .iter()
                    .map(|&v| u16::from(v))
                    .eq(exp[..bw * (bh - 1)].iter().copied())
            );
            #[cfg(target_arch = "x86_64")]
            if let Some(v4) = crate::wide_kernels::test_support::avx512_backend()
                .and_then(splot_core::simd::SimdBackend::avx512_v4)
            {
                act.fill(0);
                search_window::bilinear_window_u8_v4(be, v4, &plane, start, [bw, bh], &mut act)
                    .unwrap();
                assert_eq!(go, act);
            }
            let search_size = [bw, bh - 4];
            for allow in [false, true] {
                let best = super::refinemv_windows::scalar_search(pair, [bw, bh], allow, 0).0;
                let native = refinemv_window::search_bytes(be, pair, search_size, allow);
                let portable = baseline_simd!(s => search_window::generic::search(s, pair, search_size, allow));
                assert_eq!((native, portable), (best, best));
                #[cfg(target_arch = "x86_64")]
                if let Some(v4) = crate::wide_kernels::test_support::avx512_backend()
                    .and_then(splot_core::simd::SimdBackend::avx512_v4)
                {
                    let v4_best =
                        refinemv_window::search_bytes_v4(be, v4, pair, search_size, allow);
                    assert_eq!(v4_best, best);
                }
            }
            check_area_sad([&tex; 2], rw, 7 * rw + 3, [bw - 4, bh - 4]);
        }
        for sz in [[8, 8], [16, 8], [8, 16], [32, 16], [24, 6]] {
            let (st, prm) = (sz[0] + 8, bp(9, 4, (pat * 37) as i32 % 256, sz, 4));
            let (mut exp, mut act) = (vec![0x5a5au16; st * sz[1]], vec![0x5a5au16; st * sz[1]]);
            put_strided(be, &view, &prm, &mut exp, st).unwrap();
            assert!(subpel_predict_bilinear_u8_with(
                be, &view, &prm, &mut act, st
            ));
            assert_eq!(act, exp);
            let phases = search_window::phases(&prm);
            act.fill(0x5a5a);
            assert!(bilinear_area_with(
                be,
                (&tex[4 * rw + 9..], rw),
                sz,
                phases,
                &mut act,
                st
            ));
            assert_eq!(act, exp);
            let wide: Vec<u16> = tex.iter().map(|&v| 4 * u16::from(v) + 3).collect();
            let wide_view = PlaneSlice::from_contiguous(&wide, rw, rh).unwrap();
            let prm = SubpelPredictParams {
                bit_depth: BitDepth::Ten,
                ..prm
            };
            put_strided(be, &wide_view, &prm, &mut exp, st).unwrap();
            let area = &wide[4 * rw + 9..][..=sz[1] * rw + sz[0]];
            act.fill(0x5a5a);
            assert!(!bilinear_area_with(
                be,
                (&area[1..], rw),
                sz,
                phases,
                &mut act,
                st
            ));
            assert!(act.iter().all(|&v| v == 0x5a5a));
            assert!(bilinear_area_with(be, (area, rw), sz, phases, &mut act, st));
            assert_eq!(act, exp);
        }
        let bad = SubpelPredictParams {
            last_x: 39,
            ..bp(32, 4, 7, [8, 8], 4)
        };
        assert!(!subpel_predict_bilinear_u8_with(
            be,
            &view,
            &bad,
            &mut [0; 64],
            8
        ));
    }
}

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_bilinear_area() {
    let (policy, be) = crate::kernel_backend::policy_and_backend();
    check_bilinear_areas::<u8>(be, BitDepth::Eight, Some(policy.as_str()));
    check_bilinear_areas::<u16>(be, BitDepth::Ten, Some(policy.as_str()));
}

fn check_bilinear_areas<T: ReconSample>(be: SimdBackend, depth: BitDepth, policy: Option<&str>) {
    let bits = depth.bits();
    for (w, h, phase) in [
        (8, 2, [0, 0]),
        (8, 8, [7, 11]),
        (8, 16, [15, 0]),
        (16, 8, [0, 3]),
        (16, 16, [4, 12]),
        (24, 6, [15, 15]),
        (32, 16, [1, 1]),
    ] {
        let extremes = (0..3)
            .filter(|_| policy.is_none())
            .map(|kind| (0, Some(kind)));
        for (pad, pattern) in [(0, None), (7, None)].into_iter().chain(extremes) {
            let name = format!("subpel/{bits}/{w}x{h}/bilinear-area/pad-{pad}");
            let label = format!("{name}/dispatch");
            if policy.is_some() && !selected_case(&label) {
                continue;
            }
            let (pitch, step) = (w + 1 + pad, w + 3);
            let mut rnd = 251;
            let len = (h + 1) * pitch;
            let values = if let Some(kind) = pattern {
                pat_u16(len, pitch, depth.max_sample(), kind)
            } else {
                (1..=len)
                    .map(|i| match i % 7 {
                        0 => 0,
                        1 => depth.max_sample(),
                        _ => crate::lcg_next(&mut rnd) as u16 & depth.max_sample(),
                    })
                    .collect()
            };
            let source: Vec<T> = core::iter::once(0)
                .chain(values)
                .map(|v| T::try_from_u16(v).unwrap())
                .collect();
            let src = &source[1..];
            let mut dst = vec![0xbabe; 2 + (h - 1) * step + w];
            let end = dst.len() - 1;
            let run = |out: &mut [u16]| {
                bilinear_area_with(
                    be,
                    (black_box(src), pitch),
                    [w, h],
                    black_box(phase),
                    &mut out[1..end],
                    step,
                )
            };
            let check = |out: &[u16], ok: bool| {
                assert!(ok);
                let [dx, dy] = phase.map(u32::from);
                for (i, &sample) in out.iter().enumerate() {
                    let at = i.wrapping_sub(1);
                    let (x, y) = (at % step, at / step);
                    let want = if i == 0 || i == end || x >= w {
                        0xbabe
                    } else {
                        let get = |x: usize, y: usize| u32::from(src[y * pitch + x].to_u16());
                        let row = |y| get(x, y) * (16 - dx) + get(x + 1, y) * dx;
                        ((row(y) * (16 - dy) + row(y + 1) * dy + 128) >> 8) as u16
                    };
                    assert_eq!(sample, want, "{label} at {i}");
                }
            };
            let Some(requested_policy) = policy else {
                for (pixels, st, ph, out_stride) in [
                    (&src[..h * pitch + w], pitch, phase, step),
                    (src, w, phase, step),
                    (src, usize::MAX, phase, step),
                    (src, pitch, [16, 0], step),
                    (src, pitch, [0, 16], step),
                    (src, pitch, phase, w - 1),
                    (src, pitch, phase, usize::MAX),
                ] {
                    assert!(!bilinear_area_with(
                        be,
                        (pixels, st),
                        [w, h],
                        ph,
                        &mut dst[1..end],
                        out_stride
                    ));
                    assert!(dst.iter().all(|&x| x == 0xbabe));
                }
                let ok = run(&mut dst);
                check(&dst, ok);
                if pad == 0 && bits == 8 {
                    let plane = PlaneSlice::from_contiguous(src, pitch, h + 1).unwrap();
                    let p = SubpelPredictParams {
                        start_x: i32::from(phase[0]) << 6,
                        start_y: i32::from(phase[1]) << 6,
                        ..full_pel_params(
                            InterpolationFilter::Bilinear,
                            w,
                            h,
                            0,
                            0,
                            pitch as i32,
                            h as i32 + 1,
                        )
                    };
                    dst.fill(0xbabe);
                    let ok =
                        subpel_predict_bilinear_u8_with(be, &plane, &p, &mut dst[1..end], step);
                    check(&dst, ok);
                }
                continue;
            };
            let desc = format!(
                r#"{{"version":1,"parity":true,"bit_depth":{bits},"shape":[{w},{h}],"strides":[{pitch},{step}],"source_origin":1,"destination_offset":1,"guard":47806,"phases":{phase:?},"padding":{pad},"pixels_per_call":{}}}"#,
                w * h
            );
            let fix = Fixture {
                workload_id: &name,
                descriptor: &desc,
                input_fingerprint: fingerprint(
                    source
                        .iter()
                        .flat_map(|x| x.to_u16().to_le_bytes().into_iter().take(size_of::<T>())),
                ),
                requested_policy,
                resolved_backend: be.name(),
                implementation: "subpel.bilinear-area",
                source: KernelSource::Composite,
                production_dispatch: true,
            };
            checked_case(&label, &fix, &mut dst[..], run, check);
        }
    }
}

#[test]
fn block_entries_and_cells_match_oracle() {
    use subpel_predict_block_compound_average_fast_validated_strided_into_with as fast_avg;
    fn check_block<T: ReconSample>(bd: BitDepth) {
        let (be, max) = (crate::test_backend(), u32::from(bd.max_sample()));
        let mk = |bw: usize, bh: usize, salt: usize| -> Vec<T> {
            (0..bw * bh)
                .map(|i| T::try_from_u16(((i * 73 + salt * 17) as u32 % (max + 1)) as u16).unwrap())
                .collect()
        };
        let (y0, y1, u0, u1) = (mk(40, 32, 1), mk(40, 32, 4), mk(20, 16, 2), mk(20, 16, 5));
        let vy = [&y0, &y1].map(|s| PlaneSlice::from_contiguous(s, 40, 32).unwrap());
        let vu = [&u0, &u1].map(|s| PlaneSlice::from_contiguous(s, 20, 16).unwrap());
        let sz = crate::PlaneSize::new(40, 32).unwrap();
        let rect = crate::PlaneRect::new(0, 0, 40, 32).unwrap();
        let info = crate::DecodedFrameInfo::new(
            crate::OutputIndex::new(0),
            bd,
            crate::PixelFormat::Yuv420,
            sz,
            rect,
        )
        .unwrap();
        let flt = InterpolationFilter::EightTapSharp;
        let put = |sh: u32, idx: usize| UnscaledPut {
            rect: crate::PlaneRect::new(8 >> sh, 8 >> sh, 8 >> sh, 8 >> sh).unwrap(),
            start: [
                ((8 >> sh) << 10) + (((37 + 5 * idx as i32) % 16) << 6),
                ((8 >> sh) << 10) + 128,
            ],
            last: [(40 >> sh) - 1, (32 >> sh) - 1],
        };
        for comp in [false, true] {
            let mut ws = crate::CurrentFrameWorkspace::<T>::new(info, T::default()).unwrap();
            let mut sf = crate::CurrentFrameSurface::Frame(&mut ws);
            let ok = if comp {
                let ch = ([[&vu[0], &vu[1]]; 2], [put(1, 0), put(1, 1)]);
                subpel_compound_block_with(
                    be,
                    &mut sf,
                    flt,
                    6,
                    ([&vy[0], &vy[1]], [put(0, 0), put(0, 1)]),
                    Some(ch),
                )
            } else {
                subpel_put_block_with(
                    be,
                    &mut sf,
                    flt,
                    (&vy[0], put(0, 0)),
                    Some(([&vu[0], &vu[0]], put(1, 0))),
                )
            };
            assert_eq!(ok, [true; 2]);
            let (rc, mut want) = (put(0, 0).rect, vec![T::default(); 64]);
            let mp = |idx| SubpelPredictParams {
                start_x: put(0, idx).start[0],
                start_y: put(0, idx).start[1],
                bit_depth: bd,
                ..full_pel_params(flt, 8, 8, 0, 0, 40, 32)
            };
            if comp {
                assert!(fast_avg(be, &vy[0], &mp(0), &vy[1], &mp(1), 6, &mut want, 8).unwrap());
            } else {
                put_strided(be, &vy[0], &mp(0), &mut want, 8).unwrap();
            }
            let pl = ws.plane(crate::PlaneId::Y).unwrap();
            for (i, wv) in want.iter().enumerate() {
                assert_eq!(
                    pl.reconstructed_sample(rc.x() + i % 8, rc.y() + i / 8)
                        .unwrap()
                        .to_u16(),
                    wv.to_u16()
                );
            }
        }
    }
    check_block::<u8>(BitDepth::Eight);
    check_block::<u16>(BitDepth::Ten);
    let mut full = CompoundCells::default();
    while full.push([0, 0], [([0; 2], [0; 4]); 2]) {}
    assert_eq!(full.len(), 256);
    let view = PlaneSlice::from_contiguous(&[7u8; 1280], 40, 32).unwrap();
    let pl = ([8 << 10, 8 << 10], [0, 0, 39, 31]);
    assert!(!cell::compound_at(
        crate::test_backend(),
        [&view; 2],
        InterpolationFilter::EightTapSharp,
        16,
        [pl; 2],
        (8, 255),
        &mut [0u8; 256],
        16
    ));
    host_backends().for_each(|be| fullpel_cells(be, None));
}

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_fullpel_cells() {
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let backend = resolved.without_avx512();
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
    fullpel_cells(resolved, Some(&fixture));
}

fn check_copy<T: ReconSample>(be: SimdBackend, depth: BitDepth, fixture: Option<&Fixture<'_>>) {
    let (bits, max) = (depth.bits(), depth.max_sample());
    for w in [12, 24, 31, 32, 33, 64, 128, 256] {
        let (h, pitch, step) = (w.min(64), w + 13, w + 5);
        let wl = format!("subpel/{bits}/{w}x{h}/fullpel-copy");
        let label = format!("{wl}/shared");
        if fixture.is_some() && (w < 64 || !selected_case(&label)) {
            continue;
        }
        let mut seed = 0x9E37_79B9;
        let src: Vec<_> = (0..3 + pitch * (h - 1) + w)
            .map(|i| {
                T::try_from_u16(match i % 64 {
                    0..=31 => max * (i as u16 & 1),
                    _ => crate::lcg_next(&mut seed) as u16 & max,
                })
                .unwrap()
            })
            .collect();
        let blk = block::Block {
            source: &src,
            stride: pitch,
            origin: 3,
            w,
            h,
            horizontal: None,
            vertical: None,
        };
        let mut dst = vec![T::try_from_u16(107).unwrap(); step * h + 1];
        let run = |out: &mut [T]| block::copy(be, black_box(&blk), &mut out[1..], step);
        let check = |out: &[T], ok: bool| {
            assert!(ok);
            assert_eq!(out[0].to_u16(), 107);
            for (i, &sample) in out[1..].iter().enumerate() {
                let col = i % step;
                let want = if col < w {
                    src[3 + i / step * pitch + col].to_u16()
                } else {
                    107
                };
                assert_eq!(sample.to_u16(), want);
            }
        };
        let Some(base) = fixture else {
            assert!(!run(&mut dst[..(h - 1) * step + w]));
            assert!(dst.iter().all(|v| v.to_u16() == 107));
            let ok = run(&mut dst);
            check(&dst, ok);
            continue;
        };
        let desc = format!(
            r#"{{"version":1,"parity":true,"bit_depth":{bits},"shape":[{w},{h}],"strides":[{pitch},{step}],"source_origin":3,"destination_offset":1,"guard":107,"pixels_per_call":{}}}"#,
            w * h
        );
        let fix = Fixture {
            workload_id: &wl,
            descriptor: &desc,
            input_fingerprint: fingerprint(
                src.iter()
                    .flat_map(|x| x.to_u16().to_le_bytes().into_iter().take(size_of::<T>())),
            ),
            implementation: "subpel.fullpel-copy",
            production_dispatch: true,
            ..*base
        };
        checked_case(&label, &fix, &mut dst[..], run, check);
    }
}

fn fullpel_cells(backend: SimdBackend, fixture: Option<&Fixture<'_>>) {
    check_copy::<u8>(backend, BitDepth::Eight, fixture);
    check_copy::<u16>(backend, BitDepth::Ten, fixture);
    let backend = if fixture.is_some() {
        backend.without_avx512()
    } else {
        backend
    };
    let reg = fixture.map(|base| (base, backend.kind().as_str()));
    let mut seed = 0x9E37_79B9;
    for depth in [BitDepth::Eight, BitDepth::Ten] {
        let max = depth.max_sample();
        for kind in 0..if reg.is_some() { 1 } else { 4 } {
            let words = [1, 4].map(|salt| {
                std::array::from_fn(|i| match kind {
                    1 => u16::MAX * u16::from((i + salt) % 2 == 0),
                    2 => crate::lcg_next(&mut seed) as u16 & max,
                    3 => crate::lcg_next(&mut seed) as u16,
                    _ => match (i * 7 + salt) % 5 {
                        0 => 0,
                        1 => max,
                        _ => ((i * 37 + salt * 101) % (usize::from(max) + 1)) as u16,
                    },
                })
            });
            let bytes = words.map(|plane| plane.map(|v| v as u8));
            for size in [4, 8] {
                for weight in (-1..=17).chain([-5, 40]) {
                    if reg.is_some() && !matches!(weight, 8 | 11) {
                        continue;
                    }
                    let key = (depth, size, weight);
                    if depth == BitDepth::Eight {
                        check_fullpel_cell(backend, key, &bytes, 0xa5, reg);
                    }
                    if depth == BitDepth::Ten || reg.is_none() {
                        check_fullpel_cell(backend, key, &words, 0xabcd, reg);
                    }
                }
            }
        }
    }
}

fn check_fullpel_cell<T: crate::intra_dc_math::IntraLaneSample + Into<u16>>(
    backend: SimdBackend,
    (depth, size, weight): (BitDepth, usize, i16),
    input: &[[T; CELL_SRC_STRIDE * CELL_SRC_ROWS]; 2],
    guard: T,
    reg: Option<(&Fixture<'_>, &str)>,
) {
    let srcs = input.each_ref().map(|pl| (&pl[..], CELL_SRC_STRIDE));
    let clip = (i32::from(weight), depth.max_sample());
    let mut dst = vec![guard; CELL_DST_STRIDE * size + 2];
    let run = |out: &mut [T]| {
        cell::fullpel(
            backend,
            black_box(srcs),
            CELL_ORIGINS,
            size,
            clip,
            &mut out[1..],
            CELL_DST_STRIDE,
        )
    };
    let check = |out: &[T], stored: bool| {
        let valid = (0..=16).contains(&weight);
        assert_eq!((stored, out[0].into()), (valid, guard.into()));
        for (at, &val) in out[1..].iter().enumerate() {
            let (row, col) = (at / CELL_DST_STRIDE, at % CELL_DST_STRIDE);
            let exp = if valid && row < size && col < size {
                let [p0, p1] = [0, 1].map(|i| {
                    i32::from(input[i][CELL_ORIGINS[i] + row * CELL_SRC_STRIDE + col].into()) << 4
                });
                blend_compound_average_weighted_sample(p0, p1, depth, weight)
            } else {
                guard.into()
            };
            assert_eq!(val.into(), exp);
        }
    };
    let Some((base, isa)) = reg else {
        let ok = run(&mut dst);
        check(&dst, ok);
        return;
    };
    let (kind, mode, bits) = (
        if depth == BitDepth::Eight {
            "byte"
        } else {
            "word"
        },
        if weight == 8 { "equal" } else { "weighted" },
        depth.bits(),
    );
    let (wl, label) = (
        format!("subpel/{bits}/{size}x{size}/{kind}-fullpel-cell/{mode}"),
        format!("subpel/{bits}/{size}x{size}/{kind}-fullpel-cell/{mode}/shared"),
    );
    if !selected_case(&label) {
        return;
    }
    let desc = format!(
        r#"{{"version":1,"parity":true,"bit_depth":{bits},"shape":[{size},{size}],"source_shape":[{CELL_SRC_STRIDE},{CELL_SRC_ROWS}],"source_origins":{CELL_ORIGINS:?},"destination_stride":{CELL_DST_STRIDE},"destination_offset":1,"guard":{},"forward_weight":{weight},"pixels_per_call":{}}}"#,
        guard.into(),
        size * size
    );
    let fp = fingerprint(
        input
            .iter()
            .flatten()
            .flat_map(|&v| v.into().to_le_bytes().into_iter().take(size_of::<T>())),
    );
    let imp = format!("subpel.{kind}.fullpel-cell.{isa}");
    let fix = Fixture {
        workload_id: &wl,
        descriptor: &desc,
        input_fingerprint: fp,
        implementation: &imp,
        ..*base
    };
    checked_case(&label, &fix, &mut dst[..], run, check);
}

#[test]
fn byte_lanes_and_register_cells_match_oracles() {
    #[cfg(target_arch = "aarch64")]
    {
        let dot = std::arch::is_aarch64_feature_detected!("dotprod");
        let i8mm = dot && std::arch::is_aarch64_feature_detected!("i8mm");
        for cap in [0, 1, 2] {
            if cap == 0 || (cap == 1 && dot) || i8mm {
                eight_bit::neon::dot::with_family_cap(cap, check_byte_lanes);
            }
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    check_byte_lanes();
    check_reg::<u8>(BitDepth::Eight);
    check_reg::<u16>(BitDepth::Ten);
}

fn pat_u16(len: usize, width: usize, max: u16, kind: usize) -> Vec<u16> {
    match kind {
        0 => vec![0; len],
        1 => vec![max; len],
        2 => (0..len)
            .map(|i| max * u16::from((i % width + i / width).is_multiple_of(2)))
            .collect(),
        _ => (0..len)
            .map(|i| ((i * 73 + i / width * 29 + kind * 17) % (usize::from(max) + 1)) as u16)
            .collect(),
    }
}

fn check_reg<T: ReconSample + PartialEq + core::fmt::Debug>(bd: BitDepth) {
    let (rw, rh, max) = (48usize, 40usize, bd.max_sample());
    let texs = [0, 1, 2, 3].map(|k| pat_u16(rw * rh, rw, max, k));
    for tex in &texs {
        let src: Vec<T> = tex.iter().map(|&v| T::try_from_u16(v).unwrap()).collect();
        let view = PlaneSlice::from_contiguous(&src, rw, rh).unwrap();
        for flt in FILTERS {
            for sz in [4usize, 8] {
                let cases = if cfg!(target_arch = "aarch64") {
                    15
                } else {
                    12
                };
                for case in 0..cases {
                    let frame = [None, Some((19, 17)), Some((rw + 1, rh + 1))][case % 3];
                    let (fwd, st) = ([-4i16, 8, 16, 20, 11][case / 3], 4 * sz);
                    let mut prog = CompoundCells::default();
                    let (mut want, mut got) =
                        (vec![T::default(); st * st], vec![T::default(); st * st]);
                    for idx in 0..8usize {
                        let (ph, row, col) =
                            ((idx * 37) as i32 % 256, (idx / 4) * sz, (idx % 4) * sz);
                        let pls: [CellPlacement; 2] = [0, 1].map(|ri| {
                            let (px, py) = (16 + ri * 3 - (idx as i32 % 5), 15 - ri);
                            let pv = (ph + ri * 73) % 256;
                            let near = [px - 2, 12, px + sz as i32 + 2, 15 + sz as i32];
                            let (px, py, bnd) = if case >= 12 {
                                (
                                    42 + idx as i32,
                                    38 + ri,
                                    [[0, 0, 47, 39], [45, 37, 47, 39]][idx % 2],
                                )
                            } else {
                                (px, py, [[0, 0, 47, 39], near][idx % 2])
                            };
                            let start =
                                [(px << 10) + ((pv % 16) << 6), (py << 10) + ((pv / 16) << 6)];
                            (start, bnd)
                        });
                        let [p0, p1] = pls.map(|(start, bounds)| {
                            let mut bp = full_pel_params(flt, sz, sz, 0, 0, rw as i32, rh as i32);
                            bp.bit_depth = bd;
                            [bp.start_x, bp.start_y] = start;
                            [bp.first_x, bp.first_y, bp.last_x, bp.last_y] = bounds;
                            reference_subpel_compound(tex, rw, rh, &bp)
                        });
                        for (i, (&p0v, &p1v)) in p0.iter().zip(&p1).enumerate() {
                            let covers = |([sx, sy], _): CellPlacement| {
                                let x = ((sx >> 10) + (i % sz) as i32) as usize;
                                let y = ((sy >> 10) + (i / sz) as i32) as usize;
                                frame.is_none_or(|(fw, fh)| x < fw && y < fh)
                            };
                            let [in0, in1] = pls.map(covers);
                            let first = if in0 || !in1 { p0v } else { p1v };
                            let second = if in1 || !in0 { p1v } else { p0v };
                            let val =
                                block::blend(first, second, i32::from(fwd), i32::from(max)) as u16;
                            want[(row + i / sz) * st + col + i % sz] =
                                T::try_from_u16(val).unwrap();
                        }
                        assert!(prog.push([row, col], pls));
                    }
                    for be in crate::wide_kernels::test_support::host_backends() {
                        got.fill(T::default());
                        let m = subpel_compound_cells_with(
                            be,
                            [Some(([&view; 2], &mut got, st)), None],
                            flt,
                            (sz, frame),
                            &mut prog,
                            (fwd, bd),
                        );
                        assert_eq!((m, &got), ([[0xff, 0, 0, 0], [0; 4]], &want));
                    }
                }
            }
        }
    }
}

fn check_byte_lanes() {
    crate::wide_kernels::test_support::host_backends().for_each(check_byte_lanes_with);
}

fn check_byte_lanes_with(be: SimdBackend) {
    let (stride, rows) = (152usize, 44usize);
    let texs = [0, 1, 2, 3].map(|kind| pat_u8(stride * rows, stride, kind));
    let shapes = [
        (4, 2),
        (4, 8),
        (8, 1),
        (8, 8),
        (12, 4),
        (16, 4),
        (20, 8),
        (32, 8),
        (48, 6),
        (64, 4),
        (80, 3),
        (128, 2),
    ];
    let phases = [[0, 0], [8, 8], [1, 15], [13, 4], [5, 0], [0, 11]];
    for source in &texs {
        for flt in 0..NUM_FILTER_TYPES {
            for (case, [xp, yp]) in phases.into_iter().enumerate() {
                let taps = |ph: usize| block::TAPS[flt][ph].as_ref();
                for &(bw, bh) in &shapes {
                    let blk = block::Block {
                        source,
                        stride,
                        origin: 3 + case % 6 + (case % 6) * stride,
                        w: bw,
                        h: bh,
                        horizontal: taps(xp),
                        vertical: taps(yp),
                    };
                    let mut stg = vec![
                        0i16;
                        block::stage_len(
                            bh + blk.vertical.map_or(0, |t| t.span() - 1),
                            bw,
                            blk.vertical
                        )
                    ];
                    let (fits, os) = (eight_bit::fits(&blk), bw + 5);
                    let mut run = |nat: bool, sink: &mut block::Sink<'_>| {
                        if !nat || !eight_bit::predict(be, &blk, sink) {
                            assert!(!nat || !fits);
                            portable::predict(be, &blk, sink, &mut stg);
                        }
                    };
                    macro_rules! eq_sink {
                        ($init:expr, |$out:ident| $mk:expr) => {{
                            let (mut exp, mut act) = (vec![$init; os * bh], vec![$init; os * bh]);
                            {
                                let $out = &mut exp;
                                run(false, &mut $mk);
                            }
                            {
                                let $out = &mut act;
                                run(true, &mut $mk);
                            }
                            assert_eq!(exp, act);
                            exp
                        }};
                    }
                    eq_sink!(0i32, |output| block::Sink::Prep {
                        output,
                        stride: bw,
                        max: 255
                    });
                    eq_sink!(0i16, |output| block::Sink::PrepNarrow {
                        output,
                        stride: os
                    });
                    let put_exp = eq_sink!(7u8, |output| block::Sink::Put { output, stride: os });
                    let (mut da, mut db) = (vec![7u8; os * bh], vec![7u8; os * bh]);
                    eight_bit::put(be, &blk, &mut da, os);
                    assert_eq!(da, put_exp);
                    eight_bit::put_pair(be, [&blk, &blk], [(&mut da, os), (&mut db, os)]);
                    assert_eq!((&da, &db), (&put_exp, &put_exp));
                    let oth = block::Block {
                        horizontal: taps(yp),
                        vertical: taps(xp),
                        origin: blk.origin + stride + 1,
                        ..blk
                    };
                    if !fits || !eight_bit::fits(&oth) {
                        continue;
                    }
                    let pred0: Vec<i32> = (0..bw * bh)
                        .map(|i| (i as i32 * 397) % 8200 - 1100)
                        .collect();
                    let pred0_n: Vec<i16> = pred0.iter().map(|&v| v as i16).collect();
                    for fwd in [0, 8, 5, 16] {
                        let (mut a0, mut f0, mut f1) =
                            (vec![9u8; os * bh], vec![3u8; os * bh], vec![3u8; os * bh]);
                        let mut avg = block::Sink::Average {
                            pred0: &pred0,
                            forward: fwd,
                            output: &mut a0,
                            stride: os,
                        };
                        run(false, &mut avg);
                        let an = eq_sink!(9u8, |output| block::Sink::AverageNarrow {
                            pred0: &pred0_n,
                            forward: fwd,
                            output,
                            stride: os
                        });
                        assert_eq!(a0, an);
                        let (mut first, mut ostg) = (vec![0i16; bw * bh], vec![0i16; 4096]);
                        let mut prep_s = block::Sink::PrepNarrow {
                            output: &mut first,
                            stride: bw,
                        };
                        portable::predict(be, &blk, &mut prep_s, &mut ostg);
                        let mut avg_n = block::Sink::AverageNarrow {
                            pred0: &first,
                            forward: fwd,
                            output: &mut f0,
                            stride: os,
                        };
                        portable::predict(be, &oth, &mut avg_n, &mut ostg);
                        eight_bit::compound(be, [&blk, &oth], fwd, &mut f1, os);
                        assert_eq!(f0, f1);
                    }
                }
            }
        }
    }
}
