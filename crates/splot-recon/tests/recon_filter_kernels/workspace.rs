// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{ResolvedBackend, black_box, measure, samples};
use splot_recon::*;

/// The `write_u16` case measures the setup for inter-intra and BAWP. Constant
/// residual alternates between two in-range blocks.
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
    let words: Vec<_> = input.iter().map(|x| x.to_u16()).collect();
    let restore = |surface: &mut CurrentFrameWorkspace<T>| {
        CurrentFrameSurface::Frame(black_box(surface))
            .write_u16_rect_with(backend, plane, rect, black_box(&words), w)
            .unwrap();
    };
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
}
