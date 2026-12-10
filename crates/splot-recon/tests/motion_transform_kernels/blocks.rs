// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! On AArch64, byte DCTs enter `add_small` and the 16×16 byte average enters `fullpel`.
//! The same selectors at ten bits use word output. Only byte frame output pairs U and V.
//! Frame timings include luma. The filtered byte jobs use the host's NEON dot-product dispatch.

use super::*;
use kernel_timing::{checked_case, fingerprint, selected_case};
use std::fmt::Debug;

const RESIDUAL_8X4: [i32; 32] = [
    18, -65, -21, 36, -52, 43, -31, 4, 9, 21, 2, 8, 7, 1, 15, -28, 11, -13, 11, 2, 5, 9, -4, 39,
    -11, 27, -50, 53, -51, 25, 15, -163,
];
const RESIDUAL_4X8: [i32; 32] = [
    23, 12, -48, 3, -4, 6, 17, -33, -1, 25, -24, 5, -33, 23, -9, -156, 37, -52, 57, -21, 4, -16,
    27, 40, 31, 4, 4, 11, -53, -48, 57, -15,
];

fn checked_block<S: ?Sized, R: Debug + Eq>(
    label: &str,
    fixture: &Fixture<'_>,
    state: &mut S,
    run: impl FnMut(&mut S) -> R,
    (expected, check): (R, impl Fn(&S)),
) {
    checked_case(label, fixture, state, run, |state, actual| {
        assert_eq!(actual, expected, "{label}: unexpected result");
        check(state);
    });
    if std::env::var_os("SPLOT_KERNEL_LIST").is_none()
        && std::env::var_os("SPLOT_KERNEL_VERIFY").is_none()
    {
        check(state);
    }
}

#[test]
#[ignore = "isolated kernel timing"]
fn rectangular_dct() {
    let selection = policy_and_backend();
    rectangular_add::<u8>(selection, BitDepth::Eight);
    rectangular_add::<u16>(selection, BitDepth::Ten);
}

fn rectangular_add<T: ReconSample>(
    (policy, resolved): (SimdPolicy, ResolvedBackend),
    depth: BitDepth,
) {
    let backend = resolved.backend();
    let quant: [i32; 32] = std::array::from_fn(|i| (i as i32 * 23 + 5) % 41 - 20);
    let flat = FlatDequant::new(96, 224, 1).unwrap();
    let max = depth.max_sample();
    let prediction: [T; 32] =
        std::array::from_fn(|i| T::try_from_u16([max / 2, 0, max, max / 3][i % 4]).unwrap());
    let mut scratch = [[0; 1024]; 2];
    for (w, h, residual) in [(8usize, 4usize, RESIDUAL_8X4), (4, 8, RESIDUAL_4X8)] {
        let add = InverseTransformAdd::new(0, w.ilog2(), h.ilog2(), false).unwrap();
        let stride = w + 3;
        let mut expected = vec![165; 2 + h * stride];
        for (i, delta) in residual.into_iter().enumerate() {
            expected[1 + i / w * stride + i % w] =
                (i32::from(prediction[i].to_u16()) + delta).clamp(0, i32::from(max)) as u16;
        }
        let mut dst = vec![T::try_from_u16(165).unwrap(); expected.len()];
        let label = format!("transform/{}/{w}x{h}/add-onto-dct", depth.bits());
        if !selected_case(&label) {
            continue;
        }
        let descriptor = format!(
            concat!(
                "{{\"version\":1,\"operation\":\"inverse-transform-add-onto\",\"bit_depth\":{},",
                "\"shape\":[{w},{h}],\"strides\":[{stride}],\"offsets\":[1],\"units\":\"samples\",",
                "\"sample_bytes\":{},\"coefficient_count\":32,\"dc_quant\":96,\"ac_quant\":224,\"dq_denom\":1,",
                "\"guard\":165,\"mutable_state\":\"copy-before-add\",\"cache_mode\":\"repeated\",",
                "\"blocks_per_call\":1,\"pixels_per_call\":32,\"parity\":true}}"
            ),
            depth.bits(),
            size_of::<T>(),
            w = w,
            h = h,
            stride = stride
        );
        let fixture = production_fixture(
            (policy, resolved),
            &label,
            &descriptor,
            fingerprint(
                quant.iter().flat_map(|v| v.to_le_bytes()).chain(
                    prediction
                        .iter()
                        .chain(&dst)
                        .flat_map(|v| v.to_u16().to_le_bytes()),
                ),
            ),
            ("transform.add-onto-with", KernelSource::Composite),
        );
        checked_block(
            &label,
            &fixture,
            &mut dst[..],
            |dst| {
                add.add_onto_with(
                    backend,
                    black_box(&prediction),
                    black_box(&quant),
                    (Some(flat), depth),
                    black_box(&mut dst[1..]),
                    stride,
                    &mut scratch,
                )
            },
            (true, |dst| check_samples(&label, dst, &expected)),
        );
    }
}

