// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{palette_kernel, *};
use crate::intra_basic::{IntraPaethEdges, paeth_kernel, predict_intra_paeth_rect_into_with};
#[cfg(target_arch = "x86_64")]
use crate::intra_smooth::smooth_avx2_token;
use crate::intra_smooth::{
    IntraSmoothEdges, IntraSmoothFrameRequest, IntraSmoothMode,
    predict_intra_smooth_rect_into_with, predict_smooth_sample,
};
use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};
use splot_core::simd::{ResolvedBackend, SimdPolicy};

const GUARD: u16 = 165;

fn table_source(
    backend: SimdBackend,
    selection: KernelSelection,
) -> (&'static str, KernelSource<'static>) {
    if selection == KernelSelection::default() {
        ("fearless", KernelSource::generic(backend.kind().as_str()))
    } else {
        ("wide-table", KernelSource::generic("avx512"))
    }
}

fn case<T: ReconSample, R: PartialEq + core::fmt::Debug>(
    (policy, resolved): (SimdPolicy, ResolvedBackend),
    label: &str,
    descriptor: &str,
    (path, source): (&str, KernelSource<'_>),
    input: impl IntoIterator<Item = u16>,
    (expected, result): (&[u16], R),
    run: impl FnMut(&mut [T]) -> R,
) {
    let operation = label.split('/').nth(1).unwrap();
    let implementation = format!("{operation}.{}.{path}", T::TYPE_NAME);
    let initial: Vec<_> = expected
        .iter()
        .map(|&v| T::try_from_u16(v).unwrap())
        .collect();
    let mut output = initial.clone();
    for sample in &mut output[1..initial.len() - 1] {
        *sample = T::try_from_u16(sample.to_u16() ^ 1).unwrap();
    }
    let input_fingerprint = fingerprint(
        descriptor
            .bytes()
            .chain(input.into_iter().flat_map(u16::to_le_bytes))
            .chain(output.iter().flat_map(|x| x.to_u16().to_le_bytes())),
    );
    let fixture = Fixture {
        workload_id: label,
        descriptor,
        input_fingerprint,
        requested_policy: policy.as_str(),
        resolved_backend: resolved.name(),
        implementation: &implementation,
        source,
        production_dispatch: true,
    };
    let mut run = run;
    checked_case(
        label,
        &fixture,
        &mut output,
        |dst| run(&mut dst[1..initial.len() - 1]),
        |got, actual| {
            assert_eq!(actual, result);
            assert!(
                got.iter()
                    .zip(expected)
                    .all(|(got, &want)| got.to_u16() == want),
                "Check prediction and guards for {label}"
            );
        },
    );
}

fn smooth<T: ReconSample>(
    selection @ (_, resolved): (SimdPolicy, ResolvedBackend),
    depth: BitDepth,
    size: IntraRectBlockSize,
    input: &[u16],
) {
    let (width, height) = (size.width(), size.height());
    let backend = resolved.backend();
    let route = ("fearless", KernelSource::generic(backend.kind().as_str()));
    #[cfg(target_arch = "x86_64")]
    let route = if smooth_avx2_token::<T>(backend).is_some() {
        ("byte", KernelSource::NativeSimd("avx2"))
    } else {
        route
    };
    let [left, above] = [&input[..=height], &input[height..=height + width]].map(|edge| {
        edge.iter()
            .map(|&v| T::try_from_u16(v).unwrap())
            .collect::<Vec<_>>()
    });
    let edges = IntraSmoothEdges::new(&left, &above);
    let modes = [
        ("smooth", IntraSmoothMode::Smooth),
        ("smooth_h", IntraSmoothMode::SmoothHorizontal),
        ("smooth_v", IntraSmoothMode::SmoothVertical),
    ];
    let n = width * height;
    for &(name, mode) in &modes[..if width == 16 { modes.len() } else { 1 }] {
        let label = format!("recon/{name}/{}bit/{width}x{height}", depth.bits());
        let descriptor = format!(
            r#"{{"version":1,"parity":true,"operation":"smooth","mode":"{mode:?}","bit_depth":{},"sample_bytes":{},"shape":[{width},{height}],"stride":{width},"offset":1,"guard":{GUARD},"active_seed":"expected-xor-1","timed_work":"production-entry"}}"#,
            depth.bits(),
            size_of::<T>(),
        );
        let mut reference = vec![GUARD; n + 2];
        for (i, dst) in reference[1..=n].iter_mut().enumerate() {
            *dst = predict_smooth_sample(depth, size, mode, edges, i / width, i % width)
                .unwrap()
                .to_u16();
        }
        case::<T, _>(
            selection,
            &label,
            &descriptor,
            route,
            input[..=height]
                .iter()
                .chain(&input[height..=height + width])
                .copied(),
            (&reference, ()),
            |output| {
                predict_intra_smooth_rect_into_with(
                    backend, depth, size, mode, edges, output, width,
                )
                .unwrap();
            },
        );
    }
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

fn run<T: ReconSample>(selection @ (_, resolved): (SimdPolicy, ResolvedBackend), depth: BitDepth) {
    let backend = resolved.backend();
    let kernels = KernelSelection::of(resolved);
    for (width, height) in [(8usize, 8usize), (16, 16), (32, 16), (4, 4)] {
        let n = width * height;
        let size = IntraRectBlockSize::new(width.ilog2() as u8, height.ilog2() as u8).unwrap();
        let input = samples(n + 16, depth);

        if width != 4 {
            let left: Vec<_> = input[..height]
                .iter()
                .map(|&p| T::try_from_u16(p).unwrap())
                .collect();
            let above: Vec<_> = input[height..height + width]
                .iter()
                .map(|&p| T::try_from_u16(p).unwrap())
                .collect();
            let corner = left[0];
            let mut reference = vec![GUARD; n + 2];
            for (y, row) in reference[1..].chunks_exact_mut(width).enumerate() {
                for (x, sample) in row.iter_mut().enumerate() {
                    let [left, above, corner] =
                        [left[y], above[x], corner].map(|p| i32::from(p.to_u16()));
                    let p = left + above - corner;
                    *sample = [left, above, corner]
                        .into_iter()
                        .min_by_key(|&v| (p - v).abs())
                        .unwrap() as u16;
                }
            }
            let label = format!("recon/paeth/{}bit/{width}x{height}", depth.bits());
            let descriptor = format!(
                r#"{{"version":1,"parity":true,"operation":"paeth","bit_depth":{},"sample_bytes":{},"shape":[{width},{height}],"stride":{width},"offset":1,"guard":{GUARD},"active_seed":"expected-xor-1","timed_work":"production-entry"}}"#,
                depth.bits(),
                size_of::<T>(),
            );
            case::<T, _>(
                selection,
                &label,
                &descriptor,
                table_source(backend, paeth_kernel(kernels, size)),
                input[..width + height]
                    .iter()
                    .copied()
                    .chain([corner.to_u16()]),
                (&reference, ()),
                |output| {
                    predict_intra_paeth_rect_into_with(
                        backend,
                        kernels,
                        depth,
                        size,
                        IntraPaethEdges::new(&left, &above, corner),
                        output,
                        width,
                    )
                    .unwrap();
                },
            );
        }

        if matches!((width, height), (8, 8) | (16, 16)) {
            smooth::<T>(selection, depth, size, &input);
        }

        if width == height {
            let colors: [u16; 8] = input[..8].try_into().unwrap();
            let map: Vec<_> = input[..n].iter().map(|p| (p & 7) as u8).collect();
            let mut reference = vec![GUARD; n + 2];
            for (sample, &index) in reference[1..=n].iter_mut().zip(&map) {
                *sample = colors[usize::from(index)];
            }
            let label = format!("recon/palette/{}bit/{width}x{height}", depth.bits());
            let descriptor = format!(
                r#"{{"version":1,"parity":true,"operation":"palette","bit_depth":{},"sample_bytes":{},"shape":[{width},{height}],"map_len":{n},"stride":{width},"offset":1,"guard":{GUARD},"active_seed":"expected-xor-1","timed_work":"production-entry"}}"#,
                depth.bits(),
                size_of::<T>(),
            );
            case::<T, _>(
                selection,
                &label,
                &descriptor,
                table_source(backend, palette_kernel(kernels, map.len())),
                colors.into_iter().chain(map.iter().map(|&x| u16::from(x))),
                (&reference, *map.iter().max().unwrap()),
                |output| {
                    predict_intra_palette_into_with(backend, kernels, &colors, &map, output)
                        .unwrap()
                },
            );
        }
    }
}

#[test]
#[ignore = "isolated kernel timing in release mode"]
fn kernel_timing_public_intra() {
    let selection = crate::kernel_backend::policy_and_backend();
    run::<u8>(selection, BitDepth::Eight);
    run::<u16>(selection, BitDepth::Ten);
}

fn frame_smooth<T: ReconSample>(
    (policy, resolved): (SimdPolicy, ResolvedBackend),
    depth: BitDepth,
) {
    use crate::{
        CurrentFrameWorkspace, DecodedFrameInfo, OutputIndex, PixelFormat, PlaneId, PlaneRect,
        PlaneSize,
    };

    let backend = resolved.backend();
    let size = IntraRectBlockSize::new(3, 3).unwrap();
    let plane = PlaneId::Y;
    let (w, h) = (16, 16);
    let extent = PlaneRect::new(0, 0, w, h).unwrap();
    let frame = DecodedFrameInfo::new(
        OutputIndex::new(0),
        depth,
        PixelFormat::Monochrome,
        PlaneSize::new(w, h).unwrap(),
        extent,
    )
    .unwrap();
    let input: Vec<_> = samples(w * h, depth)
        .into_iter()
        .map(|x| T::try_from_u16(x).unwrap())
        .collect();
    let at = |x, y| input[y * w + x];
    let bits = depth.bits();
    for (name, x, y, left, above, extend) in [
        ("frame_smooth", 4, 4, true, true, true),
        ("frame_smooth_clipped_halo", 8, 8, true, true, true),
        ("frame_smooth_fallback", 4, 0, true, false, false),
        ("frame_smooth_no_edges", 0, 0, false, false, false),
    ] {
        let request = IntraSmoothFrameRequest {
            size,
            mode: IntraSmoothMode::Smooth,
            above,
            left,
            above_right: extend,
            below_left: extend,
            bit_depth: depth,
        };
        let midpoint = 1 << (bits - 1);
        let sample = |value| T::try_from_u16(value).unwrap();
        let top = if above {
            at(x, y - 1)
        } else if left {
            at(x - 1, y)
        } else {
            sample(midpoint - 1)
        };
        let left_edge: [T; 9] = core::array::from_fn(|i| {
            if left {
                at(x - 1, y + if extend && y + i < h { i } else { i.min(7) })
            } else if above {
                top
            } else {
                sample(midpoint + 1)
            }
        });
        let above_edge: [T; 9] = core::array::from_fn(|i| {
            if above {
                at(x + if extend && x + i < w { i } else { i.min(7) }, y - 1)
            } else {
                top
            }
        });
        let edges = IntraSmoothEdges::new(&left_edge, &above_edge);
        let expected: Vec<_> = (0..64)
            .map(|i| {
                predict_smooth_sample(depth, size, request.mode, edges, i / 8, i % 8)
                    .unwrap()
                    .to_u16()
            })
            .collect();

        let mut state = CurrentFrameWorkspace::new(frame, sample(GUARD)).unwrap();
        state
            .write_rect_with(backend, plane, extent, &input, w)
            .unwrap();
        let different: Vec<_> = expected.iter().map(|&word| sample(word ^ 1)).collect();
        state
            .write_rect_with(
                backend,
                plane,
                PlaneRect::new(x, y, 8, 8).unwrap(),
                &different,
                8,
            )
            .unwrap();
        let stride = state.plane(plane).unwrap().stride_samples();
        let backing = state.samples(plane).unwrap();
        let reference: Vec<_> = backing
            .iter()
            .enumerate()
            .map(|(i, value)| {
                let (row, col) = (i / stride, i % stride);
                if (y..y + 8).contains(&row) && (x..x + 8).contains(&col) {
                    expected[(row - y) * 8 + col - x]
                } else {
                    value.to_u16()
                }
            })
            .collect();
        let label = format!("recon/{name}/{bits}bit/8x8");
        let descriptor = format!(
            r#"{{"version":1,"parity":true,"timed_work":"production-entry","mode":"Smooth","bit_depth":{bits},"shape":[8,8],"surface":[{w},{h}],"stride":{stride},"origin":[{x},{y}],"left":{left},"above":{above},"extend_edges":{extend},"guard":{GUARD},"initial":"reference-xor-1"}}"#,
        );
        let fixture = Fixture {
            workload_id: &label,
            descriptor: &descriptor,
            input_fingerprint: fingerprint(
                descriptor
                    .bytes()
                    .chain(backing.iter().flat_map(|x| x.to_u16().to_le_bytes())),
            ),
            requested_policy: policy.as_str(),
            resolved_backend: resolved.name(),
            implementation: "CurrentFrameWorkspace::predict_intra_smooth_in_frame_with",
            source: KernelSource::Composite,
            production_dispatch: true,
        };
        checked_case(
            &label,
            &fixture,
            &mut state,
            |state| {
                state
                    .predict_intra_smooth_in_frame_with(backend, plane, x, y, request)
                    .unwrap()
            },
            |state, written| {
                assert!(written);
                let actual = state.samples(plane).unwrap();
                assert_eq!(actual.len(), reference.len());
                for (i, (&got, &want)) in actual.iter().zip(&reference).enumerate() {
                    assert_eq!(got.to_u16(), want, "Check frame smooth sample {i}");
                }
            },
        );
    }
}

#[test]
#[ignore = "isolated kernel timing in release mode"]
fn kernel_timing_frame_smooth() {
    let selection = crate::kernel_backend::policy_and_backend();
    frame_smooth::<u8>(selection, BitDepth::Eight);
    frame_smooth::<u16>(selection, BitDepth::Ten);
}
