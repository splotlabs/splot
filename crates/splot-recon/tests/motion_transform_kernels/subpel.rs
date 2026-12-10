// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use kernel_timing::{Fixture, KernelSource, checked_case, fingerprint, selected_case};
use std::fmt::Debug;
use subpel_oracle::{
    blend_compound_average_weighted_sample, reference_subpel, reference_subpel_compound,
};

const GUARD: u16 = 165;
type Selection = (SimdPolicy, ResolvedBackend);

pub(super) fn fixture<'a>(
    (policy, resolved): Selection,
    label: &'a str,
    descriptor: &'a str,
    digest: u64,
    implementation: &'a str,
) -> Fixture<'a> {
    Fixture {
        workload_id: label,
        descriptor,
        input_fingerprint: digest,
        requested_policy: policy.as_str(),
        resolved_backend: resolved.name(),
        implementation,
        source: KernelSource::Composite,
        production_dispatch: true,
    }
}

fn descriptor_params(params: &SubpelPredictParams) -> String {
    format!(
        r#"{{"filter":"{:?}","start_q10":[{},{}],"step_q10":[{},{}],"bounds":[{},{},{},{}]}}"#,
        params.interp,
        params.start_x,
        params.start_y,
        params.step_x,
        params.step_y,
        params.first_x,
        params.first_y,
        params.last_x,
        params.last_y,
    )
}

struct Source<'a, T: ReconSample> {
    selection: Selection,
    view: PlaneSlice<'a, T>,
    words: Vec<u16>,
}

impl<T: ReconSample> Source<'_, T> {
    fn prep(&self, params: &SubpelPredictParams) -> Vec<i32> {
        reference_subpel_compound(&self.words, 64, 64, params)
    }

    fn blend(&self, [left, right]: [&SubpelPredictParams; 2], weight: i16) -> Vec<T> {
        self.prep(left)
            .into_iter()
            .zip(self.prep(right))
            .map(|(left_sample, right_sample)| {
                T::try_from_u16(blend_compound_average_weighted_sample(
                    left_sample,
                    right_sample,
                    left.bit_depth,
                    weight,
                ))
                .unwrap()
            })
            .collect()
    }

    #[expect(clippy::too_many_arguments)]
    fn checked<O: Copy + Eq + Debug>(
        &self,
        label: &str,
        params: &[SubpelPredictParams],
        guard: O,
        weight: i16,
        intermediate: &[i32],
        expected: &[O],
        mut call: impl FnMut(&mut [O]),
    ) {
        let p = params[0];
        let predictions = params
            .iter()
            .map(descriptor_params)
            .collect::<Vec<_>>()
            .join(",");
        let descriptor = format!(
            r#"{{"version":1,"parity":true,"bit_depth":{},"shape":[{},{}],"source_shape":[64,64],"strides":[64,{}],"source_bytes_per_sample":{},"output_bytes_per_sample":{},"destination_offset":1,"guard":{GUARD},"predictions":[{predictions}],"seed":{SAMPLE_SEED},"forward_weight":{weight},"intermediate_count":{},"pixels_per_call":{}}}"#,
            p.bit_depth.bits(),
            p.w,
            p.h,
            p.w,
            size_of::<T>(),
            size_of::<O>(),
            intermediate.len(),
            expected.len(),
        );
        let digest = fingerprint(
            self.words
                .iter()
                .flat_map(|x| x.to_le_bytes())
                .chain(intermediate.iter().flat_map(|x| x.to_le_bytes())),
        );
        let isa = self.selection.1.backend().kind().as_str();
        let operation = label.rsplit('/').next().unwrap();
        let implementation = format!("subpel.{operation}.{}.{isa}", T::TYPE_NAME);
        let fixture = fixture(self.selection, label, &descriptor, digest, &implementation);
        checked_case(
            label,
            &fixture,
            &mut vec![guard; expected.len() + 2][..],
            |dst| {
                call(&mut dst[1..]);
            },
            |dst, ()| {
                assert_eq!(dst[0], guard, "{label}: leading guard");
                assert_eq!(dst[expected.len() + 1], guard, "{label}: trailing guard");
                assert_eq!(&dst[1..=expected.len()], expected, "{label}");
            },
        );
    }
}

