// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{CFL_FILTERS_420, Luma420Block, Luma420Kernel, Luma420Rows, luma_token_for};
use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};
use splot_core::simd::{SimdBackend, SimdPolicy};

const STRIDE: usize = 96;
const ORIGIN: (usize, usize) = (16, 16);
const GUARD: i16 = -12345;

fn run<const F: usize>((policy, resolved): (SimdPolicy, SimdBackend), luma: &[u8]) {
    let backend = resolved.without_avx512();
    let Some(token) = luma_token_for(backend) else {
        return;
    };
    let isa = backend.kind().as_str();
    let (regular, y) = ORIGIN;
    for (width, height, x, with_left) in [
        (4, 8, regular, false),
        (8, 8, regular, false),
        (4, 8, regular, true),
        (8, 8, regular, true),
        (16, 8, regular, false),
        (16, 8, regular, true),
        (32, 16, regular, true),
        (16, 15, 2, true),
        (5, 7, 2, true),
    ] {
        let origin = y * STRIDE + x;
        let above = Some([origin - 3 * STRIDE, origin - 2 * STRIDE, origin - STRIDE]);
        let block = Luma420Block {
            origin,
            stride: STRIDE,
            luma_x: x,
            luma_y: y,
            width,
            periodic: false,
            clamp_row0: true,
            clamp_col0: true,
            above,
        };
        let row_count = height + 1;
        let output_len = width * row_count;
        let selected =
            Luma420Kernel::<F>::select(token, luma, block, with_left, output_len).unwrap();
        let workload =
            format!("cfl/luma420/8bit/filter{F}/{width}x{height}/above-left-{with_left}");
        let descriptor = format!(
            r#"{{"version":1,"parity":true,"operation":"cfl-luma420","timed_work":"bound-kernel","bit_depth":8,"shape":[{width},{height}],"source_stride":{STRIDE},"origin":[{x},{y}],"filter":{F},"with_above":true,"with_left":{with_left},"clamp_top":true,"clamp_left":true,"guard":{GUARD},"output_len":{output_len},"output_offset":1}}"#,
        );
        let input_fingerprint = fingerprint(descriptor.bytes().chain(luma.iter().copied()));
        let mut reference = [vec![GUARD; output_len + 2], vec![GUARD; height + 2]];
        let sample = |cx: usize, cy: usize, top_clamp: bool, column_clamp: bool| -> i16 {
            let tx = [if column_clamp { cx } else { cx - 1 }, cx, cx + 1];
            let ty = [if top_clamp { cy } else { cy - 1 }, cy, cy + 1];
            let weights = CFL_FILTERS_420[F];
            let sum: i32 = ty
                .into_iter()
                .zip(weights)
                .map(|(row, weights)| {
                    tx.into_iter()
                        .zip(weights)
                        .map(|(col, weight)| i32::from(luma[row * STRIDE + col]) * weight)
                        .sum::<i32>()
                })
                .sum();
            sum as i16
        };
        for row in 0..row_count {
            for col in 0..width {
                let cy = y - 2 + 2 * row;
                reference[0][1 + row * width + col] = sample(x + 2 * col, cy, row == 1, col == 0);
            }
        }
        if with_left {
            for row in 0..height {
                reference[1][row + 1] = sample(x - 2, y + 2 * row, row == 0, x == 2);
            }
        }
        macro_rules! measure {
            ($label:expr, $rows:literal, $apply:ident $(, $arg:expr)*) => {{
                let label = $label;
                let rows = $rows;
                let implementation = format!("cfl.luma420.{rows}.{isa}");
            let fixture = Fixture {
                workload_id: &workload,
                descriptor: &descriptor,
                input_fingerprint,
                requested_policy: policy.as_str(),
                resolved_backend: resolved.name(),
                implementation: &implementation,
                source: KernelSource::NativeSimd(isa),
                production_dispatch: false,
            };
            let mut initial = [vec![GUARD; output_len + 2], vec![GUARD; height + 2]];
            checked_case(
                label,
                &fixture,
                &mut initial,
                |[output, left]| {
                    selected.$apply(
                        $($arg,)*
                        with_left.then_some(&mut left[1..height + 1]),
                        &mut output[1..output_len + 1],
                    )
                },
                |got, result| {
                    assert!(result);
                    assert_eq!(*got, reference, "Check CfL luma and guards for {label}");
                },
            );
            }};
        }
        match selected.rows {
            Luma420Rows::Rows => {
                measure!(&workload, "rows", apply_rows);
                continue;
            }
            Luma420Rows::Pairs(rows) => measure!(&workload, "pairs", apply_pairs, rows),
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            Luma420Rows::Narrow(source) => measure!(&workload, "narrow", apply_narrow, source),
        }
        measure!(&format!("{workload}/rows"), "rows", apply_rows);
    }
}

#[test]
#[ignore = "isolated kernel timing in release mode"]
fn kernel_timing_cfl_luma420() {
    let selection = crate::kernel_backend::policy_and_backend();
    let mut seed = 193;
    let samples = std::array::from_fn::<_, { STRIDE * STRIDE }, _>(|_| {
        super::super::cfl::lcg(&mut seed) as u8
    });
    run::<0>(selection, &samples);
    run::<1>(selection, &samples);
    run::<2>(selection, &samples);
}
