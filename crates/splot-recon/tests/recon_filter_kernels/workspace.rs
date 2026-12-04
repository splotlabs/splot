// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{ResolvedBackend, black_box, measure, samples};
use splot_recon::*;

/// Interintra and BAWP include restoring the fixed inter predictor. The `write_u16`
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
    measure(&label("bawp"), || {
        restore(&mut surface);
        black_box(&mut surface)
            .apply_bawp_rect_with(backend, plane, rect, 200, 12_800)
            .unwrap();
    });
    measure(&label("write_u16"), || restore(&mut surface));
    let mut target = CurrentFrameSurface::Frame(&mut surface);
    let initial: Vec<_> = words
        .iter()
        .map(|&v| v.min(depth.max_sample() - 3))
        .collect();
    target
        .write_u16_rect_with(backend, plane, rect, &initial, w)
        .unwrap();
    let mut residual = 3;
    measure(&label("constant_residual"), || {
        black_box(&mut target)
            .add_constant_residual_rect_block_with(backend, plane, 0, 0, size, residual)
            .unwrap();
        residual = -residual;
    });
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
