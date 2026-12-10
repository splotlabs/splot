// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{palette_kernel, *};
use crate::intra_basic::{IntraPaethEdges, paeth_kernel, predict_intra_paeth_rect_into_with};
#[cfg(target_arch = "x86_64")]
use crate::intra_smooth::smooth_avx2_token;
use crate::intra_smooth::{
    IntraSmoothEdges, IntraSmoothMode, predict_intra_smooth_rect_into_with, predict_smooth_sample,
};
use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};
use crate::wide_kernels::PredictionKernel;
use splot_core::simd::{ResolvedBackend, SimdPolicy};

const GUARD: u16 = 165;

fn table_source(kernel: PredictionKernel) -> (&'static str, KernelSource<'static>) {
    #[cfg(not(target_arch = "x86_64"))]
    {
        let PredictionKernel::Generic(backend) = kernel;
        ("fearless", KernelSource::generic(backend.kind().as_str()))
    }
    #[cfg(target_arch = "x86_64")]
    match kernel {
        PredictionKernel::Generic(backend) => {
            ("fearless", KernelSource::generic(backend.kind().as_str()))
        }
        PredictionKernel::Wide(_) => ("wide-table", KernelSource::NativeSimd("avx512")),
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
                .unwrap()
            },
        );
    }
}

fn run<T: ReconSample>(selection @ (_, resolved): (SimdPolicy, ResolvedBackend), depth: BitDepth) {
    let backend = resolved.backend();
    let kernels = KernelSelection::of(resolved);
    for (width, height) in [(8usize, 8usize), (16, 16), (32, 16), (4, 4)] {
        let n = width * height;
        let size = IntraRectBlockSize::new(width.ilog2() as u8, height.ilog2() as u8).unwrap();
        let mut seed = 0x9835_67abu32;
        let input: Vec<_> = (0..n + 16)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 16) as u16 & depth.max_sample()
            })
            .collect();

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
                table_source(paeth_kernel(backend, kernels, size)),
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
                    .unwrap()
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
            for (sample, &index) in reference[1..n + 1].iter_mut().zip(&map) {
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
                table_source(palette_kernel(backend, kernels, map.len())),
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
