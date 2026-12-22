// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{palette_kernel, *};
use crate::intra_basic::{
    IntraPaethEdges, paeth_kernel, predict_intra_paeth_rect_into_with as paeth_into,
};
use crate::intra_smooth::predict_smooth_sample;
#[cfg(target_arch = "x86_64")]
use crate::intra_smooth::smooth_avx2_token;
use crate::intra_smooth::{
    IntraSmoothEdges, IntraSmoothFrameRequest, IntraSmoothMode,
    predict_intra_smooth_rect_into_with as smooth_into,
};
use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};
use splot_core::simd::{ResolvedBackend, SimdPolicy};

const GUARD: u16 = 165;

fn table_source(be: SimdBackend, sel: KernelSelection) -> (&'static str, KernelSource<'static>) {
    if sel == KernelSelection::default() {
        ("fearless", KernelSource::generic(be.kind().as_str()))
    } else {
        ("wide-table", KernelSource::generic("avx512"))
    }
}

fn case<T: ReconSample, R: PartialEq + core::fmt::Debug>(
    (pol, res): (SimdPolicy, ResolvedBackend),
    label: &str,
    desc: &str,
    (path, src): (&str, KernelSource<'_>),
    input: impl IntoIterator<Item = u16>,
    (expected, result): (&[u16], R),
    mut run_fn: impl FnMut(&mut [T]) -> R,
) {
    let op = label.split('/').nth(1).unwrap();
    let imp = format!("{op}.{}.{path}", T::TYPE_NAME);
    let init: Vec<_> = expected
        .iter()
        .map(|&v| T::try_from_u16(v).unwrap())
        .collect();
    let mut out = init.clone();
    for slot in &mut out[1..init.len() - 1] {
        *slot = T::try_from_u16(slot.to_u16() ^ 1).unwrap();
    }
    let fp = fingerprint(
        desc.bytes()
            .chain(input.into_iter().flat_map(u16::to_le_bytes))
            .chain(out.iter().flat_map(|v| v.to_u16().to_le_bytes())),
    );
    let fix = Fixture {
        workload_id: label,
        descriptor: desc,
        input_fingerprint: fp,
        requested_policy: pol.as_str(),
        resolved_backend: res.name(),
        implementation: &imp,
        source: src,
        production_dispatch: true,
    };
    checked_case(
        label,
        &fix,
        &mut out,
        |dst| run_fn(&mut dst[1..init.len() - 1]),
        |got, act| {
            assert_eq!(act, result);
            assert!(
                got.iter().zip(expected).all(|(gv, &wv)| gv.to_u16() == wv),
                "Check prediction and guards for {label}"
            );
        },
    );
}

fn samples(len: usize, depth: BitDepth) -> Vec<u16> {
    let mut seed = 0x9835_67abu32;
    (0..len)
        .map(|_| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 16) as u16 & depth.max_sample()
        })
        .collect()
}

