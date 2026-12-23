// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Isolated reconstruction throughput fixtures. Run in release mode with one test thread.
#![cfg(test)]

#[path = "../../../tests/perf/kernel_backend.rs"]
mod common;
#[path = "../../../tests/perf/kernel_timing.rs"]
mod kernel_timing;

use std::hint::black_box;

use kernel_timing::{Fixture, KernelSource, checked_case, fingerprint, selected_case};
use splot_core::simd::SimdBackend;
use splot_recon::*;

fn samples<T: ReconSample>(len: usize, depth: BitDepth) -> Vec<T> {
    let mut state = 0x9835_67abu32;
    (0..len)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            T::try_from_u16((state >> 16) as u16 & depth.max_sample()).unwrap()
        })
        .collect()
}

fn mk_fixture<'a>(
    (policy, host): (splot_core::simd::SimdPolicy, SimdBackend),
    workload_id: &'a str,
    descriptor: &'a str,
    input_fingerprint: u64,
    implementation: &'a str,
    source: KernelSource<'a>,
) -> Fixture<'a> {
    Fixture {
        workload_id,
        descriptor,
        input_fingerprint,
        requested_policy: policy.as_str(),
        resolved_backend: host.name(),
        implementation,
        source,
        production_dispatch: true,
    }
}

fn run_case<T: ReconSample + SummedSample>(
    sel @ (_, host): (splot_core::simd::SimdPolicy, SimdBackend),
    depth: BitDepth,
) {
    let (backend, bits, max) = (host.without_avx512(), depth.bits(), depth.max_sample());
    let kind = backend.kind().as_str();
    let input = samples::<T>(256, depth);
    let label = format!("recon/sum/{bits}bit/16x16");
    if selected_case(&label) {
        let desc = format!(
            r#"{{"version":1,"parity":true,"bit_depth":{bits},"samples":256,"every_second":false}}"#
        );
        let imp = format!("sample.sum.{kind}");
        let fp = fingerprint(input.iter().flat_map(|s| s.to_u16().to_le_bytes()));
        let source = match kind {
            "avx2" if size_of::<T>() == 2 => KernelSource::NativeSimd("avx2"),
            isa => KernelSource::generic(isa),
        };
        let fix = mk_fixture(sel, &label, &desc, fp, &imp, source);
        let mut sum = 0u32;
        checked_case(
            &label,
            &fix,
            &mut sum,
            |out| *out = black_box(sum_samples_with(backend, black_box(&input), false)),
            |out, ()| {
                assert_eq!(
                    *out,
                    input.iter().map(|&v| u32::from(v.to_u16())).sum::<u32>()
                );
            },
        );
    }
    let residual: Vec<i32> = input.iter().map(|v| i32::from(v.to_u16()) - 128).collect();
    let label = format!("recon/add_residual/{bits}bit/16x16");
    if selected_case(&label) {
        let desc = format!(
            r#"{{"version":2,"parity":true,"bit_depth":{bits},"samples":256,"writes_prediction":true}}"#
        );
        let is_u8 = T::u8_slice(&input).is_some();
        let imp = format!(
            "residual.add.{}.{kind}",
            if is_u8 { "bytes" } else { "words" }
        );
        let fp = fingerprint(
            input
                .iter()
                .flat_map(|s| s.to_u16().to_le_bytes())
                .chain(residual.iter().flat_map(|v| v.to_le_bytes())),
        );
        let src = if is_u8 {
            KernelSource::Composite
        } else if kind == "avx2" {
            KernelSource::NativeSimd("avx2")
        } else {
            KernelSource::generic(kind)
        };
        let fix = mk_fixture(sel, &label, &desc, fp, &imp, src);
        let (plane, visible) = (
            PlaneSize::new(16, 16).unwrap(),
            PlaneRect::new(0, 0, 16, 16).unwrap(),
        );
        let info = DecodedFrameInfo::new(
            OutputIndex::new(0),
            depth,
            PixelFormat::Monochrome,
            plane,
            visible,
        );
        let mut frame = CurrentFrameWorkspace::new(info.unwrap(), T::default()).unwrap();
        let size = IntraRectBlockSize::new(4, 4).unwrap();
        let luma = PlaneId::Y;
        checked_case(
            &label,
            &fix,
            &mut frame,
            |frame| {
                let mut surface = CurrentFrameSurface::Frame(frame);
                (surface.write_rect_block_with(backend, luma, 0, 0, size, black_box(&input)))
                    .unwrap();
                (surface.add_residual_rect_block_with(
                    backend,
                    luma,
                    0,
                    0,
                    size,
                    black_box(&residual),
                ))
                .unwrap();
            },
            |frame, ()| {
                for (i, (sample, change)) in input.iter().zip(&residual).enumerate() {
                    let want = (i32::from(sample.to_u16()) + change).clamp(0, i32::from(max));
                    let got = frame.reconstructed_sample(luma, i % 16, i / 16).unwrap();
                    assert_eq!(i32::from(got.to_u16()), want);
                }
            },
        );
    }
}

#[test]
#[ignore = "isolated kernel timing"]
fn reconstruction_filters() {
    let sel = common::policy_and_backend();
    run_case::<u8>(sel, BitDepth::Eight);
    run_case::<u16>(sel, BitDepth::Ten);
}
