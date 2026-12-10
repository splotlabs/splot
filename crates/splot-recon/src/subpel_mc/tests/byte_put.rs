// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{
    BitDepth, InterpolationFilter, blend_compound_average_weighted_sample,
    block::{Block, Sink, Window},
    full_pel_params, lcg, reference_subpel, reference_subpel_compound,
};
#[cfg(target_arch = "aarch64")]
use super::{eight_bit::neon, rows::Put};
use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};
#[cfg(target_arch = "aarch64")]
use fearless_simd::Neon;
#[cfg(target_arch = "aarch64")]
use neon::dot::{FamilyInfo, family_info, for_each_registered};
use std::{fmt::Debug, hint::black_box, ops::BitXor};
#[cfg(target_arch = "x86_64")]
mod x86;

const SOURCE: usize = 64;
const BYTE_GUARD: u8 = 0xa5;
const FORWARD: i32 = 8;
const BOUNDS: [i32; 4] = [0, 0, SOURCE as i32 - 1, SOURCE as i32 - 1];
const GEOMETRY: [usize; 4] = [SOURCE, SOURCE, SOURCE, SOURCE * SOURCE];
const SECOND_X: i32 = 128;

fn guarded<T: Copy>(
    w: usize,
    h: usize,
    stride: usize,
    guard: T,
    samples: impl Iterator<Item = T>,
) -> Vec<T> {
    let mut output = vec![guard; 2 + h * stride];
    output[1..]
        .chunks_mut(stride)
        .take(h)
        .flat_map(|row| &mut row[..w])
        .zip(samples)
        .for_each(|(out, sample)| *out = sample);
    output
}

struct MotionCase<'a> {
    label: &'a str,
    direction: &'a str,
    filter: &'a str,
    phase: [i32; 2],
    second_x: i32,
    forward: i32,
    dimensions: [usize; 2],
    stride: usize,
    signature: u64,
    policy: &'a str,
    backend: &'a str,
}

