// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Exact interpolation inputs and scalar output checks for the motion suite.

use super::*;
use kernel_timing::{fingerprint, selected_case};
use std::fmt::Debug;

const GUARD: u16 = 165;

pub(super) fn implementation(route: Option<SubpelRoute>) -> String {
    let route = route.expect("The selected interpolation fixture must execute a kernel");
    format!("{}/{}", route.implementation(), route.source_window())
}

pub(super) fn routes(paths: &[SubpelRoute]) -> String {
    assert!(
        !paths.is_empty(),
        "The interpolation fixture must execute a kernel"
    );
    paths
        .iter()
        .map(|&route| implementation(Some(route)))
        .collect::<Vec<_>>()
        .join("+")
}

fn geometry(p: &SubpelPredictParams) -> String {
    format!(
        r#"{{"filter":"{:?}","shape":[{},{}],"start_q10":[{},{}],"step_q10":[{},{}],"bounds":[{},{},{},{}]}}"#,
        p.interp,
        p.w,
        p.h,
        p.start_x,
        p.start_y,
        p.step_x,
        p.step_y,
        p.first_x,
        p.first_y,
        p.last_x,
        p.last_y
    )
}

struct Source<'a, T: ReconSample> {
    backend: SimdBackend,
    view: &'a PlaneSlice<'a, T>,
    words: Vec<u16>,
}

impl<'a, T: ReconSample> Source<'a, T> {
    fn new(backend: SimdBackend, pixels: &[T], view: &'a PlaneSlice<'a, T>) -> Self {
        Self {
            backend,
            view,
            words: pixels.iter().map(|v| v.to_u16()).collect(),
        }
    }

    fn put(&self, p: &SubpelPredictParams) -> Vec<T> {
        reference_subpel(&self.words, 64, 64, p)
            .into_iter()
            .map(|v| T::try_from_u16(v).unwrap())
            .collect()
    }

    fn prep(&self, p: &SubpelPredictParams) -> Vec<i32> {
        reference_subpel_compound(&self.words, 64, 64, p)
    }

    fn blend(&self, a: &SubpelPredictParams, b: &SubpelPredictParams, weight: i16) -> Vec<T> {
        self.prep(a)
            .into_iter()
            .zip(self.prep(b))
            .map(|(x, y)| {
                T::try_from_u16(blend_compound_average_weighted_sample(
                    x,
                    y,
                    a.bit_depth,
                    weight,
                ))
                .unwrap()
            })
            .collect()
    }

    #[expect(clippy::too_many_arguments)]
    fn check<O: Copy + Debug + Eq>(
        &self,
        (label, workload_id): (&str, &str),
        params: &[SubpelPredictParams],
        weight: i16,
        dst_stride: usize,
        guard: O,
        expected: &[O],
        intermediate: &[i32],
        probe: impl FnOnce(&mut [O]) -> String,
        mut run: impl FnMut(&mut [O]),
    ) {
        let p = params[0];
        let h = expected.len() / dst_stride;
        let predictions = params.iter().map(geometry).collect::<Vec<_>>().join(",");
        let descriptor = format!(
            r#"{{"version":1,"operation":"{workload_id}","bit_depth":{},"source_shape":[64,64],"source_stride":64,"destination_shape":[{dst_stride},{h}],"destination_stride":{dst_stride},"destination_offset":1,"guard":{GUARD},"source_bytes_per_sample":{},"output_bytes_per_sample":{},"seed":{SAMPLE_SEED},"predictions":[{predictions}],"forward_weight":{weight},"mutable_state":"overwrite","pixels_per_call":{},"parity":true}}"#,
            p.bit_depth.bits(),
            size_of::<T>(),
            size_of::<O>(),
            expected.len()
        );
        let hash = fingerprint(
            self.words
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .chain(intermediate.iter().flat_map(|x| x.to_le_bytes()))
                .chain(descriptor.bytes()),
        );
        let mut output = vec![guard; expected.len() + 2];
        let implementation = probe(&mut output[1..]);
        output.fill(guard);
        let fixture = motion_fixture(
            workload_id,
            &descriptor,
            hash,
            &implementation,
            label == workload_id,
        );
        kernel_timing::checked_case(
            label,
            &fixture,
            &mut output,
            |dst| run(&mut dst[1..]),
            |dst, ()| {
                assert_eq!(dst[0], guard, "{label}: leading guard");
                assert_eq!(dst.last(), Some(&guard), "{label}: trailing guard");
                assert_eq!(&dst[1..dst.len() - 1], expected, "{label}");
            },
        );
    }
}

