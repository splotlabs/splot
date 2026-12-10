// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use kernel_timing::{fingerprint, selected_case};

const DISTANCES: [i32; 2] = [-1, 1];

pub(super) fn flow<T: ReconSample>(backend: SimdBackend, depth: BitDepth) {
    let pixels = samples::<T>(depth);
    let words: Vec<_> = pixels.iter().map(|sample| sample.to_u16()).collect();
    for (size, unit) in [(8, 4), (8, 8), (16, 8), (32, 8)] {
        let label = format!("optflow/{}/{size}x{size}/unit{unit}", depth.bits());
        if !selected_case(&label) {
            continue;
        }
        let descriptor = format!(
            r#"{{"version":1,"parity":true,"bit_depth":{},"shape":[{size},{size}],"unit":{unit},"seed":{SAMPLE_SEED},"stride":64,"starts":[0,65],"distances":[-1,1],"pixels_per_call":{}}}"#,
            depth.bits(),
            size * size,
        );
        let mut scratch = OptflowScratch::default();
        let implementation = optflow_strided_fixture_paths(
            backend,
            [pixels.as_slice(); 2],
            [0, 65],
            64,
            [size, size],
            unit,
            depth,
            DISTANCES,
        )
        .unwrap();
        checked_motion(
            &label,
            &descriptor,
            fingerprint(words.iter().flat_map(|x| x.to_le_bytes())),
            &implementation,
            &mut scratch,
            |scratch| {
                black_box(
                    derive_optflow_mv_deltas_into_with(
                        backend,
                        black_box([pixels.as_slice(); 2]),
                        [0, 65],
                        64,
                        [size, size],
                        unit,
                        depth,
                        DISTANCES,
                        scratch,
                    )
                    .unwrap(),
                );
            },
            |scratch| {
                assert_eq!(
                    optflow_scratch_deltas(scratch),
                    reference_optflow_deltas(
                        [&words; 2],
                        [0, 65],
                        64,
                        [size, size],
                        unit,
                        depth,
                        DISTANCES,
                    )
                    .unwrap()
                );
            },
        );
    }
    let rows = std::array::from_fn(|r| {
        std::array::from_fn(|y| std::array::from_fn(|x| words[(y + r) * 64 + x + r]))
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
            r#"{{"version":1,"parity":true,"bit_depth":{},"shape":[8,8],"packed":true,"threshold":{},"seed":{SAMPLE_SEED},"distances":[-1,1],"pixels_per_call":64}}"#,
            depth.bits(),
            if early { "6" } else { "null" },
        );
        let implementation =
            optflow_packed_fixture_paths(backend, pair, depth, DISTANCES, threshold).unwrap();
        let bytes = pair.map(|rows| rows.map(|row| u64::from_le_bytes(row.map(|x| x as u8))));
        let run = |threshold| {
            if depth == BitDepth::Eight {
                optflow_unit_8x8_u8_with(backend, black_box(bytes), DISTANCES, black_box(threshold))
            } else {
                optflow_unit_8x8_u16_with(
                    backend,
                    black_box(pair),
                    depth,
                    DISTANCES,
                    black_box(threshold),
                )
            }
            .unwrap()
        };
        let mut output = None;
        checked_motion(
            &label,
            &descriptor,
            fingerprint(
                pair.iter()
                    .flatten()
                    .flatten()
                    .flat_map(|x| x.to_le_bytes()),
            ),
            &implementation,
            &mut output,
            |output| {
                *output = black_box(run(threshold));
            },
            |output| {
                let [a, b] = pair.each_ref().map(|rows| rows.as_flattened());
                let sad: u32 = a
                    .iter()
                    .zip(b)
                    .map(|(&x, &y)| u32::from(x.abs_diff(y)))
                    .sum();
                let sad = sad >> (depth.bits() - 8);
                let deltas =
                    reference_optflow_deltas([a, b], [0; 2], 8, [8; 2], 8, depth, DISTANCES)
                        .unwrap();
                if early {
                    assert_eq!(sad, 5);
                    assert_eq!(run(Some(5)), Some(deltas[0]));
                }
                assert_eq!(
                    *output,
                    threshold.is_none_or(|t| sad >= t).then_some(deltas[0])
                );
            },
        );
    }
}