impl MotionCase<'_> {
    fn pixels(&self, pixels: &[u16]) -> Vec<u8> {
        let [w, h] = self.dimensions;
        guarded(
            w,
            h,
            self.stride,
            BYTE_GUARD,
            pixels.iter().map(|&v| u8::try_from(v).unwrap()),
        )
    }

    fn compound_pixels(&self, predictions: [&[i32]; 2]) -> Vec<u8> {
        let [w, h] = self.dimensions;
        let stride = self.stride;
        guarded(
            w,
            h,
            stride,
            BYTE_GUARD,
            predictions[0]
                .iter()
                .zip(predictions[1])
                .map(|(&left, &right)| {
                    u8::try_from(blend_compound_average_weighted_sample(
                        left,
                        right,
                        BitDepth::Eight,
                        self.forward as i16,
                    ))
                    .unwrap()
                }),
        )
    }

    #[cfg(target_arch = "aarch64")]
    fn check<T: Copy + Debug + Eq + From<u8> + BitXor<Output = T>, R: Debug + Eq>(
        &self,
        operation: &str,
        (variant, info, dispatch): (&str, FamilyInfo, bool),
        (expected, result): (&[T], R),
        call: impl FnMut(&mut [T]) -> R,
    ) {
        self.measure(
            operation,
            (variant, &info.implementation(), dispatch),
            KernelSource::NativeSimd(info.isa),
            (expected, result),
            call,
        );
    }

    fn measure<T: Copy + Debug + Eq + From<u8> + BitXor<Output = T>, R: Debug + Eq>(
        &self,
        operation: &str,
        (variant, implementation, dispatch): (&str, &str, bool),
        source: KernelSource<'_>,
        (expected, result): (&[T], R),
        mut call: impl FnMut(&mut [T]) -> R,
    ) {
        let workload = format!("{}/{operation}", self.label);
        let label = format!("{workload}/{variant}");
        if !crate::kernel_timing::selected_case(&label) {
            return;
        }
        let [w, h] = self.dimensions;
        let [x, y] = self.phase;
        let stride = self.stride;
        let filter = self.filter;
        let direction = self.direction;
        let guard = expected[0];
        let pair = operation == "paired-put";
        let second = pair || operation.starts_with("compound-") || operation.starts_with("cell-");
        let second_start = if second {
            format!(r#", "reference1_start_q10":[{},{y}]"#, x + self.second_x)
        } else {
            String::new()
        };
        let descriptor = format!(
            r#"{{"version":1,"parity":true,"bit_depth":8,"shape":[{w},{h}],"direction":"{direction}","filter":"{filter}","source_shape":[{SOURCE},{SOURCE}],"source_stride":{SOURCE},"start_q10":[{x},{y}],"destination_stride":{stride},"destination_offset":1,"seed":193,"guard":{guard:?},"pixels_per_call":{}{}}}"#,
            w * h * (1 + usize::from(pair)),
            if operation == "byte-put" {
                String::new()
            } else if operation.ends_with("-average") {
                format!(
                    r#", "operation":"{operation}","forward":{FORWARD},"pred0_order":"reverse-raster""#
                )
            } else if operation == "bilinear-u8-u16" {
                format!(
                    r#", "operation":"{operation}","source_type":"u8","destination_type":"u16""#
                )
            } else {
                format!(
                    r#", "operation":"{operation}","forward":{}{second_start}"#,
                    self.forward
                )
            },
        );
        let fixture = Fixture {
            workload_id: &workload,
            descriptor: &descriptor,
            input_fingerprint: self.signature,
            requested_policy: self.policy,
            resolved_backend: self.backend,
            implementation,
            source,
            production_dispatch: dispatch,
        };
        let mut output = vec![guard; expected.len()];
        if std::env::var_os("SPLOT_KERNEL_VERIFY").is_some() {
            let area = h * stride;
            let plane = area + 2;
            for (dst, want) in output
                .chunks_exact_mut(plane)
                .zip(expected.chunks_exact(plane))
            {
                for (dst, want) in dst[1..=area]
                    .chunks_exact_mut(stride)
                    .zip(want[1..=area].chunks_exact(stride))
                {
                    for (dst, &sample) in dst[..w].iter_mut().zip(&want[..w]) {
                        *dst = sample ^ T::from(1);
                    }
                }
            }
        }
        checked_case(
            &label,
            &fixture,
            output.as_mut_slice(),
            |out| call(&mut out[1..]),
            |out, actual| {
                assert_eq!(actual, result, "{label}");
                assert_eq!(out, expected, "{label}");
            },
        );
    }
}

#[cfg(target_arch = "aarch64")]
fn exercise_strips(
    case: &MotionCase<'_>,
    t: Neon,
    block: &Block<'_, u8>,
    pixels: &[u16],
    predictions: &[i32],
    extra: bool,
) {
    let block = black_box(block);
    let stride = case.stride;
    let bytes = case.pixels(pixels);
    let job = &neon::Strip(
        block,
        &mut Put::<u8> {
            output: &mut [],
            stride,
        },
    );
    let vertical = block.horizontal.is_none();
    let dispatch = if vertical {
        "fallback-control"
    } else {
        "dispatch"
    };
    case.check(
        "byte-put",
        (dispatch, family_info(job), true),
        (&bytes, true),
        |output| neon::put(t, black_box(block), output, stride),
    );
    if vertical {
        return;
    }
    for_each_registered!(job, |info, family| {
        let variant = (info.variant, info, false);
        case.check("byte-put", variant, (&bytes, ()), |output| {
            family.run(t, neon::Strip(block, &mut Put { output, stride }));
        });
        if extra {
            exercise_sinks(
                case,
                pixels,
                predictions,
                (info.variant, info.isa),
                |operation| format!("subpel.{operation}.strips.neon.{}", info.variant),
                |sink| {
                    super::eight_bit::with_byte_sink!(sink, block.w, |out| family
                        .run(t, neon::Strip(block, out)));
                },
            );
        }
    });
}