fn put<T: ReconSample + Eq + Debug>(source: &Source<'_, T>, label: &str, p: SubpelPredictParams) {
    if !selected_case(label) {
        return;
    }
    source.check(
        (label, label),
        &[p],
        0,
        p.w,
        T::try_from_u16(GUARD).unwrap(),
        &source.put(&p),
        &[],
        |out| {
            implementation(
                subpel_predict_block_strided_route_with(source.backend, source.view, &p, out, p.w)
                    .unwrap(),
            )
        },
        |out| {
            subpel_predict_block_strided_into_with(
                source.backend,
                black_box(source.view),
                black_box(&p),
                out,
                p.w,
            )
            .unwrap();
        },
    );
}

pub(super) fn byte_depth_in_words(backend: SimdBackend) {
    let label = "subpel/8/16x16/horizontal-word-storage";
    if selected_case(label) {
        let depth = BitDepth::Eight;
        let pixels = samples::<u16>(depth);
        let view = PlaneSlice::from_contiguous(&pixels, 64, 64).unwrap();
        let p = SubpelPredictParams {
            start_y: 12288,
            ..predict_params(depth, 16)
        };
        put(&Source::new(backend, &pixels, &view), label, p);
    }
}

pub(super) fn square<T: ReconSample + Eq + Debug>(
    backend: SimdBackend,
    depth: BitDepth,
    pixels: &[T],
    view: &PlaneSlice<'_, T>,
) {
    let source = Source::new(backend, pixels, view);
    for size in [4, 8, 16, 32] {
        let base = predict_params(depth, size);
        let prefix = format!("subpel/{}/{size}x{size}", depth.bits());
        let regular = InterpolationFilter::EightTap;
        for (case, x, y, sx, sy, interp) in [
            ("copy", 12288, 12288, 1024, 1024, regular),
            ("horizontal", base.start_x, 12288, 1024, 1024, regular),
            ("vertical", 12288, base.start_y, 1024, 1024, regular),
            ("two-pass", base.start_x, base.start_y, 1024, 1024, regular),
            ("scaled", base.start_x, base.start_y, 1100, 1024, regular),
            ("border", -320, -640, 1024, 1024, regular),
            ("cropped", base.start_x, base.start_y, 1024, 1024, regular),
            ("scaled-vertical", 12288, base.start_y, 1024, 1100, regular),
            (
                "scaled-both",
                base.start_x,
                base.start_y,
                1100,
                896,
                regular,
            ),
            (
                "smooth",
                base.start_x,
                base.start_y,
                1024,
                1024,
                InterpolationFilter::EightTapSmooth,
            ),
            (
                "sharp",
                base.start_x,
                base.start_y,
                1024,
                1024,
                InterpolationFilter::EightTapSharp,
            ),
        ] {
            let label = format!("{prefix}/{case}");
            if (matches!(case, "smooth" | "sharp") && !matches!(size, 4 | 16))
                || ((case.starts_with("scaled-") || case == "cropped") && size != 16)
            {
                continue;
            }
            let bounds = if case == "cropped" {
                [14, 15, 24, 25]
            } else {
                [0, 0, 63, 63]
            };
            let p = SubpelPredictParams {
                first_x: bounds[0],
                first_y: bounds[1],
                last_x: bounds[2],
                last_y: bounds[3],
                start_x: x,
                start_y: y,
                step_x: sx,
                step_y: sy,
                interp,
                ..base
            };
            #[cfg(target_arch = "aarch64")]
            if depth == BitDepth::Eight && size == 16 && matches!(case, "horizontal" | "vertical") {
                capped_put::<0, T>(&source, &label, &p, "mla");
                capped_put::<1, T>(&source, &label, &p, "sdot");
                capped_put::<2, T>(&source, &label, &p, "usdot");
            }
            put(&source, &label, p);
        }
        let other = SubpelPredictParams {
            start_x: base.start_x + 256,
            ..base
        };
        let integer = SubpelPredictParams {
            start_x: 12288,
            start_y: 12288,
            ..base
        };
        for (case, a, b, weight) in [
            ("compound-pair", base, other, 8),
            (
                "compound-fullpel-average",
                integer,
                SubpelPredictParams {
                    start_x: 15360,
                    ..integer
                },
                8,
            ),
            (
                "compound-fullpel-weighted",
                integer,
                SubpelPredictParams {
                    start_x: 15360,
                    ..integer
                },
                6,
            ),
        ] {
            let label = format!("{prefix}/{case}");
            if !selected_case(&label) || (case != "compound-pair" && size > 8) {
                continue;
            }
            let expected = source.blend(&a, &b, weight);
            source.check(
                (&label, &label),
                &[a, b],
                weight,
                size,
                T::try_from_u16(GUARD).unwrap(),
                &expected,
                &[],
                |out| {
                    let (written, paths) = subpel_predict_block_compound_pair_route_with(
                        backend, view, &a, view, &b, weight, out, size,
                    )
                    .unwrap();
                    assert!(written);
                    routes(&paths)
                },
                |out| {
                    assert!(
                        subpel_predict_block_compound_average_fast_validated_strided_into_with(
                            backend,
                            black_box(view),
                            black_box(&a),
                            black_box(view),
                            black_box(&b),
                            weight,
                            out,
                            size
                        )
                        .unwrap()
                    );
                },
            );
        }
        intermediate::<T, i32>(&source, &prefix, base, other, "");
        if depth == BitDepth::Eight {
            intermediate::<T, i16>(&source, &prefix, base, other, "-i16");
        }
    }
}

