// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::super::*;
use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint, selected_case};
use crate::subpel_mc::tests::{
    blend_compound_average_weighted_sample, full_pel_params, reference_subpel,
    reference_subpel_compound,
};
use crate::subpel_mc::{InterpolationFilter, portable};
use crate::{BitDepth, SubpelPredictParams};
use std::fmt::Debug;
use std::hint::black_box;

const SIDE: usize = 64;
const DEPTH: BitDepth = BitDepth::Ten;
const MAX: u16 = DEPTH.max_sample();
const WORD_GUARD: u16 = u16::MAX;
const PREP_GUARD: i32 = i32::MIN;
const SEED: u32 = 0xfe13_1aa0;
const WEIGHT: i16 = 11;

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_word_interpolation() {
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let backend = resolved.backend();
    let isa = backend.kind().as_str();
    let mut seed = SEED;
    let input: [u16; SIDE * SIDE] = std::array::from_fn(|i| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        match i % 17 {
            0 => 0,
            1 => MAX,
            _ => ((seed >> 16) as u16) & MAX,
        }
    });
    let fixture = Fixture {
        workload_id: "",
        descriptor: "",
        input_fingerprint: fingerprint(input.iter().flat_map(|x| x.to_le_bytes())),
        requested_policy: policy.as_str(),
        resolved_backend: resolved.name(),
        implementation: "",
        source: if isa == "fallback" {
            KernelSource::Scalar
        } else {
            KernelSource::GenericSimd(isa)
        },
        production_dispatch: false,
    };
    let predict_id = format!("subpel.word.predict-staged.{isa}");
    let pair_id = format!("subpel.word.compound-u16.{isa}");
    register(
        "shared",
        &fixture,
        &input,
        [&predict_id, &pair_id],
        |block, sink| {
            portable::predict_staged(backend, block, sink);
        },
        |blocks, output, stride, stage| {
            portable::compound_u16(
                backend,
                blocks,
                i32::from(WEIGHT),
                MAX,
                stage,
                output,
                stride,
            );
        },
    );
    #[cfg(target_arch = "aarch64")]
    if let Some(neon) = backend.neon_token() {
        let fixture = Fixture {
            source: KernelSource::NativeSimd("neon"),
            ..fixture
        };
        register(
            "neon",
            &fixture,
            &input,
            [
                "subpel.word.predict-lanes.neon",
                "subpel.word.compound-cell.neon",
            ],
            |block, sink| {
                neon::predict(neon, block, sink);
            },
            |blocks, output, stride, _| {
                neon::compound_cell(neon, blocks, (i32::from(WEIGHT), MAX), output, stride);
            },
        );
        register_cell_routes(
            "neon",
            &fixture,
            &input,
            |views, windows, output, stride| {
                neon::compound_windows(neon, views, windows, [BOUNDS; 2], CLIP, output, stride)
            },
            |planes, shape, cells| neon::program(neon, planes, shape, cells, CLIP),
        );
    }
    #[cfg(target_arch = "x86_64")]
    if let Some(avx2) = backend.avx2_token() {
        let fixture = Fixture {
            source: KernelSource::NativeSimd("avx2"),
            ..fixture
        };
        register(
            "avx2",
            &fixture,
            &input,
            [
                "subpel.word.predict-lanes.avx2",
                "subpel.word.compound-cell.avx2",
            ],
            |block, sink| {
                avx2::predict(avx2, block, sink);
            },
            |blocks, output, stride, _| {
                avx2::compound_cell(avx2, blocks, (i32::from(WEIGHT), MAX), output, stride);
            },
        );
        register_cell_routes(
            "avx2",
            &fixture,
            &input,
            |views, windows, output, stride| {
                avx2::compound_windows(avx2, views, windows, [BOUNDS; 2], CLIP, output, stride)
            },
            |planes, shape, cells| avx2::program(avx2, planes, shape, cells, CLIP),
        );
    }
}

fn params(
    filter: InterpolationFilter,
    [w, h]: [usize; 2],
    [x, y]: [i32; 2],
    [dx, dy]: [i32; 2],
) -> SubpelPredictParams {
    let mut params = full_pel_params(filter, w, h, x, y, SIDE as i32, SIDE as i32);
    params.start_x += dx;
    params.start_y += dy;
    params.bit_depth = DEPTH;
    params
}

fn block<'a>(input: &'a [u16], p: &SubpelPredictParams) -> Block<'a, u16> {
    let limit = SIDE as i32 - 1;
    let window = Window::new(p.interp, p.w, p.h, pos(p));
    let origin = window
        .origin([SIDE, SIDE, SIDE, input.len()], [0, 0, limit, limit])
        .unwrap();
    window.block(input, SIDE, origin)
}