fn exercise_sinks(
    case: &MotionCase<'_>,
    pixels: &[u16],
    predictions: &[i32],
    (variant, isa): (&str, &str),
    implementation: impl Fn(&str) -> String,
    mut run: impl FnMut(&mut Sink<'_>),
) {
    let [w, h] = case.dimensions;
    let stride = case.stride;
    macro_rules! sink_case {
        ($fixture:expr, $name:literal, $expected:expr, |$output:ident| $sink:expr) => {
            $fixture.measure(
                $name,
                (variant, &implementation($name), false),
                KernelSource::NativeSimd(isa),
                (&$expected, ()),
                |$output| run(&mut $sink),
            );
        };
    }
    let words = guarded(w, h, stride, u16::MAX, pixels.iter().copied());
    let prep = guarded(w, h, stride, i32::MIN, predictions.iter().copied());
    let narrow = |&v: &i32| i16::try_from(v).unwrap();
    let prep_narrow = guarded(w, h, stride, i16::MIN, predictions.iter().map(narrow));
    let pred0: Vec<_> = predictions.iter().rev().copied().collect();
    let pred0_narrow: Vec<_> = pred0.iter().map(narrow).collect();
    let average = case.compound_pixels([&pred0, predictions]);
    sink_case!(case, "word-put", words, |output| Sink::PutWide {
        output,
        stride,
        max: 255
    });
    sink_case!(case, "wide-prep", prep, |output| Sink::Prep {
        output,
        stride
    });
    sink_case!(case, "narrow-prep", prep_narrow, |output| {
        Sink::PrepNarrow { output, stride }
    });
    let with_pred0 = |hash: u64| MotionCase {
        signature: fingerprint(
            case.signature
                .to_le_bytes()
                .into_iter()
                .chain(hash.to_le_bytes()),
        ),
        ..*case
    };
    let wide = with_pred0(fingerprint(pred0.iter().flat_map(|x| x.to_le_bytes())));
    let narrow = with_pred0(fingerprint(
        pred0_narrow.iter().flat_map(|x| x.to_le_bytes()),
    ));
    sink_case!(wide, "wide-average", average, |output| Sink::Average {
        pred0: &pred0,
        forward: FORWARD,
        output,
        stride
    });
    sink_case!(narrow, "narrow-average", average, |output| {
        Sink::AverageNarrow {
            pred0: &pred0_narrow,
            forward: FORWARD,
            output,
            stride,
        }
    });
}

#[cfg(target_arch = "aarch64")]
fn exercise_compound<const CELL: bool>(
    case: &MotionCase<'_>,
    t: Neon,
    blocks: [&Block<'_, u8>; 2],
    predictions: [&[i32]; 2],
    windows: [Window; 2],
) {
    let blocks = black_box(blocks);
    let stride = case.stride;
    let expected = case.compound_pixels(predictions);
    let job = &neon::Compound::<CELL, 1>([blocks], FORWARD, [(&mut [], stride)]);
    let operation = if CELL {
        "compound-cell"
    } else {
        "compound-strips"
    };
    let dispatch = |output: &mut [u8]| {
        if CELL {
            neon::compound_cell(t, [blocks], FORWARD, [(output, stride)])
        } else {
            neon::compound_strips(t, [blocks], FORWARD, [(output, stride)])
        }
    };
    case.check(
        operation,
        ("dispatch", family_info(job), true),
        (&expected, true),
        dispatch,
    );
    for_each_registered!(job, |info, family| {
        let variant = (info.variant, info, false);
        case.check(operation, variant, (&expected, ()), |output| {
            family.run(
                t,
                neon::Compound::<CELL, 1>([blocks], FORWARD, [(output, stride)]),
            );
        });
    });
    if CELL {
        exercise_cells(case, t, blocks[0].source, &windows, &expected);
    }
}

#[cfg(target_arch = "aarch64")]
fn exercise_cells(
    case: &MotionCase<'_>,
    t: Neon,
    source: &[u8],
    windows: &[Window; 2],
    expected: &[u8],
) {
    let [width, _] = case.dimensions;
    let stride = case.stride;
    let windows = [&windows[0], &windows[1]];
    let refs = [(source, GEOMETRY); 2];
    let job = &neon::Windows(refs, windows, [BOUNDS; 2], FORWARD, &mut [], stride);
    for_each_registered!(job, |info, family| {
        let variant = (info.variant, info, false);
        case.check("cell-windows", variant, (expected, true), |output| {
            family.run(
                t,
                neon::Windows(refs, windows, [BOUNDS; 2], FORWARD, output, stride),
            )
        });
    });

    let [x, y] = case.phase;
    let cells = [([0, 0], [([x, y], BOUNDS), ([x + case.second_x, y], BOUNDS)])];
    let program = neon::Program {
        planes: [None, None],
        geometry: [GEOMETRY; 2],
        filter: usize::from(InterpolationFilter::EightTap.pass_index(width as u32)),
        cells: &cells,
        forward: FORWARD,
    };
    let mut admission_written = [[0; 4]; 2];
    let job = &neon::Programs(neon::Program { ..program }, width, &mut admission_written);
    for_each_registered!(job, |info, family| {
        let variant = (info.variant, info, false);
        case.check(
            "cell-program",
            variant,
            (expected, [[1, 0, 0, 0], [0; 4]]),
            |output| {
                let mut written = [[0; 4]; 2];
                let program = neon::Program {
                    planes: [Some(([source; 2], output, stride)), None],
                    ..program
                };
                family.run(t, neon::Programs(program, width, &mut written));
                written
            },
        );
    });
}

#[cfg(target_arch = "aarch64")]
fn exercise_pair(case: &MotionCase<'_>, t: Neon, blocks: [&Block<'_, u8>; 2], pixels: [&[u16]; 2]) {
    let stride = case.stride;
    let [first, second] = pixels.map(|plane| case.pixels(plane));
    let split = first.len() - 1;
    let expected = [first, second].concat();
    let [left, right] = black_box(blocks);
    let job = &neon::Strips([
        neon::Strip(
            left,
            &mut Put::<u8> {
                output: &mut [],
                stride,
            },
        ),
        neon::Strip(
            right,
            &mut Put::<u8> {
                output: &mut [],
                stride,
            },
        ),
    ]);
    for_each_registered!(job, |info, family| {
        let variant = (info.variant, info, false);
        case.check("paired-put", variant, (&expected, ()), |out| {
            let (first, second) = out.split_at_mut(split);
            family.run(
                t,
                neon::Strips([
                    neon::Strip(
                        left,
                        &mut Put {
                            output: first,
                            stride,
                        },
                    ),
                    neon::Strip(
                        right,
                        &mut Put {
                            output: &mut second[1..],
                            stride,
                        },
                    ),
                ]),
            );
        });
    });
}

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_byte_put() {
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    #[cfg(target_arch = "aarch64")]
    let t = resolved.backend().neon_token().unwrap();
    let mut seed = 193;
    let input: [u8; SOURCE * SOURCE] = std::array::from_fn(|i| match i % 16 {
        0 => 0,
        1 => 255,
        _ => lcg(&mut seed) as u8,
    });
    let words = input.map(u16::from);
    let signature = fingerprint(input.iter().copied());
    let dimensions = |w, h, filter, start| {
        let window = Window::new(filter, w, h, start);
        let origin = window.origin(GEOMETRY, BOUNDS).unwrap();
        window.block(&input, SOURCE, origin)
    };
    for (w, h) in [(4, 4), (8, 8), (16, 16), (32, 16)] {
        for (dir, filter, filter_name, [x, y]) in [
            (
                "horizontal",
                InterpolationFilter::EightTap,
                "EightTap",
                [320, 0],
            ),
            ("2d", InterpolationFilter::EightTap, "EightTap", [320, 640]),
            (
                "horizontal-sharp",
                InterpolationFilter::EightTapSharp,
                "EightTapSharp",
                [320, 0],
            ),
            (
                "2d-bilinear",
                InterpolationFilter::Bilinear,
                "Bilinear",
                [320, 640],
            ),
            (
                "vertical",
                InterpolationFilter::EightTap,
                "EightTap",
                [0, 640],
            ),
            #[cfg(target_arch = "aarch64")]
            ("fullpel", InterpolationFilter::EightTap, "EightTap", [0, 0]),
        ] {
            if (x == 0 && w != 16) || (filter != InterpolationFilter::EightTap && w < 8) {
                continue;
            }
            #[cfg(target_arch = "x86_64")]
            if !(w == 8 && dir == "2d" || (w == 8 || w == 16) && dir == "2d-bilinear") {
                continue;
            }
            let mut p = full_pel_params(filter, w, h, 12, 12, SOURCE as i32, SOURCE as i32);
            p.start_x += x;
            p.start_y += y;
            let block = dimensions(w, h, filter, [p.start_x, p.start_y]);
            let case = MotionCase {
                label: &format!("subpel/8/{w}x{h}/{dir}"),
                direction: dir,
                filter: filter_name,
                phase: [p.start_x, p.start_y],
                second_x: if dir == "fullpel" { 1024 } else { SECOND_X },
                forward: FORWARD,
                dimensions: [w, h],
                stride: w + 3,
                signature,
                policy: policy.as_str(),
                backend: resolved.name(),
            };
            #[cfg(target_arch = "aarch64")]
            if dir == "fullpel" {
                let first = reference_subpel_compound(&words, SOURCE, SOURCE, &p);
                p.start_x += case.second_x;
                let other = dimensions(w, h, filter, [p.start_x, p.start_y]);
                let second = reference_subpel_compound(&words, SOURCE, SOURCE, &p);
                let blocks = black_box([&block, &other]);
                assert!(
                    blocks
                        .iter()
                        .all(|b| b.horizontal.is_none() && b.vertical.is_none())
                );
                for forward in [8, 12, 20] {
                    let label = format!("{}/weight-{forward}", case.label);
                    let case = MotionCase {
                        label: &label,
                        forward,
                        ..case
                    };
                    let expected = case.compound_pixels([&first, &second]);
                    case.measure(
                        "compound-fullpel",
                        ("neon", "subpel.compound.fullpel.neon", false),
                        KernelSource::NativeSimd("neon"),
                        (&expected, true),
                        |output| neon::compound_fullpel(t, blocks, forward, output, case.stride),
                    );
                }
                continue;
            }
            let pixels = reference_subpel(&words, SOURCE, SOURCE, &p);
            #[cfg(target_arch = "x86_64")]
            if filter == InterpolationFilter::Bilinear {
                x86::bilinear(&case, resolved.backend(), &input, &p, &pixels);
                continue;
            }
            let preds = reference_subpel_compound(&words, SOURCE, SOURCE, &p);
            #[cfg(target_arch = "aarch64")]
            {
                let extra = (w, filter, y) == (16, InterpolationFilter::EightTap, 0)
                    || (w, filter, y) == (8, InterpolationFilter::EightTap, 640);
                exercise_strips(&case, t, &block, &pixels, &preds, extra);
            }
            if x != 0 && filter == InterpolationFilter::EightTap {
                p.start_x += SECOND_X;
                let other = dimensions(w, h, filter, [p.start_x, p.start_y]);
                let other_preds = reference_subpel_compound(&words, SOURCE, SOURCE, &p);
                let blocks = [&block, &other];
                let predictions = [preds.as_slice(), other_preds.as_slice()];
                #[cfg(target_arch = "x86_64")]
                x86::cells(
                    &case,
                    resolved.backend(),
                    blocks,
                    &pixels,
                    predictions,
                    &words,
                );
                #[cfg(target_arch = "aarch64")]
                {
                    let windows = [case.phase, [p.start_x, p.start_y]]
                        .map(|start| Window::new(filter, w, h, start));
                    let cell = blocks.iter().all(|block| {
                        super::block::is_cell(block.w, block.h, block.horizontal, block.vertical)
                    });
                    assert!(
                        w != 4 || cell,
                        "The 4x4 fixture must admit both cell inputs."
                    );
                    if cell {
                        exercise_compound::<true>(&case, t, blocks, predictions, windows);
                    } else {
                        exercise_compound::<false>(&case, t, blocks, predictions, windows);
                    }
                    if w == 16 {
                        let other_pixels = reference_subpel(&words, SOURCE, SOURCE, &p);
                        exercise_pair(&case, t, blocks, [&pixels, &other_pixels]);
                    }
                }
            }
        }
    }
}