#[cfg(target_arch = "aarch64")]
fn capped_put<const CAP: u8, T: ReconSample + Eq + Debug>(
    source: &Source<'_, T>,
    workload: &str,
    p: &SubpelPredictParams,
    family: &str,
) {
    let label = format!("{workload}/cap-{family}");
    if !selected_case(&label) {
        return;
    }
    source.check(
        (&label, workload),
        &[*p],
        0,
        p.w,
        T::try_from_u16(GUARD).unwrap(),
        &source.put(p),
        &[],
        |out| {
            implementation(
                subpel_predict_block_strided_capped_route_with::<CAP, T, T>(
                    source.backend,
                    source.view,
                    p,
                    out,
                    p.w,
                )
                .unwrap(),
            )
        },
        |out| {
            subpel_predict_block_strided_capped_with::<CAP, T, T>(
                source.backend,
                black_box(source.view),
                black_box(p),
                out,
                p.w,
            )
            .unwrap();
        },
    );
}

fn intermediate<T: ReconSample + Eq + Debug, P: CompoundPredictor + TryFrom<i32> + Eq + Debug>(
    source: &Source<'_, T>,
    prefix: &str,
    base: SubpelPredictParams,
    other: SubpelPredictParams,
    suffix: &str,
) where
    P::Error: Debug,
{
    let size = base.w;
    let guard = P::try_from(i32::from(GUARD)).unwrap();
    let label = format!("{prefix}/compound-prep{suffix}");
    let narrow = |p: &SubpelPredictParams| {
        source
            .prep(p)
            .into_iter()
            .map(|n| P::try_from(n).unwrap())
            .collect::<Vec<_>>()
    };
    if selected_case(&label) {
        source.check(
            (&label, &label),
            &[base],
            0,
            size,
            guard,
            &narrow(&base),
            &[],
            |out| {
                implementation(
                    subpel_predict_block_compound_intermediate_route_with(
                        source.backend,
                        source.view,
                        &base,
                        None,
                        out,
                        size,
                    )
                    .unwrap(),
                )
            },
            |out| {
                subpel_predict_block_compound_intermediate_into_with(
                    source.backend,
                    black_box(source.view),
                    black_box(&base),
                    None,
                    out,
                    size,
                )
                .unwrap();
            },
        );
    }
    for (name, weight) in [("compound-average", 8), ("compound-weighted", 6)] {
        if weight != 8 && size != 8 {
            continue;
        }
        let label = format!("{prefix}/{name}{suffix}");
        if !selected_case(&label) {
            continue;
        }
        let first_values = source.prep(&other);
        let first: Vec<P> = first_values
            .iter()
            .map(|&v| P::try_from(v).unwrap())
            .collect();
        source.check(
            (&label, &label),
            &[other, base],
            weight,
            size,
            T::try_from_u16(GUARD).unwrap(),
            &source.blend(&other, &base, weight),
            &first_values,
            |out| {
                implementation(
                    subpel_predict_block_compound_average_route_with(
                        source.backend,
                        source.view,
                        &base,
                        &first,
                        weight,
                        None,
                        out,
                        size,
                    )
                    .unwrap(),
                )
            },
            |out| {
                subpel_predict_block_compound_average_strided_into_with(
                    source.backend,
                    black_box(source.view),
                    black_box(&base),
                    black_box(&first),
                    weight,
                    None,
                    out,
                    size,
                )
                .unwrap();
            },
        );
    }
}

pub(super) fn bilinear<T: ReconSample>(
    backend: SimdBackend,
    pixels: &[T],
    view: &PlaneSlice<'_, T>,
    p: &SubpelPredictParams,
) {
    let label = "subpel/8/bilinear16";
    if !selected_case(label) {
        return;
    }
    let source = Source::new(backend, pixels, view);
    let expected = reference_subpel(&source.words, 64, 64, p);
    source.check(
        (label, label),
        &[*p],
        0,
        16,
        GUARD,
        &expected,
        &[],
        |out| {
            implementation(subpel_predict_bilinear_u8_route_with(
                backend, view, p, out, 16,
            ))
        },
        |out| {
            assert!(subpel_predict_bilinear_u8_with(
                backend,
                black_box(view),
                black_box(p),
                out,
                16
            ));
        },
    );
}

