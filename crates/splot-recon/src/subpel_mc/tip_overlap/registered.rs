// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};
use std::hint::black_box;

const PHASE: u16 = 11;
const ROWS: [[u16; 8]; 2] = [
    [0, 16368, 61, 1103, 5600, 10347, 272, 4363],
    [16368, 0, 61, 1104, 10347, 5600, 273, 4360],
];

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_tip_word_blend() {
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let backend = resolved.without_avx512();
    let isa = backend.kind().as_str();
    let generic = format!("tip.word-blend.multiply-high.{isa}");
    let fixture = Fixture {
        workload_id: "tip/10/blend-prepared-rows/direct",
        descriptor: r#"{"version":1,"parity":true,"bit_depth":10,"shape":[8,1],"phase":11,"input":"two-q4-rows","pixels_per_call":8}"#,
        input_fingerprint: fingerprint(ROWS.into_iter().flatten().flat_map(u16::to_le_bytes)),
        requested_policy: policy.as_str(),
        resolved_backend: resolved.name(),
        implementation: &generic,
        source: KernelSource::generic(isa),
        production_dispatch: false,
    };
    let check = |(): &(), output: [u16; 8]| {
        let expected = core::array::from_fn(|i| {
            let [top, bottom] = ROWS.map(|row| u32::from(row[i]));
            ((top * u32::from(16 - PHASE) + bottom * u32::from(PHASE) + 128) / 256) as u16
        });
        assert_eq!(output, expected);
    };
    splot_core::with_simd!(backend, simd => {
        checked_case("tip/10/blend-prepared-rows/direct-generic", &fixture, &mut (), |()| {
            let [top, bottom] = black_box(ROWS).map(|row| u16x8::load_array(simd, row));
            blend_words8(top, bottom, black_box(PHASE)).to_array()
        }, check);
    });
    #[cfg(target_arch = "aarch64")]
    if let Some(neon) = backend.neon_token() {
        let fixture = Fixture {
            implementation: "tip.word-blend.doubling-multiply-high.neon",
            source: KernelSource::NativeSimd("neon"),
            ..fixture
        };
        checked_case(
            "tip/10/blend-prepared-rows/direct-neon",
            &fixture,
            &mut (),
            |()| {
                let [top, bottom] = black_box(ROWS);
                neon_blend_rows(neon, top, bottom, black_box(PHASE))
            },
            check,
        );
    }
}

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_tip_centre() {
    let (policy, backend) = crate::kernel_backend::policy_and_backend();
    let isa = backend.without_avx512().kind().as_str();
    let samples: [u16; 13 * 16] = core::array::from_fn(|i| (i as u16 * 41 + 127) & 1023);
    let view = PlaneSlice::from_strided(&samples, 16, 13, 13).unwrap();
    let plane = SearchPlane::new(&view, [12, 12]);
    for (h, v) in [(0, 0), (11, 13)] {
        let id = format!("tip/10/centre-12x12/{h}-{v}");
        let fixture = Fixture {
            workload_id: &id,
            descriptor: &format!(
                r#"{{"version":1,"parity":true,"bit_depth":10,"shape":[12,12],"phase":[{h},{v}],"stride":16,"reuse":false,"pixels_per_call":144}}"#
            ),
            input_fingerprint: fingerprint(samples.into_iter().flat_map(u16::to_le_bytes)),
            requested_policy: policy.as_str(),
            resolved_backend: backend.name(),
            implementation: &format!("tip.centre.{isa}"),
            source: KernelSource::generic(isa),
            production_dispatch: true,
        };
        let mut carry = BilinearOverlapCarry::default();
        checked_case(
            &id,
            &fixture,
            &mut [u16::MAX; 256],
            |out| {
                refinemv_window_centre_with(
                    backend,
                    black_box(&plane),
                    black_box([h - 32, v - 32]),
                    out,
                    &mut carry,
                )
            },
            |out, ok| {
                assert!(ok);
                let mut expected = [u16::MAX; 256];
                let row =
                    |i: usize| i32::from(samples[i]) * (16 - h) + i32::from(samples[i + 1]) * h;
                for y in 0..12 {
                    for x in 0..12 {
                        let i = 16 * y + x;
                        expected[34 + i] =
                            ((row(i) * (16 - v) + row(i + 16) * v + 128) >> 8) as u16;
                    }
                }
                assert_eq!(out, &expected);
            },
        );
    }
}
