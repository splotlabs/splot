// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::super::*;
use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint, selected_case};
use crate::subpel_mc::tests::{full_pel_params, reference_subpel, reference_subpel_compound};
use crate::{
    BitDepth,
    subpel_mc::{InterpolationFilter, portable},
};
use std::hint::black_box;

const SOURCE_SIDE: usize = 64;
const MAX: u16 = BitDepth::Ten.max_sample();
const WORD_GUARD: u16 = u16::MAX;
const PREP_GUARD: i32 = i32::MIN;
const SEED: u32 = 0xfe13_1aa0;

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_word_interpolation() {
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let backend = resolved.backend();
    let isa = backend.kind().as_str();
    let mut seed = SEED;
    let source: [u16; SOURCE_SIDE * SOURCE_SIDE] = std::array::from_fn(|i| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        match i % 17 {
            0 => 0,
            1 => MAX,
            _ => ((seed >> 16) as u16) & MAX,
        }
    });
    let input_fingerprint = fingerprint(source.iter().flat_map(|x| x.to_le_bytes()));
    for (direction, [w, h], filter, [x, y]) in [
        (
            "horizontal",
            [4, 8],
            InterpolationFilter::EightTapSmooth,
            [320, 0],
        ),
        ("vertical", [8, 8], InterpolationFilter::EightTap, [0, 640]),
        (
            "two-pass",
            [16, 16],
            InterpolationFilter::EightTapSharp,
            [320, 640],
        ),
    ] {
        let geometry = SOURCE_SIDE as i32;
        let mut p = full_pel_params(filter, w, h, 12, 12, geometry, geometry);
        p.bit_depth = BitDepth::Ten;
        p.start_x += x;
        p.start_y += y;
        let window = Window::new(filter, w, h, [p.start_x, p.start_y]);
        let origin = window
            .origin(
                [SOURCE_SIDE, SOURCE_SIDE, SOURCE_SIDE, source.len()],
                [0, 0, geometry - 1, geometry - 1],
            )
            .unwrap();
        let block = window.block(&source, SOURCE_SIDE, origin);
        let workload = format!("subpel/10/{w}x{h}/{direction}/word");
        let generic = format!("subpel.word.predict-staged.{isa}");
        let fixture = Fixture {
            workload_id: &workload,
            descriptor: "",
            input_fingerprint,
            requested_policy: policy.as_str(),
            resolved_backend: resolved.name(),
            implementation: &generic,
            source: if isa == "fallback" {
                KernelSource::Scalar
            } else {
                KernelSource::GenericSimd(isa)
            },
            production_dispatch: false,
        };
        let case = WordPredict {
            source: &source,
            params: p,
        };
        case.sinks("shared", &fixture, |sink| {
            portable::predict_staged(backend, black_box(&block), sink);
        });
        #[cfg(target_arch = "aarch64")]
        if let Some(neon) = backend.neon_token() {
            let fixture = Fixture {
                implementation: "subpel.word.predict-lanes.neon",
                source: KernelSource::NativeSimd("neon"),
                ..fixture
            };
            case.sinks("neon", &fixture, |sink| {
                neon::predict(neon, black_box(&block), sink);
            });
        }
        #[cfg(target_arch = "x86_64")]
        if let Some(avx2) = backend.avx2_token() {
            let fixture = Fixture {
                implementation: "subpel.word.predict-lanes.avx2",
                source: KernelSource::NativeSimd("avx2"),
                ..fixture
            };
            case.sinks("avx2", &fixture, |sink| {
                avx2::predict(avx2, black_box(&block), sink);
            });
        }
    }
}

struct WordPredict<'a> {
    source: &'a [u16],
    params: crate::SubpelPredictParams,
}

impl WordPredict<'_> {
    fn sinks(&self, variant: &str, fixture: &Fixture<'_>, mut predict: impl FnMut(&mut Sink<'_>)) {
        let (w, h) = (self.params.w, self.params.h);
        let stride = w + 3;
        let len = h * stride + 2;
        let label_put = format!("{}/put/{variant}", fixture.workload_id);
        let label_prep = format!("{}/prep/{variant}", fixture.workload_id);
        let descriptor = |sink, guard| {
            format!(
                r#"{{"version":1,"parity":true,"bit_depth":10,"shape":[{w},{h}],"source_shape":[{SOURCE_SIDE},{SOURCE_SIDE}],"source_stride":{SOURCE_SIDE},"filter":"{:?}","positions_q10":[{},{}],"destination_stride":{stride},"destination_offset":1,"seed":{SEED},"sink":"{sink}","guard":{guard},"pixels_per_call":{}}}"#,
                self.params.interp,
                self.params.start_x,
                self.params.start_y,
                w * h,
            )
        };
        if selected_case(&label_put) {
            let workload = format!("{}/put", fixture.workload_id);
            let fixture = Fixture {
                workload_id: &workload,
                descriptor: &descriptor("put", i32::from(WORD_GUARD)),
                ..*fixture
            };
            let mut out = vec![WORD_GUARD; len];
            checked_case(
                &label_put,
                &fixture,
                &mut out[..],
                |dst| {
                    predict(&mut Sink::PutWide {
                        output: &mut dst[1..],
                        stride,
                        max: MAX,
                    });
                },
                |dst, ()| {
                    let pixels =
                        reference_subpel(self.source, SOURCE_SIDE, SOURCE_SIDE, &self.params);
                    check_guarded(&label_put, dst, &pixels, w, stride, WORD_GUARD);
                },
            );
        }
        if selected_case(&label_prep) {
            let workload = format!("{}/prep", fixture.workload_id);
            let fixture = Fixture {
                workload_id: &workload,
                descriptor: &descriptor("prep", PREP_GUARD),
                ..*fixture
            };
            let mut out = vec![PREP_GUARD; len];
            checked_case(
                &label_prep,
                &fixture,
                &mut out[..],
                |dst| {
                    predict(&mut Sink::Prep {
                        output: &mut dst[1..],
                        stride,
                    });
                },
                |dst, ()| {
                    let pixels = reference_subpel_compound(
                        self.source,
                        SOURCE_SIDE,
                        SOURCE_SIDE,
                        &self.params,
                    );
                    check_guarded(&label_prep, dst, &pixels, w, stride, PREP_GUARD);
                },
            );
        }
    }
}

fn check_guarded<T: Copy + Eq + core::fmt::Debug>(
    label: &str,
    dst: &[T],
    dense: &[T],
    w: usize,
    stride: usize,
    guard: T,
) {
    assert_eq!(dst[0], guard, "{label}: leading guard");
    for (i, &actual) in dst[1..].iter().enumerate() {
        let (row, column) = (i / stride, i % stride);
        let expected = if column < w {
            dense.get(row * w + column).copied().unwrap_or(guard)
        } else {
            guard
        };
        assert_eq!(actual, expected, "{label}: output ({row}, {column})");
    }
}