pub(super) fn cells<T: ReconSample + Eq + Debug>(
    backend: SimdBackend,
    depth: BitDepth,
    pixels: &[T],
    view: &PlaneSlice<'_, T>,
    params: [&SubpelPredictParams; 2],
) {
    let source = Source::new(backend, pixels, view);
    for (size, paired) in [(4, false), (8, false), (8, true)] {
        let case = if paired { "paired-partial" } else { "four" };
        let label = format!("subpel/{}/cells{size}-{case}", depth.bits());
        if !selected_case(&label) {
            continue;
        }
        let side = size * 2;
        let area = side * side;
        let guard = T::try_from_u16(GUARD).unwrap();
        let mut output = [vec![guard; area + 2], vec![guard; area + 2]];
        let mut expected = output.clone();
        let positions = [[0, 0], [0, size], [size, 0], [size, size]];
        let mut cells = CompoundCells::default();
        let mut inputs = Vec::new();
        for (index, [row, col]) in positions.into_iter().enumerate() {
            let pair = params.map(|p| SubpelPredictParams {
                interp: InterpolationFilter::EightTap,
                w: size,
                h: size,
                start_x: p.start_x + if paired { index as i32 * 320 } else { 0 },
                ..*p
            });
            assert!(cells.push(
                [row, col],
                pair.map(|p| ([p.start_x, p.start_y], [0, 0, 63, 63]))
            ));
            inputs.extend(pair.iter().map(geometry));
            let samples = source.blend(&pair[0], &pair[1], 8);
            for (p, plane) in expected.iter_mut().enumerate() {
                if p == 1 && (!paired || row != 0) {
                    continue;
                }
                for (y, line) in samples.chunks_exact(size).enumerate() {
                    let at = 1 + (row + y) * side + col;
                    plane[at..at + size].copy_from_slice(line);
                }
            }
        }
        let descriptor = format!(
            r#"{{"version":1,"operation":"compound-cells","bit_depth":{},"source_shape":[64,64],"source_stride":64,"destination_stride":{side},"destination_offset":1,"destination_spans":[{area},{}],"cell_size":{size},"positions":{positions:?},"predictions":[{}],"forward_weight":8,"guard":{GUARD},"seed":{SAMPLE_SEED},"mutable_state":"overwrite","pixels_per_call":{},"parity":true}}"#,
            depth.bits(),
            if paired { area / 2 } else { 0 },
            inputs.join(","),
            area + if paired { area / 2 } else { 0 }
        );
        let hash = fingerprint(
            source
                .words
                .iter()
                .flat_map(|x| x.to_le_bytes())
                .chain(descriptor.bytes()),
        );
        let views = [*view; 2];
        let (written, paths) = subpel_compound_cells_route_with(
            backend,
            cell_planes(&views, &mut output, side, paired),
            InterpolationFilter::EightTap,
            size,
            &mut cells,
            (8, depth),
        );
        let masks = [[15, 0, 0, 0], [if paired { 3 } else { 0 }, 0, 0, 0]];
        assert_eq!(written, masks);
        for plane in &mut output {
            plane.fill(guard);
        }
        let implementation = routes(&paths);
        let fixture = motion_fixture(&label, &descriptor, hash, &implementation, true);
        kernel_timing::checked_case(
            &label,
            &fixture,
            &mut output,
            |dst| {
                subpel_compound_cells_with(
                    backend,
                    cell_planes(&views, dst, side, paired),
                    InterpolationFilter::EightTap,
                    size,
                    black_box(&mut cells),
                    (8, depth),
                )
            },
            |dst, written| {
                assert_eq!(written, masks, "{label}");
                assert_eq!(dst, &expected, "{label}");
            },
        );
    }
}

type CellOutput<'a, 'v, T> = Option<(&'a [PlaneSlice<'v, T>; 2], &'a mut [T], usize)>;

fn cell_planes<'a, 'v, T: ReconSample>(
    views: &'a [PlaneSlice<'v, T>; 2],
    [first, second]: &'a mut [Vec<T>; 2],
    side: usize,
    paired: bool,
) -> [CellOutput<'a, 'v, T>; 2] {
    let area = side * side;
    [
        Some((views, &mut first[1..=area], side)),
        paired.then(|| (views, &mut second[1..=area / 2], side)),
    ]
}
