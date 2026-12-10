// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{KernelSource, ResolvedBackend, black_box, measure, qualify, sample_bytes, samples};
use splot_recon::*;

/// Interintra includes restoring the fixed inter predictor. The `write_u16`
/// case measures the identical write alone. Constant residual alternates between
/// two in-range blocks by applying equal and opposite deltas.
pub(super) fn run<T: ReconSample>(host: ResolvedBackend, depth: BitDepth) {
    let backend = host.backend();
    let w = 16;
    let size = IntraRectBlockSize::new(4, 4).unwrap();
    let rect = PlaneRect::new(0, 0, w, w).unwrap();
    let frame = DecodedFrameInfo::new(
        OutputIndex::new(0),
        depth,
        PixelFormat::Monochrome,
        PlaneSize::new(w, w).unwrap(),
        rect,
    )
    .unwrap();
    let input = samples::<T>(w * w, depth);
    let mut surface = CurrentFrameWorkspace::new(frame, input[0]).unwrap();
    let label = |name| format!("recon/{name}/{}bit/{w}x{w}", depth.bits());
    let plane = PlaneId::Y;
    let mut mask = vec![0; w * w];
    measure(&label("wedge_subsample"), || {
        wedge_mask_into_with(
            backend,
            black_box(&mut mask),
            (w, w),
            (w * 2, w * 2),
            (1, false),
            (1, 1),
        )
        .unwrap();
    });
    let intra: Vec<_> = input.iter().rev().copied().collect();
    let words: Vec<_> = input.iter().map(|x| x.to_u16()).collect();
    let restore = |surface: &mut CurrentFrameWorkspace<T>| {
        CurrentFrameSurface::Frame(black_box(surface))
            .write_u16_rect_with(backend, plane, rect, black_box(&words), w)
            .unwrap();
    };
    measure(&label("interintra_smooth"), || {
        restore(&mut surface);
        black_box(&mut surface)
            .blend_smooth_interintra_rect_with(
                backend,
                plane,
                0,
                0,
                size,
                InterIntraMode::Smooth,
                &intra,
            )
            .unwrap();
    });
    measure(&label("interintra_wedge"), || {
        restore(&mut surface);
        black_box(&mut surface)
            .blend_wedge_interintra_rect_with(backend, plane, 0, 0, size, w, w, 1, 0, 0, &intra)
            .unwrap();
    });
    let storage = surface.plane(plane).unwrap().storage_size();
    let stride = surface.plane(plane).unwrap().stride_samples();
    let backing = surface.samples(plane).unwrap().to_vec();
    let max = depth.max_sample();
    let fill = input[0].to_u16();
    let expected = |values: &[u16], delta: u16| {
        let mut expected = backing.iter().map(|x| x.to_u16()).collect::<Vec<_>>();
        for (row, want) in values.chunks_exact(w).enumerate() {
            for (dst, src) in expected[row * stride..][..w].iter_mut().zip(want) {
                *dst = src + delta;
            }
        }
        expected
    };
    let check = |surface: &CurrentFrameWorkspace<T>, values: &[u16], delta| {
        super::check_output(surface.samples(plane).unwrap(), &expected(values, delta));
    };
    let descriptor = format!(
        r#"{{"version":1,"parity":true,"bit_depth":{},"width":{w},"height":{w},"source_stride":{w},"target_stride":{stride},"storage_width":{},"storage_height":{},"initial_sample":{fill},"samples":{}}}"#,
        depth.bits(),
        storage.width(),
        storage.height(),
        w * w
    );
    qualify(
        host,
        &label("write_u16"),
        &descriptor,
        sample_bytes(&words).chain(sample_bytes(&backing)),
        (
            if depth == BitDepth::Eight {
                "surface.checked-word-to-byte"
            } else {
                "surface.checked-word-copy"
            },
            KernelSource::Composite,
            true,
        ),
        &mut surface,
        restore,
        |surface| check(surface, &words, 0),
    );
    let initial: Vec<_> = words.iter().map(|&v| v.min(max - 3)).collect();
    CurrentFrameSurface::Frame(&mut surface)
        .write_u16_rect_with(backend, plane, rect, &initial, w)
        .unwrap();
    let mut state = (surface, 3);
    let implementation = if depth == BitDepth::Eight {
        "surface.constant-residual.bytes"
    } else {
        "surface.constant-residual.words"
    };
    let run = |(target, residual): &mut (CurrentFrameWorkspace<T>, i32)| {
        CurrentFrameSurface::Frame(target)
            .add_constant_residual_rect_block_with(backend, plane, 0, 0, size, *residual)
            .unwrap();
        *residual = -*residual;
    };
    let descriptor = format!(
        r#"{{"version":1,"parity":true,"bit_depth":{},"width":{w},"height":{w},"target_stride":{stride},"storage_width":{},"storage_height":{},"initial_sample":{fill},"samples":{},"initial_delta":3,"alternates":true}}"#,
        depth.bits(),
        storage.width(),
        storage.height(),
        w * w
    );
    qualify(
        host,
        &label("constant_residual"),
        &descriptor,
        sample_bytes(&initial).chain(sample_bytes(&backing)),
        (
            implementation,
            KernelSource::GenericSimd(backend.kind().as_str()),
            true,
        ),
        &mut state,
        run,
        |state| {
            assert_eq!(state.1, -3);
            check(&state.0, &initial, 3);
            let above = initial.iter().map(|&v| v + 3).collect::<Vec<_>>();
            let mut reversed = (CurrentFrameWorkspace::new(frame, input[0]).unwrap(), -3);
            CurrentFrameSurface::Frame(&mut reversed.0)
                .write_u16_rect_with(backend, plane, rect, &above, w)
                .unwrap();
            run(&mut reversed);
            assert_eq!(reversed.1, 3);
            check(&reversed.0, &initial, 0);
        },
    );
    let (mut surface, _) = state;
    surface
        .write_rect_with(backend, plane, rect, &input, w)
        .unwrap();
    let block = IntraRectBlockSize::new(3, 3).unwrap();
    let (x, y) = (4, 4);
    let above = &input[(y - 1) * w + x..][..block.width()];
    let left: Vec<_> = (0..block.height())
        .map(|r| input[(r + y) * w + x - 1])
        .collect();
    let edges = IntraDcEdges::both(&left, above);
    let mut expected = vec![T::default(); block.sample_count()];
    for ibp in [false, true] {
        let run = |surface: &mut CurrentFrameWorkspace<T>| {
            surface
                .with_intra_block_frame(plane, x, y, block, |frame| {
                    frame.predict_dc_with(backend, block, depth, [true, true], ibp)
                })
                .unwrap()
                .unwrap();
        };
        if ibp {
            predict_intra_ibp_dc_rect_into_with(
                backend,
                depth,
                block,
                edges,
                &mut expected,
                block.width(),
            )
            .unwrap();
        } else {
            predict_intra_dc_rect_into(depth, block, edges, &mut expected, block.width()).unwrap();
        }
        run(&mut surface);
        for (i, &sample) in expected.iter().enumerate() {
            let got = surface
                .reconstructed_sample(plane, x + i % block.width(), y + i / block.width())
                .unwrap();
            assert_eq!(got.to_u16(), sample.to_u16());
        }
        let name = if ibp { "frame_ibp_dc" } else { "frame_dc" };
        measure(&format!("recon/{name}/{}bit/8x8", depth.bits()), || {
            run(black_box(&mut surface));
        });
    }
}

