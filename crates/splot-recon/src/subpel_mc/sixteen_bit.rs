// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Unscaled § 7.13.3.18 interpolation of 16-bit storage in word lanes.

use super::block::{self, Block, Sink, Window, is_cell};
use super::cell::{Cell, Plane, Shape, Written};
use crate::PlaneSlice;
use crate::format::ReconSample;
use crate::wide_kernels::KernelSelection;
use splot_core::simd::SimdBackend;

#[cfg(target_arch = "x86_64")]
mod avx2;
#[cfg(target_arch = "x86_64")]
pub(crate) mod avx512;
#[cfg(target_arch = "aarch64")]
mod neon;
#[cfg(test)]
mod tests;

macro_rules! dispatch {
    ($backend:expr, $f:ident($($arg:expr),* $(,)?), $fallback:expr) => {{
        #[cfg(target_arch = "x86_64")]
        if let Some(t) = $backend.avx2_token() {
            return avx2::$f(t, $($arg),*);
        }
        #[cfg(target_arch = "aarch64")]
        if let Some(t) = $backend.neon_token() {
            return neon::$f(t, $($arg),*);
        }
        $fallback
    }};
}

fn fits<T>(block: &Block<'_, T>) -> bool {
    (block.w == 4 && block.h.is_multiple_of(2)) || block.w >= 8
}

pub(super) fn predict<T: ReconSample>(
    backend: SimdBackend,
    kernels: KernelSelection,
    block: &Block<'_, T>,
    sink: &mut Sink<'_>,
) -> bool {
    let filtered = block.horizontal.is_some() || block.vertical.is_some();
    let Some(source) = T::u16_slice(block.source).filter(|_| {
        filtered
            && fits(block)
            && matches!(
                sink,
                Sink::PutWide { .. }
                    | Sink::Prep { .. }
                    | Sink::PrepNarrow { .. }
                    | Sink::AverageWide { .. }
                    | Sink::AverageWideNarrow { .. }
            )
    }) else {
        return false;
    };
    let block = block.with_source(source);
    predict_u16(backend, kernels, &block, sink);
    true
}

#[inline]
fn predict_u16(
    backend: SimdBackend,
    kernels: KernelSelection,
    block: &Block<'_, u16>,
    sink: &mut Sink<'_>,
) {
    if block.w == 4 && block.horizontal.is_some_and(|taps| taps.count > 2) {
        block::portable(backend, block, sink, None);
        return;
    }
    #[cfg(target_arch = "x86_64")]
    if block.w >= 16
        && let Some(v4) = kernels.avx512_v4()
        && crate::avx512_v4::subpel_u16_predict(v4, block, sink)
    {
        return;
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = kernels;
    dispatch!(
        backend,
        predict(block, sink),
        block::portable(backend, block, sink, None)
    );
}

pub(super) fn compound(
    backend: SimdBackend,
    kernels: KernelSelection,
    blocks: [&Block<'_, u16>; 2],
    clip: (i32, u16),
    output: &mut [u16],
    stride: usize,
) -> bool {
    let (w, h) = (blocks[0].w, blocks[0].h);
    let cell = |b: &Block<'_, u16>| b.w == w && b.h == h && is_cell(w, h, b.horizontal, b.vertical);
    if !(cell(blocks[0]) && cell(blocks[1])) {
        return false;
    }
    compound_cell(backend, kernels, blocks, clip, output, stride);
    true
}

#[inline]
fn compound_cell(
    backend: SimdBackend,
    kernels: KernelSelection,
    blocks: [&Block<'_, u16>; 2],
    clip: (i32, u16),
    output: &mut [u16],
    stride: usize,
) {
    #[cfg(target_arch = "x86_64")]
    if blocks[0].w == 8
        && blocks[0].h == 8
        && let Some(v4) = kernels.avx512_v4()
        && crate::avx512_v4::subpel_u16_compound_cell(v4, blocks, clip, output, stride)
    {
        return;
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = kernels;
    dispatch!(backend, compound_cell(blocks, clip, output, stride), {
        let len = blocks.map(block::stage_needed);
        block::with_stage(len[0].max(len[1]), None, |stage| {
            super::portable::compound_u16(backend, blocks, clip.0, clip.1, stage, output, stride);
        });
    });
}

#[expect(clippy::too_many_arguments)]
pub(super) fn compound_windows(
    backend: SimdBackend,
    kernels: KernelSelection,
    views: [&PlaneSlice<'_, u16>; 2],
    windows: &[Window; 2],
    bounds: [[i32; 4]; 2],
    clip: (i32, u16),
    output: &mut [u16],
    stride: usize,
) -> bool {
    #[cfg(target_arch = "x86_64")]
    if windows[0].w == 8
        && windows[0].h == 8
        && let Some(v4) = kernels.avx512_v4()
        && crate::avx512_v4::subpel_u16_compound_windows(
            v4, views, windows, bounds, clip, output, stride,
        )
    {
        return true;
    }
    dispatch!(
        backend,
        compound_windows(views, windows, bounds, clip, output, stride),
        block::copied(
            backend, kernels, views, windows, bounds, clip, output, stride
        )
    )
}

pub(super) fn program(
    backend: SimdBackend,
    kernels: KernelSelection,
    planes: &mut [Option<Plane<'_, '_, u16>>; 2],
    shape: &Shape,
    cells: &[Cell],
    clip: (i32, u16),
) -> Written {
    #[cfg(target_arch = "x86_64")]
    if let Some(v4) = kernels.avx512_v4()
        && shape.1 == 8
    {
        return crate::avx512_v4::subpel_u16_program(v4, planes, shape, cells, clip);
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = kernels;
    dispatch!(backend, program(planes, shape, cells, clip), {
        let _ = (backend, planes, shape, cells, clip);
        [[0; 4]; 2]
    })
}