pub(super) fn cases<T: ReconSample + Eq + Debug>(selection: Selection, depth: BitDepth) {
    let pixels = samples::<T>(depth);
    let source = Source {
        selection,
        view: PlaneSlice::from_contiguous(&pixels, 64, 64).unwrap(),
        words: pixels.iter().map(|x| x.to_u16()).collect(),
    };
    let backend = selection.1.backend();
    let guard = T::try_from_u16(GUARD).unwrap();
    for size in [4, 8, 16, 32] {
        let base = predict_params(depth, size);
        let prefix = format!("subpel/{}/{size}x{size}", depth.bits());
        let phase = [base.start_x, base.start_y];
        for (case, [x, y], step_x) in [
            ("copy", [12288; 2], 1024),
            ("horizontal", [phase[0], 12288], 1024),
            ("vertical", [12288, phase[1]], 1024),
            ("two-pass", phase, 1024),
            ("scaled", phase, 1100),
            ("border", [-320, -640], 1024),
        ] {
            let label = format!("{prefix}/{case}");
            if !selected_case(&label) {
                continue;
            }
            let params = SubpelPredictParams {
                start_x: x,
                start_y: y,
                step_x,
                ..base
            };
            let expected: Vec<_> = reference_subpel(&source.words, 64, 64, &params)
                .into_iter()
                .map(|x| T::try_from_u16(x).unwrap())
                .collect();
            source.checked(&label, &[params], guard, 0, &[], &expected, |dst| {
                subpel_predict_block_strided_into_with(
                    backend,
                    black_box(&source.view),
                    black_box(&params),
                    dst,
                    size,
                )
                .unwrap();
            });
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
        let second = SubpelPredictParams {
            start_x: 15360,
            ..integer
        };
        for (case, [a, b], forward) in [
            ("compound-pair", [base, other], 8),
            ("compound-fullpel-average", [integer, second], 8),
            ("compound-fullpel-weighted", [integer, second], 6),
        ] {
            let label = format!("{prefix}/{case}");
            if (case != "compound-pair" && size > 8) || !selected_case(&label) {
                continue;
            }
            let expected = source.blend([&a, &b], forward);
            source.checked(&label, &[a, b], guard, forward, &[], &expected, |dst| {
                assert!(
                    subpel_predict_block_compound_average_fast_validated_strided_into_with(
                        backend,
                        black_box(&source.view),
                        black_box(&a),
                        black_box(&source.view),
                        black_box(&b),
                        forward,
                        dst,
                        size,
                    )
                    .unwrap()
                );
            });
        }
        intermediate::<T, i32>(&source, &prefix, base, other, "");
        if depth == BitDepth::Eight {
            intermediate::<T, i16>(&source, &prefix, base, other, "-i16");
        }
    }
    let p = SubpelPredictParams {
        interp: InterpolationFilter::Bilinear,
        ..predict_params(depth, 16)
    };
    let label = "subpel/8/bilinear16";
    if depth == BitDepth::Eight && selected_case(label) {
        let expected = reference_subpel(&source.words, 64, 64, &p);
        source.checked(label, &[p], GUARD, 0, &[], &expected, |dst| {
            assert!(subpel_predict_bilinear_u8_with(
                backend,
                black_box(&source.view),
                black_box(&p),
                dst,
                16
            ));
        });
    }
    cells(&source, p);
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
    let backend = source.selection.1.backend();
    let size = base.w;
    let label = format!("{prefix}/compound-prep{suffix}");
    let narrow = |samples: &[i32]| {
        samples
            .iter()
            .map(|&x| P::try_from(x).unwrap())
            .collect::<Vec<_>>()
    };
    if selected_case(&label) {
        source.checked(
            &label,
            &[base],
            P::try_from(i32::from(GUARD)).unwrap(),
            0,
            &[],
            &narrow(&source.prep(&base)),
            |dst| {
                subpel_predict_block_compound_intermediate_into_with(
                    backend,
                    black_box(&source.view),
                    black_box(&base),
                    None,
                    dst,
                    size,
                )
                .unwrap();
            },
        );
    }
    let label = format!("{prefix}/compound-average{suffix}");
    if selected_case(&label) {
        let first = source.prep(&other);
        let prepared = narrow(&first);
        let expected = source.blend([&other, &base], 8);
        source.checked(
            &label,
            &[other, base],
            T::try_from_u16(GUARD).unwrap(),
            8,
            &first,
            &expected,
            |dst| {
                subpel_predict_block_compound_average_strided_into_with(
                    backend,
                    black_box(&source.view),
                    black_box(&base),
                    black_box(&prepared),
                    8,
                    None,
                    dst,
                    size,
                )
                .unwrap();
            },
        );
    }
}

fn cells<T: ReconSample + Eq + Debug>(source: &Source<'_, T>, base: SubpelPredictParams) {
    let backend = source.selection.1.backend();
    let isa = backend.kind().as_str();
    let depth = base.bit_depth;
    let words = &source.words;
    let guard = T::try_from_u16(GUARD).unwrap();
    for size in [4, 8] {
        let label = format!("subpel/{}/cells{size}-four", depth.bits());
        if !selected_case(&label) {
            continue;
        }
        let params = SubpelPredictParams {
            interp: InterpolationFilter::EightTap,
            w: size,
            h: size,
            ..base
        };
        let other = SubpelPredictParams {
            start_x: params.start_x + 1200,
            ..params
        };
        let side = size * 2;
        let area = side * side;
        let positions = [[0, 0], [0, size], [size, 0], [size, size]];
        let mut cells = CompoundCells::default();
        for position in positions {
            assert!(cells.push(
                position,
                [params, other].map(|p| ([p.start_x, p.start_y], [0, 0, 63, 63]))
            ));
        }
        let descriptor = format!(
            r#"{{"version":1,"parity":true,"bit_depth":{},"shape":[{side},{side}],"positions":{positions:?},"cell_size":{size},"strides":[64,{side}],"source_shape":[64,64],"destination_offset":1,"predictions":[{},{}],"forward_weight":8,"guard":{GUARD},"seed":{SAMPLE_SEED},"pixels_per_call":{area}}}"#,
            depth.bits(),
            descriptor_params(&params),
            descriptor_params(&other),
        );
        let digest = fingerprint(words.iter().flat_map(|x| x.to_le_bytes()));
        let implementation = format!("subpel.grouped-compound.{}.{isa}", T::TYPE_NAME);
        let fixture = fixture(
            source.selection,
            &label,
            &descriptor,
            digest,
            &implementation,
        );
        let views = [source.view; 2];
        checked_case(
            &label,
            &fixture,
            &mut vec![guard; area + 2],
            |dst| {
                subpel_compound_cells_with(
                    backend,
                    [Some((&views, &mut dst[1..=area], side)), None],
                    InterpolationFilter::EightTap,
                    size,
                    black_box(&mut cells),
                    (8, depth),
                )
            },
            |dst, written| {
                assert_eq!(written, [[15, 0, 0, 0], [0; 4]], "{label}");
                let expected = source.blend([&params, &other], 8);
                assert_eq!([dst[0], dst[area + 1]], [guard; 2], "{label}: guards");
                for (i, &actual) in dst[1..=area].iter().enumerate() {
                    assert_eq!(
                        actual,
                        expected[(i / side % size) * size + i % size],
                        "{label}: sample {i}"
                    );
                }
            },
        );
    }
}