#[test]
#[ignore = "isolated kernel timing"]
fn checked_word_prediction() {
    let (policy, resolved) = policy_and_backend();
    let shape = InverseTransformAdd::new(0, 2, 3, false).unwrap();
    for (name, last) in [("at-limit", 255u16), ("over-limit", 256)] {
        let label = format!("transform/8/4x8/put-word-prediction/{name}");
        if !selected_case(&label) {
            continue;
        }
        let mut prediction: [u16; 32] = std::array::from_fn(|i| (i * 43 % 251) as u16);
        prediction[31] = last;
        let mut out = [0x5aa5; 58];
        let desc = format!(
            r#"{{"version":1,"parity":true,"shape":[4,8],"bit_depth":8,"sample_type":"u16","destination_offset":1,"stride":7,"range_limit":255,"last_sample":{last},"guard":23205,"blocks_per_call":1,"prediction_samples":32}}"#
        );
        let fixture = production_fixture(
            (policy, resolved),
            &label,
            &desc,
            fingerprint(prediction.iter().chain(&out).flat_map(|x| x.to_le_bytes())),
            ("transform.put-prediction-with", KernelSource::Composite),
        );
        checked_case(
            &label,
            &fixture,
            &mut out,
            |out| {
                shape.put_prediction_with(
                    resolved.backend(),
                    black_box(&prediction),
                    BitDepth::Eight,
                    &mut out[1..],
                    7,
                )
            },
            |out, accepted| {
                let valid = prediction.iter().all(|&x| x <= 255);
                let mut expected = [0x5aa5; 58];
                if valid {
                    for (i, &sample) in prediction.iter().enumerate() {
                        expected[1 + i / 4 * 7 + i % 4] = sample;
                    }
                }
                assert_eq!(accepted, valid, "{label}");
                assert_eq!(out, &expected, "{label}");
            },
        );
    }
}

#[test]
#[ignore = "isolated kernel timing"]
fn compound_blocks() {
    let selection = policy_and_backend();
    compound::<u8>(selection, BitDepth::Eight);
    compound::<u16>(selection, BitDepth::Ten);
}

fn compound<T: ReconSample>(selection: (SimdPolicy, ResolvedBackend), depth: BitDepth) {
    let backend = selection.1.backend();
    let isa = backend.kind().as_str();
    let pixels = samples::<T>(depth);
    let view = PlaneSlice::from_contiguous(&pixels, 64, 64).unwrap();
    let digest = fingerprint(pixels.iter().flat_map(|x| x.to_u16().to_le_bytes()));
    for (size, case, left, right, phase, weight) in [
        (16, "compound-fullpel-average", 12, 15, 0, 8),
        (16, "compound-fullpel-weighted", 12, 15, 0, 6),
        (8, "compound-clamped-halfpel", -2, 15, 512, 8),
    ] {
        let label = format!("subpel/{}/{size}x{size}/{case}", depth.bits());
        if !selected_case(&label) {
            continue;
        }
        let [first, second] = [left, right].map(|x| SubpelPredictParams {
            interp: InterpolationFilter::Bilinear,
            start_x: (x << 10) + phase,
            start_y: 12 << 10,
            ..predict_params(depth, size)
        });
        let stride = size + 3;
        let mut expected = vec![165; 2 + stride * size];
        for y in 0..size {
            for x in 0..size {
                let sample = |origin: i32, tap: i32| {
                    let col = (origin + x as i32 + tap).max(0) as usize;
                    pixels[(12 + y) * 64 + col].to_u16()
                };
                let tap = i32::from(phase != 0);
                let a = sample(left, 0) + sample(left, tap);
                let b = sample(right, 0) + sample(right, tap);
                expected[1 + y * stride + x] = (weight * a + (16 - weight) * b + 16) / 32;
            }
        }
        let mut dst = vec![T::try_from_u16(165).unwrap(); expected.len()];
        let descriptor = format!(
            r#"{{"version":1,"parity":true,"bit_depth":{},"shape":[{size},{size}],"source_shape":[64,64],"strides":[64,{stride}],"destination_offset":1,"filter":"Bilinear","positions_q10":[[{},12288],[{},12288]],"forward_weight":{weight},"guard":165,"seed":{SAMPLE_SEED},"pixels_per_call":{}}}"#,
            depth.bits(),
            first.start_x,
            second.start_x,
            size * size,
        );
        let implementation = format!("subpel.{case}.{}.{isa}", T::TYPE_NAME);
        let fixture = production_fixture(
            selection,
            &label,
            &descriptor,
            digest,
            (&implementation, KernelSource::Composite),
        );
        checked_block(
            &label,
            &fixture,
            &mut dst[..],
            |dst| {
                assert!(
                    subpel_predict_block_compound_average_fast_validated_strided_into_with(
                        backend,
                        black_box(&view),
                        black_box(&first),
                        black_box(&view),
                        black_box(&second),
                        weight as i16,
                        &mut dst[1..],
                        stride,
                    )
                    .unwrap()
                );
            },
            ((), |dst| check_samples(&label, dst, &expected)),
        );
    }
}