pub(super) fn clipped<T: ReconSample>(host: ResolvedBackend, depth: BitDepth) {
    let backend = host.backend();
    let visible = PlaneRect::new(0, 0, 39, 9).unwrap();
    let frame = DecodedFrameInfo::new(
        OutputIndex::new(0),
        depth,
        PixelFormat::Monochrome,
        PlaneSize::new(39, 9).unwrap(),
        visible,
    )
    .unwrap();
    let plane = PlaneId::Y;
    let fill = T::try_from_u16(17).unwrap();
    let mut surface = CurrentFrameWorkspace::new(frame, fill).unwrap();
    let backing = surface.samples(plane).unwrap().to_vec();
    let storage = surface.plane(plane).unwrap().storage_size();
    let target_stride = surface.plane(plane).unwrap().stride_samples();
    let (width, height) = (storage.width(), storage.height());
    let (x, y, stride) = (width - 5, 1, 11);
    let rect = PlaneRect::new(x, y, 8, 4).unwrap();
    let max = depth.max_sample();
    let valid: Vec<u16> = (0..4 * stride).map(|i| (i as u16 * 19) & max).collect();
    let label = |name| format!("recon/{name}/{}bit/8x4-clipped-to-5x4", depth.bits());
    let descriptor = |state: &str| {
        format!(
            r#"{{"version":1,"parity":true,"bit_depth":{},"width":8,"height":4,"store_width":5,"source_stride":{stride},"storage_width":{width},"storage_height":{height},"target_stride":{target_stride},"x":{x},"y":{y},"initial_sample":17,"state":"{state}"}}"#,
            depth.bits()
        )
    };
    let check = |target: &CurrentFrameWorkspace<T>, changes: Option<&[u16]>| {
        let mut expected = backing.iter().map(|x| x.to_u16()).collect::<Vec<_>>();
        if let Some(changes) = changes {
            for (row, src) in changes.chunks_exact(stride).enumerate() {
                let offset = (y + row) * target_stride + x;
                expected[offset..offset + 5].copy_from_slice(&src[..5]);
            }
        }
        super::check_output(target.samples(plane).unwrap(), &expected);
    };
    for invalid in [true, false] {
        let mut words = valid.clone();
        let name = if invalid {
            words[0] = max + 1;
            "write_u16_no_write"
        } else {
            "write_u16"
        };
        let implementation = if invalid {
            "surface.sample-reject"
        } else if depth == BitDepth::Eight {
            "surface.checked-word-to-byte"
        } else {
            "surface.checked-word-copy"
        };
        qualify(
            host,
            &label(name),
            &descriptor(if invalid { "invalid" } else { "valid" }),
            sample_bytes(&words).chain(sample_bytes(&backing)),
            (implementation, KernelSource::Composite, true),
            &mut surface,
            |target| {
                let result = CurrentFrameSurface::Frame(target).write_u16_rect_with(
                    backend,
                    plane,
                    rect,
                    black_box(&words),
                    stride,
                );
                if invalid {
                    assert!(result.is_err());
                } else {
                    result.unwrap();
                }
            },
            |target| check(target, (!invalid).then_some(&words)),
        );
    }

    let size = IntraRectBlockSize::new(3, 2).unwrap();
    let residual: Vec<_> = (0..32).map(|i| [-2048i32, 0, 2048][i % 3]).collect();
    let mut expected = valid.clone();
    for row in 0..4 {
        for column in 0..5 {
            let at = row * stride + column;
            expected[at] =
                (i32::from(valid[at]) + residual[row * 8 + column]).clamp(0, i32::from(max)) as u16;
        }
    }
    qualify(
        host,
        &label("add_residual_rows"),
        &descriptor("restore words then add"),
        sample_bytes(&valid)
            .chain(sample_bytes(&backing))
            .chain(residual.iter().flat_map(|sample| sample.to_le_bytes())),
        (
            if depth == BitDepth::Eight {
                "surface.residual-rows.bytes"
            } else {
                "surface.residual-rows.words"
            },
            KernelSource::Composite,
            true,
        ),
        &mut surface,
        |target| {
            let mut target = CurrentFrameSurface::Frame(target);
            target
                .write_u16_rect_with(backend, plane, rect, black_box(&valid), stride)
                .unwrap();
            target
                .add_residual_rect_block_with(backend, plane, x, y, size, black_box(&residual))
                .unwrap();
        },
        |target| check(target, Some(&expected)),
    );
}
