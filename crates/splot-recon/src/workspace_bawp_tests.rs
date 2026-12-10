// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use std::hint::black_box;

#[cfg(target_arch = "x86_64")]
use super::BawpByteRows;
use super::{BawpKernel, ReconSample};
use crate::BitDepth;
use crate::kernel_backend::policy_and_backend;
use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};
use splot_core::simd::{ResolvedBackend, SimdPolicy};

fn workloads<T: ReconSample>((policy, resolved): (SimdPolicy, ResolvedBackend), depth: BitDepth) {
    let backend = resolved.backend();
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
        let selected = BawpKernel::select::<T>(backend, width, height, max);
        let run = |label: &str, kernel| {
            let (route, source) = match kernel {
                BawpKernel::Generic(simd) => (
                    format!("bawp.fearless.{}", simd.kind()),
                    KernelSource::GenericSimd(simd.kind().as_str()),
                ),
                #[cfg(target_arch = "x86_64")]
                BawpKernel::Avx2(_, kind) => {
                    let route = match kind {
                        BawpByteRows::Four => "bawp.packed4.avx2",
                        BawpByteRows::Eight => "bawp.packed8.avx2",
                        BawpByteRows::Wide => "bawp.rows.avx2",
                    };
                    (route.to_owned(), KernelSource::NativeSimd("avx2"))
                }
            };
            let fixture = Fixture {
                workload_id: &workload,
                descriptor: &descriptor,
                input_fingerprint,
                requested_policy: policy.as_str(),
                resolved_backend: resolved.name(),
                implementation: &route,
                source,
                production_dispatch: false,
            };
            let mut output = original.clone();
            checked_case(
                label,
                &fixture,
                &mut output,
                |output| {
                    black_box(&mut *output).copy_from_slice(black_box(&original));
                    kernel
                        .apply(
                            &mut output[1..1 + stride * height],
                            (stride, width),
                            (alpha, beta, max),
                        )
                        .unwrap();
                },
                |output, ()| {
                    assert!(
                        output
                            .iter()
                            .zip(&expected)
                            .all(|(got, want)| got.to_u16() == want.to_u16()),
                        "Check BAWP output and guards for {label}"
                    );
                },
            );
        };
        run(&workload, selected);
        #[cfg(target_arch = "x86_64")]
        if matches!(selected, BawpKernel::Avx2(..)) {
            run(&format!("{workload}/generic"), BawpKernel::Generic(backend));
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