#[test]
#[ignore = "isolated kernel timing"]
fn filtered_planes() {
    let selection = policy_and_backend();
    frame_blocks::<u8>(selection, BitDepth::Eight);
    frame_blocks::<u16>(selection, BitDepth::Ten);
}

fn frame_blocks<T: ReconSample>(selection: (SimdPolicy, ResolvedBackend), depth: BitDepth) {
    const SIDE: usize = 24;
    let backend = selection.1.backend();
    let isa = backend.kind().as_str();
    let pixels = samples::<T>(depth);
    let planes = pixels.as_chunks::<{ SIDE * SIDE }>().0;
    let digest = fingerprint(
        planes
            .iter()
            .take(6)
            .flatten()
            .flat_map(|x| x.to_u16().to_le_bytes()),
    );
    let views: [[_; 2]; 3] = std::array::from_fn(|p| {
        [0, 1].map(|r| PlaneSlice::from_contiguous(&planes[2 * p + r], SIDE, SIDE).unwrap())
    });
    let [luma, chroma_u, chroma_v] = views.each_ref().map(<[_; 2]>::each_ref);
    let info = DecodedFrameInfo::new(
        OutputIndex::new(0),
        depth,
        PixelFormat::Yuv444,
        PlaneSize::new(SIDE, SIDE).unwrap(),
        PlaneRect::new(0, 0, SIDE, SIDE).unwrap(),
    )
    .unwrap();
    for (size, compound) in [(16, false), (8, true), (16, true)] {
        let case = if compound { "compound" } else { "put" };
        let label = format!(
            "subpel/{}/{size}x{size}/yuv444-halfpel-{case}",
            depth.bits()
        );
        if !selected_case(&label) {
            continue;
        }
        let rect = PlaneRect::new(3, 2, size, size).unwrap();
        let puts = [4, 6].map(|x| UnscaledPut {
            rect,
            start: [(x << 10) + 512, 4 << 10],
            last: [SIDE as i32 - 1; 2],
        });
        let mut workspace =
            CurrentFrameWorkspace::<T>::new(info, T::try_from_u16(165).unwrap()).unwrap();
        let interp = InterpolationFilter::Bilinear;
        let descriptor = format!(
            r#"{{"version":1,"parity":true,"bit_depth":{},"shape":[{size},{size}],"source_shape":[{SIDE},{SIDE}],"source_stride":{SIDE},"format":"yuv444","origin":[3,2],"filter":"Bilinear","positions_q10":[[4608,4096],[6656,4096]],"forward_weight":8,"guard":165,"seed":{SAMPLE_SEED},"pixels_per_call":{}}}"#,
            depth.bits(),
            3 * size * size,
        );
        let implementation = format!("subpel.frame-{case}.{}.{isa}", T::TYPE_NAME);
        let fixture = production_fixture(
            selection,
            &label,
            &descriptor,
            digest,
            (&implementation, KernelSource::Composite),
        );
        checked_block(
            &label,
            &fixture,
            &mut workspace,
            |workspace| {
                let mut surface = CurrentFrameSurface::Frame(workspace);
                if compound {
                    subpel_compound_block_with(
                        backend,
                        black_box(&mut surface),
                        interp,
                        8,
                        (luma, black_box(puts)),
                        Some(([chroma_u, chroma_v], black_box(puts))),
                    )
                } else {
                    subpel_put_block_with(
                        backend,
                        black_box(&mut surface),
                        interp,
                        (luma[0], black_box(puts[0])),
                        Some(([chroma_u[0], chroma_v[0]], black_box(puts[0]))),
                    )
                }
            },
            ([true; 2], |workspace| {
                for (p, id) in [PlaneId::Y, PlaneId::U, PlaneId::V].into_iter().enumerate() {
                    let plane = workspace.plane(id).unwrap();
                    let mut expected = vec![165; plane.samples().len()];
                    for y in 0..size {
                        for x in 0..size {
                            let sum = |r: usize| {
                                let at = (4 + y) * SIDE + 4 + 2 * r + x;
                                let src = &planes[2 * p + r];
                                src[at].to_u16() + src[at + 1].to_u16()
                            };
                            let value = if compound {
                                (sum(0) + sum(1) + 2) / 4
                            } else {
                                sum(0).div_ceil(2)
                            };
                            expected[(rect.y() + y) * plane.stride_samples() + rect.x() + x] =
                                value;
                        }
                    }
                    check_samples(&format!("{label}/{id:?}"), plane.samples(), &expected);
                }
            }),
        );
    }
}
