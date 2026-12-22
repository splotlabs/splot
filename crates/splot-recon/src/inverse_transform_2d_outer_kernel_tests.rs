// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint, selected_case};
use std::hint::black_box;

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_idtx_prefix() {
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let backend = resolved.without_avx512();
    let isa = backend.kind().as_str();
    let guard = i32::MIN;
    for (w, h) in [(4, 8), (16, 8)] {
        let count = w * 3;
        let coefs: Vec<i32> = (0..count).map(|i| (i * 43 % 251) as i32 - 125).collect();
        for (name, direction) in [
            ("shift", None),
            ("horizontal", Some(DpcmDirection::Horizontal)),
            ("vertical", Some(DpcmDirection::Vertical)),
        ] {
            let label = format!("transform/lossless/{w}x{h}/idtx-prefix-{name}");
            if !selected_case(&label) {
                continue;
            }
            let mut out = vec![guard; w * h + 2];
            let desc = format!(
                r#"{{"version":1,"parity":true,"shape":[{w},{h}],"coefficient_count":{count},"rows_in_prefix":3,"shift":3,"dpcm":"{name}","input_type":"i32","destination_offset":1,"guard":{guard},"pixels_per_call":{},"blocks_per_call":1}}"#,
                w * h
            );
            let implementation = format!("transform.idtx-lanes.{isa}");
            let fixture = Fixture {
                workload_id: &label,
                descriptor: &desc,
                input_fingerprint: fingerprint(coefs.iter().flat_map(|x| x.to_le_bytes())),
                implementation: &implementation,
                source: KernelSource::generic(isa),
                requested_policy: policy.as_str(),
                resolved_backend: resolved.name(),
                production_dispatch: false,
            };
            let verify = |out: &[i32], ()| {
                let mut expected = vec![guard; out.len()];
                for i in 0..w * h {
                    let previous = match direction {
                        Some(DpcmDirection::Horizontal) if i % w != 0 => expected[i],
                        Some(DpcmDirection::Vertical) if i >= w => expected[i + 1 - w],
                        _ => 0,
                    };
                    expected[i + 1] = previous + (coefs.get(i).copied().unwrap_or(0) >> 3);
                }
                assert_eq!(out, expected, "{label}");
            };
            splot_core::with_simd!(backend, simd => checked_case(
                &label,
                &fixture,
                &mut out[..],
                |out| idtx_lanes(simd, black_box(&coefs), &mut out[1..=w * h], w, 3, direction),
                verify,
            ));
        }
    }
}
