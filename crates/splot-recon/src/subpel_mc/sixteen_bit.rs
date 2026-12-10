// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Unscaled § 7.13.3.18 interpolation of 16-bit storage in word lanes.

use super::ObserveRoute;
use super::block::{self, Block, Sink, Window, is_cell};
use super::cell::{Cell, Plane, Written};
use crate::PlaneSlice;
use crate::format::ReconSample;
use splot_core::simd::SimdBackend;

#[cfg(target_arch = "x86_64")]
mod avx2;
#[cfg(target_arch = "aarch64")]
mod neon;
#[cfg(test)]
mod tests;

fn fits<T>(block: &Block<'_, T>) -> bool {
    (block.w == 4 && block.h.is_multiple_of(2)) || block.w >= 8
}

#[cfg(test)]
fn predict<T: ReconSample>(
    backend: SimdBackend,
    block: &Block<'_, T>,
    sink: &mut Sink<'_>,
) -> bool {
    predict_observed(backend, block, sink, &mut ())
}

pub(super) fn predict_observed<T: ReconSample>(
    backend: SimdBackend,
    block: &Block<'_, T>,
    sink: &mut Sink<'_>,
    observer: &mut impl ObserveRoute,
) -> bool {
    let filtered = block.horizontal.is_some() || block.vertical.is_some();
    let Some(source) = T::u16_slice(block.source).filter(|_| {
        filtered
            && fits(block)
            && matches!(
                sink,
                Sink::PutWide { .. } | Sink::Prep { .. } | Sink::AverageWide { .. }
            )
    }) else {
        return false;
    };
    let block = block.with_source(source);
    predict_u16(backend, &block, sink, observer);
    true
}

#[inline]
fn predict_u16(
    backend: SimdBackend,
    block: &Block<'_, u16>,
    sink: &mut Sink<'_>,
    observer: &mut impl ObserveRoute,
) {
    #[cfg(target_arch = "x86_64")]
    if let Some(token) = backend.avx2_token() {
        avx2::predict(token, block, sink);
        observer.kernel("subpel.word.avx2");
        return;
    }
    #[cfg(target_arch = "aarch64")]
    if let Some(token) = backend.neon_token() {
        neon::predict(token, block, sink);
        observer.kernel("subpel.word.neon");
        return;
    }
    super::portable::predict_staged(backend, block, sink);
    observer.kernel("subpel.word.portable");
}

pub(super) fn compound(
    backend: SimdBackend,
    blocks: [&Block<'_, u16>; 2],
    clip: (i32, u16),
    output: &mut [u16],
    stride: usize,
    observer: &mut impl ObserveRoute,
) -> bool {
    let (w, h) = (blocks[0].w, blocks[0].h);
    let cell = |b: &Block<'_, u16>| b.w == w && b.h == h && is_cell(w, h, b.horizontal, b.vertical);
    if !(cell(blocks[0]) && cell(blocks[1])) {
        return false;
    }
    compound_cell(backend, blocks, clip, output, stride, observer);
    true
}

#[inline]
fn compound_cell(
    backend: SimdBackend,
    blocks: [&Block<'_, u16>; 2],
    clip: (i32, u16),
    output: &mut [u16],
    stride: usize,
    observer: &mut impl ObserveRoute,
) {
    #[cfg(target_arch = "x86_64")]
    if let Some(t) = backend.avx2_token() {
        avx2::compound_cell(t, blocks, clip, output, stride);
        observer.kernel("subpel.word.avx2.compound-cell");
        return;
    }
    #[cfg(target_arch = "aarch64")]
    if let Some(t) = backend.neon_token() {
        neon::compound_cell(t, blocks, clip, output, stride);
        observer.kernel("subpel.word.neon.compound-cell");
        return;
    }
    let len = blocks.map(block::stage_needed);
    block::with_stage(len[0].max(len[1]), None, |stage| {
        super::portable::compound_u16(backend, blocks, clip.0, clip.1, stage, output, stride);
    });
    observer.kernel("subpel.word.portable.compound-cell");
}

#[expect(clippy::too_many_arguments)]
pub(super) fn compound_windows(
    backend: SimdBackend,
    views: [&PlaneSlice<'_, u16>; 2],
    windows: &[Window; 2],
    bounds: [[i32; 4]; 2],
    clip: (i32, u16),
    output: &mut [u16],
    stride: usize,
    observer: &mut impl ObserveRoute,
) -> bool {
    #[cfg(target_arch = "x86_64")]
    if let Some(t) = backend.avx2_token() {
        let written = avx2::compound_windows(t, views, windows, bounds, clip, output, stride);
        if written {
            observer.kernel("subpel.word.avx2.compound-window");
        }
        return written;
    }
    #[cfg(target_arch = "aarch64")]
    if let Some(t) = backend.neon_token() {
        let written = neon::compound_windows(t, views, windows, bounds, clip, output, stride);
        if written {
            observer.kernel("subpel.word.neon.compound-window");
        }
        return written;
    }
    block::copied(
        backend, views, windows, bounds, clip, output, stride, observer,
    )
}

pub(super) fn program(
    backend: SimdBackend,
    planes: &mut [Option<Plane<'_, '_, u16>>; 2],
    shape: (usize, usize),
    cells: &[Cell],
    clip: (i32, u16),
    observer: &mut impl ObserveRoute,
) -> Written {
    #[cfg(target_arch = "x86_64")]
    if let Some(t) = backend.avx2_token() {
        let written = avx2::program(t, planes, shape, cells, clip);
        if written != [[0; 4]; 2] {
            observer.kernel("subpel.word.avx2.cell-program");
        }
        return written;
    }
    #[cfg(target_arch = "aarch64")]
    if let Some(t) = backend.neon_token() {
        let written = neon::program(t, planes, shape, cells, clip);
        if written != [[0; 4]; 2] {
            observer.kernel("subpel.word.neon.cell-program");
        }
        return written;
    }
    let _ = (backend, planes, shape, cells, clip, observer);
    [[0; 4]; 2]
}