fn register(
    variant: &str,
    base: &Fixture<'_>,
    input: &[u16],
    [predict_id, pair_id]: [&str; 2],
    mut predict: impl FnMut(&Block<'_, u16>, &mut Sink<'_>),
    mut pair: impl FnMut([&Block<'_, u16>; 2], &mut [u16], usize, &mut [i16]),
) {
    for (direction, shape, filter, phase) in [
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
        let [w, h] = shape;
        let p = params(filter, shape, [12, 12], phase);
        let block = block(input, &p);
        let workload = format!("subpel/10/{w}x{h}/{direction}/word");
        let fixture = Fixture {
            implementation: predict_id,
            ..*base
        };
        let first = SubpelPredictParams {
            start_x: p.start_x + 2048,
            start_y: p.start_y + 1088,
            ..p
        };
        let positions = [pos(&p)];
        let input_case = WordCase {
            variant,
            workload: &workload,
            shape,
            filter,
        };
        input_case.check(
            "put",
            &fixture,
            &positions,
            WORD_GUARD,
            None,
            |output, stride| {
                predict(
                    black_box(&block),
                    &mut Sink::PutWide {
                        output,
                        stride,
                        max: MAX,
                    },
                );
            },
            || (reference_subpel(input, SIDE, SIDE, &p), ()),
        );
        input_case.check(
            "prep",
            &fixture,
            &positions,
            PREP_GUARD,
            None,
            |output, stride| {
                predict(black_box(&block), &mut Sink::Prep { output, stride });
            },
            || (prep(input, &p), ()),
        );
        let positions = [pos(&first), pos(&p)];
        if selected_case(&format!("{workload}/average-weighted/{variant}")) {
            let first = prep(input, &first);
            let fixture = Fixture {
                input_fingerprint: fingerprint(
                    input
                        .iter()
                        .flat_map(|x| x.to_le_bytes())
                        .chain(first.iter().flat_map(|x| x.to_le_bytes())),
                ),
                ..fixture
            };
            input_case.check(
                "average-weighted",
                &fixture,
                &positions,
                WORD_GUARD,
                Some(WEIGHT),
                |output, stride| {
                    predict(
                        black_box(&block),
                        &mut Sink::AverageWide {
                            pred0: black_box(&first),
                            forward: i32::from(WEIGHT),
                            output,
                            stride,
                            max: MAX,
                        },
                    );
                },
                || (blend(first.iter().copied(), prep(input, &p)), ()),
            );
        }
    }
    // The integer row calls the cell directly. Block dispatch tries the shared full-pel cell first.
    for (mode, offsets) in [
        ("integer", [[0, 0]; 2]),
        ("fractional", [[320, 640], [192, 384]]),
    ] {
        let filter = InterpolationFilter::EightTap;
        let shape = [8; 2];
        let left = params(filter, shape, [12, 12], offsets[0]);
        let right = params(filter, shape, [16, 20], offsets[1]);
        let blocks = [block(input, &left), block(input, &right)];
        assert!(blocks.iter().all(|block| is_cell(
            block.w,
            block.h,
            block.horizontal,
            block.vertical
        )));
        let lengths = blocks.each_ref().map(block::stage_needed);
        let mut stage = vec![0; lengths[0].max(lengths[1])];
        let workload = format!("subpel/10/8x8/word-compound-cell/{mode}");
        let fixture = Fixture {
            implementation: pair_id,
            ..*base
        };
        let input_case = WordCase {
            variant,
            workload: &workload,
            shape,
            filter,
        };
        input_case.check(
            "",
            &fixture,
            &[pos(&left), pos(&right)],
            WORD_GUARD,
            Some(WEIGHT),
            |output, stride| {
                pair(black_box(blocks.each_ref()), output, stride, &mut stage);
            },
            || {
                (
                    blend(prep(input, &left).into_iter(), prep(input, &right)),
                    (),
                )
            },
        );
    }
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
const BOUNDS: [i32; 4] = [0, 0, SIDE as i32 - 1, SIDE as i32 - 1];
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
const CLIP: (i32, u16) = (WEIGHT as i32, MAX);

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
fn register_cell_routes(
    variant: &str,
    base: &Fixture<'_>,
    input: &[u16],
    mut window: impl FnMut([&PlaneSlice<'_, u16>; 2], &[Window; 2], &mut [u16], usize) -> bool,
    mut program: impl FnMut(&mut [Option<Plane<'_, '_, u16>>; 2], (usize, usize), &[Cell]) -> Written,
) {
    const SIZE: usize = 8;
    let filter = InterpolationFilter::Bilinear;
    let clamped = [
        params(filter, [SIZE; 2], [-2, 12], [320, 640]),
        params(filter, [SIZE; 2], [16, 20], [192, 384]),
    ];
    let interior = [
        params(filter, [SIZE; 2], [8, 12], [576, 384]),
        params(filter, [SIZE; 2], [16, 20], [128, 512]),
    ];
    let view = PlaneSlice::from_contiguous(input, SIDE, SIDE).unwrap();
    let views = [&view; 2];
    let windows = clamped.map(|p| Window::new(filter, SIZE, SIZE, pos(&p)));
    assert!(windows[0].origin(view.geometry(), BOUNDS).is_none());
    assert!(windows[1].origin(view.geometry(), BOUNDS).is_some());
    let samples = |[left, right]: &[SubpelPredictParams; 2]| {
        blend(prep(input, left).into_iter(), prep(input, right))
    };
    WordCase {
        variant,
        workload: "subpel/10/8x8/word-compound-windows/clamped",
        shape: [SIZE; 2],
        filter,
    }
    .check(
        "",
        &Fixture {
            implementation: &format!("subpel.word.compound-windows.{variant}"),
            ..*base
        },
        &clamped.each_ref().map(pos),
        WORD_GUARD,
        Some(WEIGHT),
        |output, stride| window(views, black_box(&windows), output, stride),
        || (samples(&clamped), true),
    );
    let starts = [clamped, interior].map(|pair| pair.each_ref().map(pos));
    let cells = [
        ([0, 0], starts[0].map(|start| (start, BOUNDS))),
        ([0, SIZE as u32], starts[1].map(|start| (start, BOUNDS))),
    ];
    let shape = (usize::from(filter.pass_index(SIZE as u32)), SIZE);
    let input_fingerprint = fingerprint(
        input.iter().flat_map(|x| x.to_le_bytes()).chain(
            cells
                .iter()
                .flat_map(|(position, _)| position.iter().flat_map(|x| x.to_le_bytes())),
        ),
    );
    WordCase {
        variant,
        workload: "subpel/10/16x8/word-compound-program/two-cells",
        shape: [2 * SIZE, SIZE],
        filter,
    }
    .check(
        "",
        &Fixture {
            implementation: &format!("subpel.word.compound-program.{variant}"),
            input_fingerprint,
            ..*base
        },
        starts.as_flattened(),
        WORD_GUARD,
        Some(WEIGHT),
        |output, stride| {
            program(
                &mut [Some(([view; 2], output, stride)), None],
                shape,
                black_box(&cells),
            )
        },
        || {
            let a = samples(&clamped);
            let b = samples(&interior);
            let pixels = a
                .chunks_exact(SIZE)
                .zip(b.chunks_exact(SIZE))
                .flat_map(|(a, b)| a.iter().chain(b).copied())
                .collect();
            (pixels, [[3, 0, 0, 0], [0; 4]])
        },
    );
}

fn pos(params: &SubpelPredictParams) -> [i32; 2] {
    [params.start_x, params.start_y]
}

fn prep(input: &[u16], params: &SubpelPredictParams) -> Vec<i32> {
    reference_subpel_compound(input, SIDE, SIDE, params)
}

fn blend(first: impl Iterator<Item = i32>, second: Vec<i32>) -> Vec<u16> {
    first
        .zip(second)
        .map(|(a, b)| blend_compound_average_weighted_sample(a, b, DEPTH, WEIGHT))
        .collect()
}

struct WordCase<'a> {
    variant: &'a str,
    workload: &'a str,
    shape: [usize; 2],
    filter: InterpolationFilter,
}

impl WordCase<'_> {
    #[expect(clippy::too_many_arguments)]
    fn check<O: Copy + Eq + Debug + Into<i32>, R: Eq + Debug>(
        &self,
        sink: &str,
        fixture: &Fixture<'_>,
        positions: &[[i32; 2]],
        guard: O,
        weight: Option<i16>,
        mut run: impl FnMut(&mut [O], usize) -> R,
        expected: impl FnOnce() -> (Vec<O>, R),
    ) {
        let workload_with_sink;
        let workload = if sink.is_empty() {
            self.workload
        } else {
            workload_with_sink = format!("{}/{sink}", self.workload);
            &workload_with_sink
        };
        let label = format!("{workload}/{}", self.variant);
        if !selected_case(&label) {
            return;
        }
        let [w, h] = self.shape;
        let stride = w + 3;
        let area = h * stride;
        let weight =
            weight.map_or_else(String::new, |value| format!(r#","forward_weight":{value}"#));
        let position_json = match positions {
            [position] => format!("{position:?}"),
            _ => format!("{positions:?}"),
        };
        let sink_field = if sink.is_empty() {
            String::new()
        } else {
            format!(r#","sink":"{sink}""#)
        };
        let fixture = Fixture {
            workload_id: workload,
            descriptor: &format!(
                r#"{{"version":1,"parity":true,"bit_depth":10,"shape":[{w},{h}],"source_shape":[{SIDE},{SIDE}],"source_stride":{SIDE},"filter":"{:?}","positions_q10":{position_json},"destination_stride":{stride},"destination_offset":1,"seed":{SEED},"guard":{},"pixels_per_call":{}{sink_field}{weight}}}"#,
                self.filter,
                guard.into(),
                w * h,
            ),
            ..*fixture
        };
        checked_case(
            &label,
            &fixture,
            &mut vec![guard; area + 2][..],
            |dst| run(&mut dst[1..], stride),
            |dst, result| {
                let (pixels, expected_result) = expected();
                assert_eq!(result, expected_result, "{label}: result");
                let mut dense = pixels.into_iter();
                assert_eq!(dst[0], guard, "{label}: leading guard");
                for (i, &actual) in dst[1..].iter().enumerate() {
                    let expected = if i < area && i % stride < w {
                        dense.next().unwrap()
                    } else {
                        guard
                    };
                    assert_eq!(actual, expected, "{label}: storage offset {}", i + 1);
                }
            },
        );
    }
}