fn run<T: ReconSample>(sel @ (_, res): (SimdPolicy, ResolvedBackend), depth: BitDepth) {
    let (be, ks, bits, bytes) = (
        res.backend(),
        KernelSelection::of(res),
        depth.bits(),
        size_of::<T>(),
    );
    let cast =
        |src: &[u16]| -> Vec<T> { src.iter().map(|&v| T::try_from_u16(v).unwrap()).collect() };
    for (bw, bh) in [(8usize, 8usize), (16, 16), (32, 16), (4, 4)] {
        let (area, size, input) = (
            bw * bh,
            IntraRectBlockSize::new(bw.ilog2() as u8, bh.ilog2() as u8).unwrap(),
            samples(bw * bh + 16, depth),
        );
        if bw != 4 {
            let (lt, ab) = (cast(&input[..bh]), cast(&input[bh..bh + bw]));
            let corner = lt[0];
            let mut rf = vec![GUARD; area + 2];
            for (ry, row) in rf[1..].chunks_exact_mut(bw).enumerate() {
                for (rx, slot) in row.iter_mut().enumerate() {
                    let [lv, av, cv] = [lt[ry], ab[rx], corner].map(|sv| i32::from(sv.to_u16()));
                    let pr = lv + av - cv;
                    *slot = [lv, av, cv]
                        .into_iter()
                        .min_by_key(|&v| (pr - v).abs())
                        .unwrap() as u16;
                }
            }
            let lbl = format!("recon/paeth/{bits}bit/{bw}x{bh}");
            let desc = format!(
                r#"{{"version":1,"parity":true,"operation":"paeth","bit_depth":{bits},"sample_bytes":{bytes},"shape":[{bw},{bh}],"stride":{bw},"offset":1,"guard":{GUARD},"active_seed":"expected-xor-1","timed_work":"production-entry"}}"#
            );
            case::<T, _>(
                sel,
                &lbl,
                &desc,
                table_source(be, paeth_kernel(ks, size)),
                input[..bw + bh].iter().copied().chain([corner.to_u16()]),
                (&rf, ()),
                |out| {
                    paeth_into(
                        be,
                        ks,
                        depth,
                        size,
                        IntraPaethEdges::new(&lt, &ab, corner),
                        out,
                        bw,
                    )
                    .unwrap();
                },
            );
        }
        if matches!((bw, bh), (8, 8) | (16, 16)) {
            let route = ("fearless", KernelSource::generic(be.kind().as_str()));
            #[cfg(target_arch = "x86_64")]
            let route = if smooth_avx2_token::<T>(be).is_some() {
                ("byte", KernelSource::NativeSimd("avx2"))
            } else {
                route
            };
            let (lt, ab) = (cast(&input[..=bh]), cast(&input[bh..=bh + bw]));
            let edges = IntraSmoothEdges::new(&lt, &ab);
            let modes = [
                ("smooth", IntraSmoothMode::Smooth),
                ("smooth_h", IntraSmoothMode::SmoothHorizontal),
                ("smooth_v", IntraSmoothMode::SmoothVertical),
            ];
            for &(name, mode) in &modes[..if bw == 16 { 3 } else { 1 }] {
                let lbl = format!("recon/{name}/{bits}bit/{bw}x{bh}");
                let desc = format!(
                    r#"{{"version":1,"parity":true,"operation":"smooth","mode":"{mode:?}","bit_depth":{bits},"sample_bytes":{bytes},"shape":[{bw},{bh}],"stride":{bw},"offset":1,"guard":{GUARD},"active_seed":"expected-xor-1","timed_work":"production-entry"}}"#
                );
                let mut rf = vec![GUARD; area + 2];
                for (i, dst) in rf[1..=area].iter_mut().enumerate() {
                    *dst = predict_smooth_sample(depth, size, mode, edges, i / bw, i % bw)
                        .unwrap()
                        .to_u16();
                }
                case::<T, _>(
                    sel,
                    &lbl,
                    &desc,
                    route,
                    input[..=bh].iter().chain(&input[bh..=bh + bw]).copied(),
                    (&rf, ()),
                    |out| {
                        smooth_into(
                            be,
                            KernelSelection::default(),
                            depth,
                            size,
                            mode,
                            edges,
                            out,
                            bw,
                        )
                        .unwrap();
                    },
                );
            }
        }
        if bw == bh {
            let colors: [u16; 8] = input[..8].try_into().unwrap();
            let map: Vec<_> = input[..area].iter().map(|v| (v & 7) as u8).collect();
            let mut rf = vec![GUARD; area + 2];
            for (dst, &idx) in rf[1..=area].iter_mut().zip(&map) {
                *dst = colors[usize::from(idx)];
            }
            let lbl = format!("recon/palette/{bits}bit/{bw}x{bh}");
            let desc = format!(
                r#"{{"version":1,"parity":true,"operation":"palette","bit_depth":{bits},"sample_bytes":{bytes},"shape":[{bw},{bh}],"map_len":{area},"stride":{bw},"offset":1,"guard":{GUARD},"active_seed":"expected-xor-1","timed_work":"production-entry"}}"#
            );
            case::<T, _>(
                sel,
                &lbl,
                &desc,
                table_source(be, palette_kernel(ks, map.len())),
                colors.into_iter().chain(map.iter().map(|&v| u16::from(v))),
                (&rf, *map.iter().max().unwrap()),
                |out| predict_intra_palette_into_with(be, ks, &colors, &map, out).unwrap(),
            );
        }
    }
}

#[test]
#[ignore = "isolated kernel timing in release mode"]
fn kernel_timing_public_intra() {
    let sel = crate::kernel_backend::policy_and_backend();
    run::<u8>(sel, BitDepth::Eight);
    run::<u16>(sel, BitDepth::Ten);
}

