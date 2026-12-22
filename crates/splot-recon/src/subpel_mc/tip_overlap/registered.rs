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
    let generic = if isa == "avx2" {
        format!("tip.word-blend.doubling-multiply-high.{isa}")
    } else {
        format!("tip.word-blend.pairwise-dot.{isa}")
    };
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
            word_blend_rows(top, bottom, black_box(PHASE)).to_array()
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
