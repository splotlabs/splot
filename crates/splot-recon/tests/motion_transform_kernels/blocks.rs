// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! On AArch64, byte DCTs enter `add_small` and the 16×16 byte average enters `fullpel`.
//! The same selectors at ten bits use word output. Only byte frame output pairs U and V.
//! Frame timings include luma. The filtered byte jobs use the host's NEON dot-product dispatch.

use super::*;

const RESIDUAL_8X4: [i32; 32] = [
    18, -65, -21, 36, -52, 43, -31, 4, 9, 21, 2, 8, 7, 1, 15, -28, 11, -13, 11, 2, 5, 9, -4, 39,
    -11, 27, -50, 53, -51, 25, 15, -163,
];
const RESIDUAL_4X8: [i32; 32] = [
    23, 12, -48, 3, -4, 6, 17, -33, -1, 25, -24, 5, -33, 23, -9, -156, 37, -52, 57, -21, 4, -16,
    27, 40, 31, 4, 4, 11, -53, -48, 57, -15,
];

#[test]
#[ignore = "isolated kernel timing"]
fn rectangular_dct() {
    let backend = selected_backend().backend();
    rectangular_add::<u8>(backend, BitDepth::Eight);
    rectangular_add::<u16>(backend, BitDepth::Ten);
}

fn rectangular_add<T: ReconSample>(backend: SimdBackend, depth: BitDepth) {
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
        let mut run = || {
            assert!(add.add_onto_with(
                backend,
                black_box(&prediction),
                black_box(&quant),
                (Some(flat), depth),
                black_box(&mut dst[1..]),
                stride,
                &mut scratch,
            ));
        };
        run();
        measure(&label, run);
        check_samples(&label, &dst, &expected);
    }
}

#[test]
#[ignore = "isolated kernel timing"]
fn compound_blocks() {
    let backend = selected_backend().backend();
    compound::<u8>(backend, BitDepth::Eight);
    compound::<u16>(backend, BitDepth::Ten);
}

fn compound<T: ReconSample>(backend: SimdBackend, depth: BitDepth) {
    let pixels = samples::<T>(depth);
    let view = PlaneSlice::from_contiguous(&pixels, 64, 64).unwrap();
    for (size, case, left, right, phase, weight) in [
        (16, "compound-fullpel-average", 12, 15, 0, 8),
        (16, "compound-fullpel-weighted", 12, 15, 0, 6),
        (8, "compound-clamped-halfpel", -2, 15, 512, 8),
    ] {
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
        let label = format!("subpel/{}/{size}x{size}/{case}", depth.bits());
        if !kernel_timing::selected_case(&label) {
            continue;
        }
        let descriptor = format!(
            r#"{{"version":1,"operation":"compound-pair","bit_depth":{},"shape":[{size},{size}],"source_shape":[64,64],"strides":[64,{stride}],"destination_offset":1,"guard":165,"seed":{SAMPLE_SEED},"filter":"bilinear","start_q10":[[{},{}],[{},{}]],"step_q10":[1024,1024],"bounds":[0,0,63,63],"forward_weight":{weight},"mutable_state":"overwrite","pixels_per_call":{},"parity":true}}"#,
            depth.bits(),
            first.start_x,
            first.start_y,
            second.start_x,
            second.start_y,
            size * size
        );
        let hash = kernel_timing::fingerprint(
            pixels
                .iter()
                .flat_map(|v| v.to_u16().to_le_bytes())
                .chain(descriptor.bytes()),
        );
        let (written, paths) = subpel_predict_block_compound_pair_route_with(
            backend,
            &view,
            &first,
            &view,
            &second,
            weight as i16,
            &mut dst[1..],
            stride,
        )
        .unwrap();
        assert!(written);
        dst.fill(T::try_from_u16(165).unwrap());
        checked_motion(
            &label,
            &descriptor,
            hash,
            &interpolation::routes(&paths),
            &mut dst,
            |out| {
                assert!(
                    subpel_predict_block_compound_average_fast_validated_strided_into_with(
                        backend,
                        black_box(&view),
                        black_box(&first),
                        black_box(&view),
                        black_box(&second),
                        weight as i16,
                        black_box(&mut out[1..]),
                        stride
                    )
                    .unwrap()
                );
            },
            |out| check_samples(&label, out, &expected),
        );
    }
}

#[test]
#[ignore = "isolated kernel timing"]
fn filtered_planes() {
    let backend = selected_backend().backend();
    frame_blocks::<u8>(backend, BitDepth::Eight);
    frame_blocks::<u16>(backend, BitDepth::Ten);
}

