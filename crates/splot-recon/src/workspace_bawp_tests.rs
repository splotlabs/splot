// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use std::hint::black_box;

#[cfg(target_arch = "x86_64")]
use super::{BawpByteRows, apply_bawp_avx2};
#[cfg(target_arch = "aarch64")]
use super::{BawpByteRows, apply_bawp_neon};
use super::{BawpKernel, ReconSample, apply_bawp_simd};
use crate::BitDepth;
use crate::kernel_backend::policy_and_backend;
use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};
use splot_core::simd::{SimdBackend, SimdPolicy};

fn check<T: ReconSample>(
    label: &str,
    fixture: &Fixture<'_>,
    [initial, expected]: [&[T]; 2],
    span: usize,
    mut run: impl FnMut(&mut [T]),
) {
    let mut output = vec![initial[0]; initial.len()];
    checked_case(
        label,
        fixture,
        &mut output,
        |output| {
            black_box(&mut *output).copy_from_slice(black_box(initial)); // splot-copy-ok: Restore the same BAWP input for each timed call.
            run(&mut output[1..=span]);
        },
        |output, ()| {
            assert!(
                output
                    .iter()
                    .zip(expected)
                    .all(|(got, want)| got.to_u16() == want.to_u16()),
                "Check BAWP output and guards for {label}"
            );
        },
    );
}

fn workloads<T: ReconSample>((policy, resolved): (SimdPolicy, SimdBackend), depth: BitDepth) {
    let backend = resolved.without_avx512();
    let max = i32::from(depth.max_sample());
    let (alpha, beta) = (200, 12_800);
    let guard = T::try_from_u16(165).unwrap();
    for (width, height) in [(16, 16), (4, 4), (8, 8), (8, 7)] {
        let stride = width + 3;
        let workload = format!("recon/bawp/{}bit/{width}x{height}", depth.bits());
        let mut seed = 0x9835_67abu32;
        let mut original = vec![guard; stride * height + 2];
        for row in original[1..].chunks_exact_mut(stride) {
            for sample in &mut row[..width] {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                *sample = T::try_from_u16((seed >> 16) as u16 & depth.max_sample()).unwrap();
            }
        }
        let mut expected = original.clone();
        for row in expected[1..].chunks_exact_mut(stride) {
            for sample in &mut row[..width] {
                let value = (i32::from(sample.to_u16()) * i32::from(alpha) + beta) >> 8;
                *sample = T::try_from_u16(value.clamp(0, max) as u16).unwrap();
            }
        }
        let descriptor = format!(
            r#"{{"version":1,"parity":true,"operation":"bawp","shape":[{width},{height}],"bit_depth":{},"sample_bytes":{},"stride":{stride},"offset":1,"guard":165,"timed_work":"bound-row-kernel","reset":"copy-original","alpha":{alpha},"beta":{beta}}}"#,
            depth.bits(),
            size_of::<T>()
        );
        let input_fingerprint = fingerprint(
            descriptor
                .bytes()
                .chain(original.iter().flat_map(|x| x.to_u16().to_le_bytes())),
        );
        let generic_id = format!("bawp.fearless.{}", backend.kind());
        let generic = Fixture {
            workload_id: &workload,
            descriptor: &descriptor,
            input_fingerprint,
            requested_policy: policy.as_str(),
            resolved_backend: resolved.name(),
            implementation: &generic_id,
            source: KernelSource::generic(backend.kind().as_str()),
            production_dispatch: false,
        };
        let span = (height - 1) * stride + width;
        let generic_only = BawpKernel::Generic(backend);
        let selected = BawpKernel::select::<T>(backend, width, height, max);
        let measure = |label: &str, kernel, fixture: &Fixture<'_>| {
            with_bawp_kernel!(kernel, apply => {
                check(label, fixture, [&original, &expected], span, |rows| {
                    apply(rows, (stride, width), (alpha, beta, max)).unwrap();
                });
            });
        };
        match selected {
            BawpKernel::Generic(_) => measure(&workload, generic_only, &generic),
            #[cfg(target_arch = "x86_64")]
            BawpKernel::Avx2(_, kind) => {
                let implementation = match kind {
                    BawpByteRows::Four => "bawp.packed4.avx2",
                    BawpByteRows::Eight => "bawp.packed8.avx2",
                    BawpByteRows::Wide => "bawp.rows.avx2",
                };
                let native = Fixture {
                    implementation,
                    source: KernelSource::NativeSimd("avx2"),
                    ..generic
                };
                measure(&workload, selected, &native);
                measure(&format!("{workload}/generic"), generic_only, &generic);
            }
            #[cfg(target_arch = "aarch64")]
            BawpKernel::Neon(_, kind) => {
                let implementation = match kind {
                    BawpByteRows::Four => "bawp.packed4.neon",
                    BawpByteRows::Eight => "bawp.packed8.neon",
                    BawpByteRows::Wide => "bawp.rows.neon",
                };
                let native = Fixture {
                    implementation,
                    source: KernelSource::NativeSimd("neon"),
                    ..generic
                };
                measure(&workload, selected, &native);
                measure(&format!("{workload}/generic"), generic_only, &generic);
            }
        }
    }
}

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_bawp() {
    let selection = policy_and_backend();
    workloads::<u8>(selection, BitDepth::Eight);
    workloads::<u16>(selection, BitDepth::Ten);
}