fn frame_smooth<T: ReconSample>((pol, res): (SimdPolicy, ResolvedBackend), depth: BitDepth) {
    use crate::{
        CurrentFrameWorkspace, DecodedFrameInfo, OutputIndex, PixelFormat, PlaneId, PlaneRect,
        PlaneSize,
    };
    let (be, size, plane, fw, fh, bits) = (
        res.backend(),
        IntraRectBlockSize::new(3, 3).unwrap(),
        PlaneId::Y,
        16,
        16,
        depth.bits(),
    );
    let extent = PlaneRect::new(0, 0, fw, fh).unwrap();
    let frame = DecodedFrameInfo::new(
        OutputIndex::new(0),
        depth,
        PixelFormat::Monochrome,
        PlaneSize::new(fw, fh).unwrap(),
        extent,
    )
    .unwrap();
    let sample = |v| T::try_from_u16(v).unwrap();
    let input: Vec<_> = samples(fw * fh, depth).into_iter().map(sample).collect();
    let (at, mid) = (|px, py| input[py * fw + px], 1u16 << (bits - 1));
    for (name, ox, oy, left, above, extend) in [
        ("frame_smooth", 4, 4, true, true, true),
        ("frame_smooth_clipped_halo", 8, 8, true, true, true),
        ("frame_smooth_fallback", 4, 0, true, false, false),
        ("frame_smooth_no_edges", 0, 0, false, false, false),
    ] {
        let req = IntraSmoothFrameRequest {
            size,
            mode: IntraSmoothMode::Smooth,
            above,
            left,
            above_right: extend,
            below_left: extend,
            bit_depth: depth,
        };
        let top = if above {
            at(ox, oy - 1)
        } else if left {
            at(ox - 1, oy)
        } else {
            sample(mid - 1)
        };
        let lt: [T; 9] = core::array::from_fn(|i| {
            if left {
                at(
                    ox - 1,
                    oy + if extend && oy + i < fh { i } else { i.min(7) },
                )
            } else if above {
                top
            } else {
                sample(mid + 1)
            }
        });
        let ab: [T; 9] = core::array::from_fn(|i| {
            if above {
                at(
                    ox + if extend && ox + i < fw { i } else { i.min(7) },
                    oy - 1,
                )
            } else {
                top
            }
        });
        let exp: Vec<_> = (0..64)
            .map(|i| {
                predict_smooth_sample(
                    depth,
                    size,
                    req.mode,
                    IntraSmoothEdges::new(&lt, &ab),
                    i / 8,
                    i % 8,
                )
                .unwrap()
                .to_u16()
            })
            .collect();
        let mut st = CurrentFrameWorkspace::new(frame, sample(GUARD)).unwrap();
        st.write_rect_with(be, plane, extent, &input, fw).unwrap();
        let diff: Vec<_> = exp.iter().map(|&wd| sample(wd ^ 1)).collect();
        st.write_rect_with(be, plane, PlaneRect::new(ox, oy, 8, 8).unwrap(), &diff, 8)
            .unwrap();
        let (stride, backing) = (
            st.plane(plane).unwrap().stride_samples(),
            st.samples(plane).unwrap(),
        );
        let rf: Vec<_> = backing
            .iter()
            .enumerate()
            .map(|(i, val)| {
                let (row, col) = (i / stride, i % stride);
                if (oy..oy + 8).contains(&row) && (ox..ox + 8).contains(&col) {
                    exp[(row - oy) * 8 + col - ox]
                } else {
                    val.to_u16()
                }
            })
            .collect();
        let lbl = format!("recon/{name}/{bits}bit/8x8");
        let desc = format!(
            r#"{{"version":1,"parity":true,"timed_work":"production-entry","mode":"Smooth","bit_depth":{bits},"shape":[8,8],"surface":[{fw},{fh}],"stride":{stride},"origin":[{ox},{oy}],"left":{left},"above":{above},"extend_edges":{extend},"guard":{GUARD},"initial":"reference-xor-1"}}"#
        );
        let fp = fingerprint(
            desc.bytes()
                .chain(backing.iter().flat_map(|v| v.to_u16().to_le_bytes())),
        );
        let fix = Fixture {
            workload_id: &lbl,
            descriptor: &desc,
            input_fingerprint: fp,
            requested_policy: pol.as_str(),
            resolved_backend: res.name(),
            implementation: "CurrentFrameWorkspace::predict_intra_smooth_in_frame_with",
            source: KernelSource::Composite,
            production_dispatch: true,
        };
        checked_case(
            &lbl,
            &fix,
            &mut st,
            |ws| {
                ws.predict_intra_smooth_in_frame_with(be, plane, ox, oy, req)
                    .unwrap()
            },
            |ws, wr| {
                assert!(wr);
                let act = ws.samples(plane).unwrap();
                assert_eq!(act.len(), rf.len());
                for (i, (&got, &want)) in act.iter().zip(&rf).enumerate() {
                    assert_eq!(got.to_u16(), want, "Check frame smooth sample {i}");
                }
            },
        );
    }
}

#[test]
#[ignore = "isolated kernel timing in release mode"]
fn kernel_timing_frame_smooth() {
    let sel = crate::kernel_backend::policy_and_backend();
    frame_smooth::<u8>(sel, BitDepth::Eight);
    frame_smooth::<u16>(sel, BitDepth::Ten);
}
