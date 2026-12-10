// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{
    InterpolationFilter, block::Window, eight_bit::neon, full_pel_params, lcg, reference_subpel,
};
use crate::kernel_timing::{Fixture, KernelSource, fingerprint, measure_case, verify_case};
use std::hint::black_box;

const SIDE: usize = 16;
const STRIDE: usize = 19;
const GUARD: u8 = 0xa5;
const OUTPUT_LEN: usize = 2 + SIDE * STRIDE;

fn run_case(
    label: &str,
    fixture: &Fixture<'_>,
    expected: &[u8; OUTPUT_LEN],
    mut put: impl FnMut(&mut [u8]),
) {
    let mut output = [GUARD; OUTPUT_LEN];
    if !verify_case(label, fixture, || {
        put(&mut output[1..]);
        assert_eq!(&output, expected, "{label}");
    }) {
        measure_case(label, Some(fixture), || put(black_box(&mut output[1..])));
    }
}

struct DirectCases<'a> {
    fixture: Fixture<'a>,
    expected: &'a [u8; OUTPUT_LEN],
}

impl neon::dot::BytePutCases for DirectCases<'_> {
    fn case(&mut self, implementation: &'static str, put: impl FnMut(&mut [u8])) {
        let name = implementation.rsplit('.').next().unwrap();
        let label = format!("{}/{name}", self.fixture.workload_id);
        let fixture = Fixture {
            implementation,
            ..self.fixture
        };
        run_case(&label, &fixture, self.expected, put);
    }
}

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_byte_put() {
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let neon = resolved.backend().neon_token().unwrap();
    let mut seed = 193;
    let input: [u8; 64 * 64] = std::array::from_fn(|i| match i % 16 {
        0 => 0,
        1 => 255,
        _ => lcg(&mut seed) as u8,
    });
    let words = input.map(u16::from);
    for (direction, [x, y]) in [("horizontal", [320, 0]), ("vertical", [0, 640])] {
        let workload = format!("subpel/8/16x16/{direction}/byte-put");
        let mut p = full_pel_params(InterpolationFilter::EightTap, SIDE, SIDE, 12, 12, 64, 64);
        p.start_x += x;
        p.start_y += y;
        let window = Window::new(p.interp, SIDE, SIDE, [p.start_x, p.start_y]);
        let origin = window
            .origin([64, 64, 64, input.len()], [0, 0, 63, 63])
            .unwrap();
        let block = window.block(&input, 64, origin);
        let mut expected = [GUARD; OUTPUT_LEN];
        for (row, samples) in reference_subpel(&words, 64, 64, &p)
            .chunks_exact(SIDE)
            .enumerate()
        {
            for (column, &sample) in samples.iter().enumerate() {
                expected[1 + row * STRIDE + column] = u8::try_from(sample).unwrap();
            }
        }
        let last_row = 1 + (SIDE - 1) * STRIDE;
        let corners = [1, SIDE, last_row, last_row + SIDE - 1].map(|i| expected[i]);
        assert_eq!(
            corners,
            if x == 0 {
                [149, 102, 213, 162]
            } else {
                [238, 59, 146, 44]
            }
        );
        let descriptor = |timed_work: &str| {
            format!(
                r#"{{"version":1,"parity":true,"bit_depth":8,"shape":[16,16],"direction":"{direction}","filter":"EightTap","source_shape":[64,64],"source_stride":64,"start_q10":[{},{}],"destination_stride":{STRIDE},"destination_offset":1,"seed":193,"guard":{GUARD},"pixels_per_call":256,"timed_work":"{timed_work}"}}"#,
                p.start_x, p.start_y
            )
        };
        let fixture = Fixture {
            workload_id: &workload,
            descriptor: &descriptor("production-put"),
            input_fingerprint: fingerprint(input.iter().copied()),
            requested_policy: policy.as_str(),
            resolved_backend: resolved.name(),
            implementation: neon::dot::byte_put_implementation(&block),
            source: KernelSource::NativeSimd("neon"),
            production_dispatch: true,
        };
        let variant = if x == 0 {
            "fallback-control"
        } else {
            "dispatch"
        };
        run_case(
            &format!("{workload}/{variant}"),
            &fixture,
            &expected,
            |out| {
                assert!(neon::put(neon, black_box(&block), out, STRIDE));
            },
        );
        if x != 0 {
            let mut cases = DirectCases {
                fixture: Fixture {
                    descriptor: &descriptor("bound-put"),
                    production_dispatch: false,
                    ..fixture
                },
                expected: &expected,
            };
            neon::dot::for_each_byte_put(black_box(&block), neon, STRIDE, &mut cases);
        }
    }
}
