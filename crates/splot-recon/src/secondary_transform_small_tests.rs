// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint, selected_case};
use std::hint::black_box;

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_small_ist() {
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let backend = resolved.without_avx512();
    let isa = backend.kind().as_str();
    let bound = 1 << 17;
    for (name, scale) in [("packed", 1), ("wide", 67)] {
        let label = format!("ist/10/4x4/direct-{name}");
        if !selected_case(&label) {
            continue;
        }
        let coefs = [630, -814, 0, 715, -532, 21, 0, -15].map(|v| v * scale);
        let wide = coefs.iter().any(|&v| i16::try_from(v).is_err());
        let layout = format!(
            r#"{{"version":1,"parity":true,"shape":[4,4],"bit_depth":10,"coefficient_count":8,"kernel":0,"secondary_tx_type":1,"wide":{wide},"bound":{bound},"outputs_per_call":16,"blocks_per_call":1}}"#
        );
        let implementation = format!("ist.4x4.{name}.{isa}");
        let fixture = Fixture {
            workload_id: &label,
            descriptor: &layout,
            input_fingerprint: fingerprint(coefs.iter().flat_map(|x: &i32| x.to_le_bytes())),
            implementation: &implementation,
            source: KernelSource::generic(isa),
            requested_policy: policy.as_str(),
            resolved_backend: resolved.name(),
            production_dispatch: false,
        };
        let verify = |(): &(), result| {
            let mut expected = [0; IST_4X4_WIDTH];
            let params = SecondaryInverseTransform {
                w: 4,
                h: 4,
                n: coefs.len(),
                kernel: 0,
                sec_tx_type: 1,
                primary_scan_class: TransformClass::TwoD,
                transpose: false,
                bit_depth: BitDepth::Ten,
            };
            reference::inverse(&params, &coefs, &mut expected);
            assert_eq!(result, expected, "{label}");
        };
        splot_core::with_simd!(backend, simd => checked_case(
            &label,
            &fixture,
            &mut (),
            |()| ist_4x4_simd(simd, 0, 0, black_box(&coefs), wide, bound),
            verify,
        ));
    }
}

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_ist_inputs() {
    let (policy, backend) = crate::kernel_backend::policy_and_backend();
    let isa = backend.without_avx512().kind().as_str();
    let mut state = 0x531d_72c0_3093;
    let input: [i32; 128] = core::array::from_fn(|i| match i % 13 {
        0 => -711,
        1 => i32::MIN,
        2 => i32::MAX,
        3 => 0,
        _ => (crate::lcg_next(&mut state) as i32 - (1 << 30)) >> 13,
    });
    for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
        let bits = bit_depth.bits();
        for (w, h, n, prefix) in [
            (4, 4, 8, 0),
            (4, 4, 8, 1),
            (4, 4, 8, 7),
            (4, 4, 8, 8),
            (8, 8, 9, 9),
            (8, 8, 20, 13),
            (8, 8, 20, 20),
            (16, 8, 32, 31),
            (16, 8, 32, 32),
        ] {
            let params = SecondaryInverseTransform {
                w,
                h,
                n,
                kernel: 0,
                sec_tx_type: 1,
                bit_depth,
                primary_scan_class: TransformClass::TwoD,
                transpose: false,
            };
            let scan = (0..w + h - 1).flat_map(|diagonal: usize| {
                (diagonal.saturating_sub(w - 1)..=diagonal.min(h - 1))
                    .rev()
                    .map(move |row| row * w + (diagonal - row))
            });
            for ordered in [false, true] {
                let (mode, coded) = if ordered {
                    ("scan", prefix)
                } else {
                    ("raster", if prefix == n { w * h } else { prefix })
                };
                let label = format!("ist/{bits}/inputs/{mode}/{w}x{h}/n{n}/coded{coded}");
                if !selected_case(&label) {
                    continue;
                }
                let values = &input[..coded];
                let quant = if ordered {
                    SecondaryQuant::Scan(values)
                } else {
                    SecondaryQuant::Raster(values)
                };
                let descriptor = format!(
                    r#"{{"version":1,"parity":true,"shape":[{w},{h}],"bit_depth":{bits},"coefficient_count":{n},"coded":{coded},"order":"{mode}","class":"TwoD","quantizers":[1633,2402,8],"blocks_per_call":1}}"#
                );
                let fixture = Fixture {
                    workload_id: &label,
                    descriptor: &descriptor,
                    input_fingerprint: fingerprint(values.iter().flat_map(|x| x.to_le_bytes())),
                    implementation: &format!("ist.inputs.{mode}.{isa}"),
                    source: KernelSource::generic(isa),
                    requested_policy: policy.as_str(),
                    resolved_backend: backend.name(),
                    production_dispatch: true,
                };
                let mut expected = [0; IST_8X8_HEIGHT];
                for (i, pos) in scan.clone().take(n).enumerate() {
                    let index = if ordered { i } else { pos };
                    let x = values.get(index).copied().unwrap_or(0);
                    let q = if i == 0 { 1633 } else { 2402 };
                    expected[i] = crate::dequant_process::dequant_coefficient(x, q, 8, bit_depth);
                }
                checked_case(
                    &label,
                    &fixture,
                    &mut (),
                    |()| {
                        dequantized_inputs_with(
                            black_box(backend),
                            black_box(quant),
                            black_box((1633, 2402, 8)),
                            black_box(&params),
                            w * h,
                        )
                        .unwrap()
                    },
                    |(): &(), result| assert_eq!(result, expected, "{label}"),
                );
            }
        }
    }
}
