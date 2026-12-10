// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint, selected_case};
use std::hint::black_box;

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_small_ist() {
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let backend = resolved.backend();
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
            for (column, index) in STX_SCAN_ORDER_4X4.into_iter().enumerate() {
                let sum: i64 = IST_4X4_KERNEL[0][0]
                    .iter()
                    .zip(coefs)
                    .map(|(row, c)| i64::from(row[column]) * i64::from(c))
                    .sum();
                let rounded = (sum.abs() + 64) / 128 * sum.signum();
                expected[index] = (rounded as i32).clamp(-bound, bound - 1);
            }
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