fn frame_blocks<T: ReconSample>(backend: SimdBackend, depth: BitDepth) {
    const SIDE: usize = 24;
    let pixels = samples::<T>(depth);
    let planes = pixels.as_chunks::<{ SIDE * SIDE }>().0;
    let views: [[_; 2]; 3] = std::array::from_fn(|p| {
        [0, 1].map(|r| PlaneSlice::from_contiguous(&planes[2 * p + r], SIDE, SIDE).unwrap())
    });
    let [luma_refs, chroma_u, chroma_v] = views.each_ref().map(<[_; 2]>::each_ref);
    for (size, compound, halfpel, format) in [
        (16, false, true, PixelFormat::Yuv444),
        (8, true, true, PixelFormat::Yuv444),
        (16, true, true, PixelFormat::Yuv444),
        (16, false, false, PixelFormat::Yuv444),
        (16, true, true, PixelFormat::Yuv420),
    ] {
        let case = if compound { "compound" } else { "put" };
        let sampling = if format == PixelFormat::Yuv420 {
            "yuv420"
        } else {
            "yuv444"
        };
        let phase = if halfpel { "halfpel" } else { "fullpel" };
        let label = format!(
            "subpel/{}/{size}x{size}/{sampling}-{phase}-{case}",
            depth.bits()
        );
        if !kernel_timing::selected_case(&label) {
            continue;
        }
        let info = DecodedFrameInfo::new(
            OutputIndex::new(0),
            depth,
            format,
            PlaneSize::new(SIDE, SIDE).unwrap(),
            PlaneRect::new(0, 0, SIDE, SIDE).unwrap(),
        )
        .unwrap();
        let rect = PlaneRect::new(3, 2, size, size).unwrap();
        let chroma_rect = if format == PixelFormat::Yuv420 {
            PlaneRect::new(1, 1, size / 2, size / 2).unwrap()
        } else {
            rect
        };
        let positions = [4, 6].map(|x| [(x << 10) + if halfpel { 512 } else { 0 }, 4 << 10]);
        let puts = |rect| {
            positions.map(|start| UnscaledPut {
                rect,
                start,
                last: [SIDE as i32 - 1; 2],
            })
        };
        let luma = puts(rect);
        let chroma = puts(chroma_rect);
        let mut workspace =
            CurrentFrameWorkspace::<T>::new(info, T::try_from_u16(165).unwrap()).unwrap();
        let layouts = [PlaneId::Y, PlaneId::U, PlaneId::V]
            .map(|id| workspace.plane(id).unwrap().stride_samples());
        let descriptor = format!(
            r#"{{"version":1,"operation":"frame-{case}","bit_depth":{},"format":"{sampling}","source_shape":[24,24],"source_stride":24,"destination_strides":{layouts:?},"luma_rect":[3,2,{size},{size}],"chroma_rect":[{},{},{},{}],"start_q10":{positions:?},"step_q10":[1024,1024],"filter":"bilinear","forward_weight":8,"guard":165,"seed":{SAMPLE_SEED},"mutable_state":"overwrite","pixels_per_call":{},"parity":true}}"#,
            depth.bits(),
            chroma_rect.x(),
            chroma_rect.y(),
            chroma_rect.width(),
            chroma_rect.height(),
            size * size + 2 * chroma_rect.width() * chroma_rect.height()
        );
        let hash = kernel_timing::fingerprint(
            planes[..6]
                .iter()
                .flatten()
                .flat_map(|v| v.to_u16().to_le_bytes())
                .chain(descriptor.bytes()),
        );
        let interp = InterpolationFilter::Bilinear;
        let mut probe =
            CurrentFrameWorkspace::<T>::new(info, T::try_from_u16(165).unwrap()).unwrap();
        let mut surface = CurrentFrameSurface::Frame(&mut probe);
        let (written, paths) = if compound {
            subpel_compound_block_route_with(
                backend,
                &mut surface,
                interp,
                8,
                (luma_refs, luma),
                Some(([chroma_u, chroma_v], chroma)),
            )
        } else {
            subpel_put_block_route_with(
                backend,
                &mut surface,
                interp,
                (luma_refs[0], luma[0]),
                Some(([chroma_u[0], chroma_v[0]], chroma[0])),
            )
        };
        assert_eq!(written, [true; 2]);
        checked_motion(
            &label,
            &descriptor,
            hash,
            &interpolation::routes(&paths),
            &mut workspace,
            |workspace| {
                let mut surface = CurrentFrameSurface::Frame(workspace);
                let written = if compound {
                    subpel_compound_block_with(
                        backend,
                        black_box(&mut surface),
                        interp,
                        8,
                        (luma_refs, black_box(luma)),
                        Some(([chroma_u, chroma_v], black_box(chroma))),
                    )
                } else {
                    subpel_put_block_with(
                        backend,
                        black_box(&mut surface),
                        interp,
                        (luma_refs[0], black_box(luma[0])),
                        Some(([chroma_u[0], chroma_v[0]], black_box(chroma[0]))),
                    )
                };
                assert_eq!(written, [true; 2]);
            },
            |workspace| {
                for (p, id) in [PlaneId::Y, PlaneId::U, PlaneId::V].into_iter().enumerate() {
                    let plane = workspace.plane(id).unwrap();
                    let target = if p == 0 { rect } else { chroma_rect };
                    let mut expected = vec![165; plane.samples().len()];
                    for y in 0..target.height() {
                        for x in 0..target.width() {
                            let sum = |r: usize| {
                                let at = (4 + y) * SIDE + 4 + 2 * r + x;
                                let src = &planes[2 * p + r];
                                src[at].to_u16() + src[at + usize::from(halfpel)].to_u16()
                            };
                            let value = if compound {
                                (sum(0) + sum(1) + 2) / 4
                            } else {
                                sum(0).div_ceil(2)
                            };
                            expected[(target.y() + y) * plane.stride_samples() + target.x() + x] =
                                value;
                        }
                    }
                    check_samples(&label, plane.samples(), &expected);
                }
            },
        );
    }
}
