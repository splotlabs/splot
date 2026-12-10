// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use kernel_timing::{
    Fixture, KernelSource, checked_case, fingerprint, measure_case, selected_case, verify_case,
};

#[path = "flow/oracle.rs"]
mod oracle;

const DISTANCES: [i32; 2] = [-1, 1];
const STRIDE: usize = 64;
const STARTS: [usize; 2] = [0, STRIDE + 1];
type Selection = (SimdPolicy, ResolvedBackend);

pub(super) fn flow<T: ReconSample>(selection: Selection, depth: BitDepth) {
    let pixels = samples::<T>(depth);
    let words: Vec<_> = pixels.iter().map(|sample| sample.to_u16()).collect();
    let backend = selection.1.backend();
    for (w, h, unit) in [
        (8, 8, 4),
        (8, 8, 8),
        (16, 8, 8),
        (8, 16, 8),
        (16, 16, 8),
        (32, 32, 8),
    ] {
        let label = format!("optflow/{}/{w}x{h}/unit{unit}", depth.bits());
        if !selected_case(&label) {
            continue;
        }
        let tile = if w == 8 && h == 8 {
            if cfg!(target_arch = "x86_64") {
                "row-pairs"
            } else {
                "rows"
            }
        } else {
            "rolling-rows"
        };
        let isa = backend.kind().as_str();
        let implementation = format!("optflow.strided.{tile}-{unit}.{isa}");
        let descriptor = format!(
            r#"{{"version":1,"parity":true,"bit_depth":{},"shape":[{w},{h}],"unit":{unit},"seed":{SAMPLE_SEED},"stride":{STRIDE},"starts":{STARTS:?},"distances":{DISTANCES:?},"initial_state":"empty-reusable-scratch","pixels_per_call":{}}}"#,
            depth.bits(),
            w * h,
        );
        let fixture = Fixture {
            workload_id: &label,
            descriptor: &descriptor,
            input_fingerprint: fingerprint(words.iter().flat_map(|x| x.to_le_bytes())),
            requested_policy: selection.0.as_str(),
            resolved_backend: selection.1.name(),
            implementation: &implementation,
            source: KernelSource::Composite,
            production_dispatch: true,
        };
        let mut scratch = OptflowScratch::default();
        let mut run = |check: Option<&[[[i32; 2]; 2]]>| {
            let actual = derive_optflow_mv_deltas_into_with(
                backend,
                black_box([pixels.as_slice(); 2]),
                STARTS,
                STRIDE,
                [w, h],
                unit,
                depth,
                DISTANCES,
                &mut scratch,
            )
            .unwrap();
            if let Some(expected) = check {
                assert_eq!(actual, expected, "{label}");
            }
            black_box(actual);
        };
        if !verify_case(&label, &fixture, || {
            let expected =
                oracle::spec_deltas([&words; 2], STARTS, STRIDE, [w, h], unit, depth, DISTANCES);
            run(Some(&expected));
            run(Some(&expected));
        }) {
            measure_case(&label, Some(&fixture), || run(None));
        }
    }
    packed(selection, depth, &words);
}

fn packed((policy, resolved): Selection, depth: BitDepth, words: &[u16]) {
    let backend = resolved.backend();
    let rows = std::array::from_fn(|r| {
        std::array::from_fn(|y| std::array::from_fn(|x| words[(y + r) * STRIDE + x + r]))
    });
    for early in [false, true] {
        let suffix = if early { "-sad-only" } else { "" };
        let label = format!("optflow/{}/packed8{suffix}", depth.bits());
        if !selected_case(&label) {
            continue;
        }
        let mut pair = rows;
        let threshold = early.then_some(6);
        if early {
            pair[1] = rows[0];
            for row in &mut pair[1][..5] {
                row[0] ^= 1 << (depth.bits() - 8);
            }
        }
        let descriptor = format!(
            r#"{{"version":1,"parity":true,"bit_depth":{},"shape":[8,8],"packed":true,"threshold":{},"seed":{SAMPLE_SEED},"distances":{DISTANCES:?},"pixels_per_call":64}}"#,
            depth.bits(),
            if early { "6" } else { "null" },
        );
        let byte_input = depth == BitDepth::Eight;
        let isa = backend.kind().as_str();
        let (body, source) = if early {
            if byte_input && isa == "avx2" {
                ("byte-sad", KernelSource::NativeSimd(isa))
            } else if isa == "fallback" {
                ("lane-sad", KernelSource::Scalar)
            } else {
                ("lane-sad", KernelSource::GenericSimd(isa))
            }
        } else if cfg!(target_arch = "x86_64") {
            ("row-pairs-solve", KernelSource::Composite)
        } else {
            ("rows-solve", KernelSource::Composite)
        };
        let implementation = format!("optflow.packed8.{body}.{isa}");
        let fixture = Fixture {
            workload_id: &label,
            descriptor: &descriptor,
            input_fingerprint: fingerprint(
                pair.iter()
                    .flatten()
                    .flatten()
                    .flat_map(|x| x.to_le_bytes()),
            ),
            requested_policy: policy.as_str(),
            resolved_backend: resolved.name(),
            implementation: &implementation,
            source,
            production_dispatch: true,
        };
        let bytes = pair.map(|rows| rows.map(|row| u64::from_le_bytes(row.map(|x| x as u8))));
        let run = |threshold| {
            if byte_input {
                optflow_unit_8x8_u8_with(backend, black_box(bytes), DISTANCES, threshold)
            } else {
                optflow_unit_8x8_u16_with(backend, black_box(pair), depth, DISTANCES, threshold)
            }
            .unwrap()
        };
        let threshold = black_box(threshold);
        checked_case(
            &label,
            &fixture,
            &mut (),
            |_| run(threshold),
            |(), output| {
                let [a, b] = pair.each_ref().map(|rows| rows.as_flattened());
                let sad = a
                    .iter()
                    .zip(b)
                    .map(|(&x, &y)| u32::from(x.abs_diff(y)))
                    .sum::<u32>()
                    >> (depth.bits() - 8);
                let deltas = oracle::spec_deltas([a, b], [0; 2], 8, [8; 2], 8, depth, DISTANCES);
                if early {
                    assert_eq!(sad, 5);
                    assert_eq!(run(Some(5)), Some(deltas[0]), "{label}: threshold boundary");
                } else if depth == BitDepth::Ten {
                    assert_eq!(deltas[0], [[-2, -1], [2, 1]]);
                }
                assert_eq!(
                    output,
                    threshold.is_none_or(|t| sad >= t).then_some(deltas[0]),
                    "{label}"
                );
            },
        );
    }
}
