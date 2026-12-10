// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{
    LineFilter, LineSample, OVER_READ, PaddedEdge, bilinear_lanes_u16, bilinear_weights_u16,
    directional_shift, line_lanes, line_lanes_u16,
};
#[cfg(target_arch = "x86_64")]
use super::{full_line_avx2, pack_avx2_taps, short_avx2_line, short_line_avx2};
use crate::intra_directional_angle::{
    DR_INTRA_DERIVATIVE, IntraDirectionalAngle, oracle::one_sided_oracle, tests::fill_edge,
};
use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};
use crate::{BitDepth, IntraRectBlockSize, ReconSample};
use splot_core::simd::{ResolvedBackend, SimdPolicy};

fn lines<T: ReconSample + LineSample>(
    (policy, resolved): (SimdPolicy, ResolvedBackend),
    depth: BitDepth,
) {
    let backend = resolved.backend();
    let isa = backend.kind().as_str();
    let angle = IntraDirectionalAngle::D67;
    let size = IntraRectBlockSize::new(5, 4).unwrap();
    // Use the first D67 row. The shorter spans use prefixes of this same line.
    let index = i32::from(DR_INTRA_DERIVATIVE[usize::from(angle.p_angle())]);
    let shift = directional_shift(index);
    let base = (index >> 6) as usize;
    let (bits, max, guard) = (depth.bits(), depth.max_sample(), 165);
    for (name, filter) in [
        ("bilinear", LineFilter::Bilinear),
        ("idif", LineFilter::Idif),
    ] {
        let idif = filter == LineFilter::Idif;
        let taps = filter.taps(shift).unwrap();
        let mut seed = 0x9e37_79b9_7f4a_7c15;
        let edge_len = size.width() + size.height() + 4 * usize::from(idif);
        let edge: Vec<T> = fill_edge(edge_len, max, 3, &mut seed)
            .into_iter()
            .map(|x| T::try_from_u16(x).unwrap())
            .collect();
        let padded = PaddedEdge::new(&edge, usize::from(!idif), max).unwrap();
        let first = base + usize::from(idif);
        let expected = one_sided_oracle(depth, size, angle, &edge, idif, 0);
        for len in [13, 16, 24, 32] {
            let window = &padded.samples[first..first + len + OVER_READ];
            let mut reference = vec![guard; len + 2];
            reference[1..=len].copy_from_slice(&expected[..len]);
            let mut initial = reference.clone();
            for out in &mut initial[1..=len] {
                *out ^= 1;
            }
            let initial: Vec<T> = initial
                .into_iter()
                .map(|x| T::try_from_u16(x).unwrap())
                .collect();
            let reference: Vec<T> = reference
                .into_iter()
                .map(|x| T::try_from_u16(x).unwrap())
                .collect();
            let workload = format!("recon/directional-line/{bits}bit/{name}/{len}");
            let descriptor = format!(
                r#"{{"version":1,"parity":true,"bit_depth":{bits},"sample_bytes":{},"angle":67,"filter":"{name}","phase":{shift},"taps":{taps:?},"window_samples":{},"output_samples":{len},"output_offset":1,"guard":{guard},"initial":"reference-xor-1","pixels_per_call":{len}}}"#,
                size_of::<T>(),
                window.len(),
            );
            let input_fingerprint = fingerprint(
                window
                    .iter()
                    .chain(&initial)
                    .flat_map(|x| x.to_u16().to_le_bytes())
                    .chain(taps.map(|tap| tap as u8)),
            );
            macro_rules! register {
                ($variant:literal, $implementation:expr, $source:expr, $initial:expr, $reference:expr, $run:expr) => {
                    checked_case(
                        &format!("{workload}/{}", $variant),
                        &Fixture {
                            workload_id: &workload,
                            descriptor: &descriptor,
                            input_fingerprint,
                            requested_policy: policy.as_str(),
                            resolved_backend: resolved.name(),
                            implementation: $implementation,
                            source: $source,
                            production_dispatch: false,
                        },
                        $initial.to_vec().as_mut_slice(),
                        $run,
                        |out, ()| assert_eq!(out, $reference),
                    )
                };
            }
            let generic = KernelSource::generic(isa);
            if let Some(window) = T::u8_slice(window) {
                let initial = T::u8_slice(&initial).unwrap();
                let reference = T::u8_slice(&reference).unwrap();
                splot_core::with_simd!(backend, simd => {
                    register!("generic", &format!("directional.line-lanes.u8.{isa}"),
                        generic, initial, reference, |out| line_lanes(simd, window, taps, &mut out[1..=len]));
                });
                #[cfg(target_arch = "x86_64")]
                if let Some(token) = backend.avx2_token() {
                    let [pair01, pair23] = pack_avx2_taps(taps);
                    let source = KernelSource::NativeSimd("avx2");
                    if short_avx2_line(len) {
                        register!(
                            "avx2",
                            "directional.short-line.avx2",
                            source,
                            initial,
                            reference,
                            |out| {
                                short_line_avx2(token, window, pair01, pair23, &mut out[1..=len]);
                            }
                        );
                    } else {
                        register!(
                            "avx2",
                            "directional.full-line.avx2",
                            source,
                            initial,
                            reference,
                            |out| {
                                full_line_avx2(token, window, pair01, pair23, &mut out[1..=len]);
                            }
                        );
                    }
                }
            } else {
                let window = T::u16_slice(window).unwrap();
                let initial = T::u16_slice(&initial).unwrap();
                let reference = T::u16_slice(&reference).unwrap();
                splot_core::with_simd!(backend, simd => {
                    if idif {
                        register!("generic", &format!("directional.line-lanes.u16.{isa}"),
                            generic, initial, reference,
                            |out| line_lanes_u16(simd, window, taps, max, &mut out[1..=len]));
                    } else {
                        let weights = bilinear_weights_u16(taps);
                        register!("generic", &format!("directional.bilinear-lanes.u16.{isa}"),
                            generic, initial, reference,
                            |out| bilinear_lanes_u16(simd, window, weights, &mut out[1..=len]));
                    }
                });
            }
        }
    }
}

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_directional_line() {
    let selection = crate::kernel_backend::policy_and_backend();
    lines::<u8>(selection, BitDepth::Eight);
    lines::<u16>(selection, BitDepth::Ten);
}
