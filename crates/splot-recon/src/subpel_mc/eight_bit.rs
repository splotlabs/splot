// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Eight-bit unscaled § 7.13.3.18 interpolation in byte lanes.

use super::ObserveRoute;
use super::block::{self, Block, Sink, Taps, Window, is_cell};
use super::cell::{Cell, Plane, Written};
use crate::PlaneSlice;
use crate::format::ReconSample;
use splot_core::simd::SimdBackend;

#[cfg(target_arch = "x86_64")]
pub(super) mod avx2;
#[cfg(target_arch = "aarch64")]
pub(super) mod neon;

macro_rules! kernel_or {
    ($backend:expr, $f:ident($($arg:expr),* $(,)?), $fallback:expr) => {{
        #[cfg(target_arch = "x86_64")]
        if let Some(t) = $backend.avx2_token() {
            if avx2::$f(t, $($arg),*) {
                return;
            }
        }
        #[cfg(target_arch = "aarch64")]
        if let Some(t) = $backend.neon_token() {
            if neon::$f(t, $($arg),*) {
                return;
            }
        }
        $fallback
    }};
}

#[expect(clippy::inline_always, reason = "measured put hot path")]
#[inline(always)]
pub(super) fn fits<T>(block: &Block<'_, T>) -> bool {
    block.w >= 8 || (block.w == 4 && block.h.is_multiple_of(2) && pairs(block.horizontal) <= 2)
}

#[expect(clippy::inline_always, reason = "measured put hot path")]
#[inline(always)]
pub(super) fn pairs(taps: Option<&Taps>) -> usize {
    taps.map_or(0, |taps| taps.count)
}

#[cfg(test)]
pub(super) fn predict<T: ReconSample>(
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
    let admitted = match sink {
        Sink::PutWide { max, .. } => *max == u16::from(u8::MAX),
        Sink::AverageWide { .. } => false,
        _ => true,
    };
    let Some(source) = T::u8_slice(block.source).filter(|_| admitted && fits(block)) else {
        return false;
    };
    let block = block.with_source(source);
    predict_u8(backend, &block, sink, observer);
    true
}

#[inline]
fn predict_u8(
    backend: SimdBackend,
    block: &Block<'_, u8>,
    sink: &mut Sink<'_>,
    observer: &mut impl ObserveRoute,
) {
    kernel_or!(backend, predict(block, sink, observer), {
        super::portable::predict_staged(backend, block, sink);
        observer.kernel("subpel.byte.portable");
    });
}

#[expect(clippy::inline_always, reason = "measured put hot path")]
#[inline(always)]
pub(super) fn put_observed(
    backend: SimdBackend,
    block: &Block<'_, u8>,
    output: &mut [u8],
    stride: usize,
    observer: &mut impl ObserveRoute,
) {
    if block.horizontal.is_none() && block.vertical.is_none() && copy(block, output, stride) {
        observer.kernel("subpel.byte.copy");
        return;
    }
    if fits(block) {
        kernel_or!(backend, put(block, output, stride, observer), {
            super::portable::predict_staged(backend, block, &mut Sink::Put { output, stride });
            observer.kernel("subpel.byte.portable");
        });
        return;
    }
    block::kernels_observed(
        backend,
        block,
        &mut Sink::Put { output, stride },
        None,
        observer,
    );
}

#[inline]
pub(super) fn put_pair(
    backend: SimdBackend,
    blocks: [&Block<'_, u8>; 2],
    mut outputs: [(&mut [u8], usize); 2],
    observer: &mut impl ObserveRoute,
) {
    let filtered = blocks[0].horizontal.is_some() || blocks[0].vertical.is_some();
    if filtered && fits(blocks[0]) {
        kernel_or!(
            backend,
            put_pair(
                blocks,
                outputs.each_mut().map(|(o, s)| (&mut **o, *s)),
                observer
            ),
            {
                observer.kernel("subpel.byte.portable");
                for (block, (output, stride)) in blocks.into_iter().zip(outputs) {
                    super::portable::predict_staged(
                        backend,
                        block,
                        &mut Sink::Put { output, stride },
                    );
                }
            }
        );
        return;
    }
    let [(first, first_stride), (second, second_stride)] = outputs;
    put_observed(backend, blocks[0], first, first_stride, observer);
    put_observed(backend, blocks[1], second, second_stride, observer);
}

#[inline(never)]
fn copy(block: &Block<'_, u8>, output: &mut [u8], stride: usize) -> bool {
    let (w, h) = (block.w, block.h);
    let fits_len = |len: usize, s: usize| {
        (h - 1)
            .checked_mul(s)
            .and_then(|end| end.checked_add(w))
            .is_some_and(|end| end <= len)
    };
    let Some(source) = block.source.get(block.origin..).filter(|source| {
        stride >= w && fits_len(source.len(), block.stride) && fits_len(output.len(), stride)
    }) else {
        return false;
    };
    macro_rules! copy_lines {
        ($n:literal) => {
            for row in 0..h {
                if let (Some(src), Some(dst)) = (
                    source
                        .get(row * block.stride..)
                        .and_then(<[u8]>::first_chunk::<$n>),
                    output
                        .get_mut(row * stride..)
                        .and_then(<[u8]>::first_chunk_mut::<$n>),
                ) {
                    *dst = *src;
                }
            }
        };
    }
    match w {
        2 => copy_lines!(2),
        4 => copy_lines!(4),
        8 => copy_lines!(8),
        16 => copy_lines!(16),
        32 => copy_lines!(32),
        64 => copy_lines!(64),
        128 => copy_lines!(128),
        256 => copy_lines!(256),
        _ => {
            for row in 0..h {
                let s = row * block.stride;
                let d = row * stride;
                if let (Some(src), Some(dst)) = (source.get(s..s + w), output.get_mut(d..d + w)) {
                    // splot-copy-ok: a zero-phase prediction is its reference samples
                    dst.copy_from_slice(src);
                }
            }
        }
    }
    true
}

#[derive(Clone, Copy)]
enum Path {
    Cell,
    Staged,
    Fullpel,
    Strips,
}

#[expect(clippy::inline_always, reason = "measured compound hot path")]
#[inline(always)]
fn path(blocks: [&Block<'_, u8>; 2]) -> Path {
    let (w, h) = (blocks[0].w, blocks[0].h);
    let cell = |b: &Block<'_, u8>| is_cell(w, h, b.horizontal, b.vertical);
    let still = |b: &Block<'_, u8>| b.horizontal.is_none() && b.vertical.is_none();
    if cell(blocks[0]) && cell(blocks[1]) {
        Path::Cell
    } else if !fits(blocks[0]) || !fits(blocks[1]) {
        Path::Staged
    } else if still(blocks[0]) && still(blocks[1]) {
        Path::Fullpel
    } else {
        Path::Strips
    }
}

#[expect(clippy::inline_always, reason = "measured compound hot path")]
#[inline(always)]
fn compound_many<const P: usize>(
    backend: SimdBackend,
    pairs: [[&Block<'_, u8>; 2]; P],
    forward: i32,
    mut outputs: [(&mut [u8], usize); P],
    observer: &mut impl ObserveRoute,
) {
    let run_staged =
        |pairs: [[&Block<'_, u8>; 2]; P], outputs: [(&mut [u8], usize); P], observer: &mut _| {
            for (blocks, (output, stride)) in pairs.into_iter().zip(outputs) {
                let _ = block::two_pass(backend, blocks, (forward, 255), output, stride, observer);
            }
        };
    match path(pairs[0]) {
        Path::Cell => kernel_or!(
            backend,
            compound_cell(
                pairs,
                forward,
                outputs.each_mut().map(|(o, s)| (&mut **o, *s)),
                observer
            ),
            run_staged(pairs, outputs, observer)
        ),
        Path::Strips => kernel_or!(
            backend,
            compound_strips(
                pairs,
                forward,
                outputs.each_mut().map(|(o, s)| (&mut **o, *s)),
                observer
            ),
            run_staged(pairs, outputs, observer)
        ),
        Path::Fullpel if P == 1 => {
            let (output, stride) = (&mut *outputs[0].0, outputs[0].1);
            kernel_or!(
                backend,
                compound_fullpel(pairs[0], forward, output, stride, observer),
                {
                    let _ = block::two_pass(
                        backend,
                        pairs[0],
                        (forward, 255),
                        output,
                        stride,
                        observer,
                    );
                }
            );
        }
        Path::Fullpel => {
            for (blocks, (output, stride)) in pairs.into_iter().zip(outputs) {
                compound_observed(backend, blocks, forward, output, stride, observer);
            }
        }
        Path::Staged => run_staged(pairs, outputs, observer),
    }
}

#[cfg(test)]
pub(super) fn compound(
    backend: SimdBackend,
    blocks: [&Block<'_, u8>; 2],
    forward: i32,
    output: &mut [u8],
    stride: usize,
) {
    compound_observed(backend, blocks, forward, output, stride, &mut ());
}

pub(super) fn compound_observed(
    backend: SimdBackend,
    blocks: [&Block<'_, u8>; 2],
    forward: i32,
    output: &mut [u8],
    stride: usize,
    observer: &mut impl ObserveRoute,
) {
    compound_many(backend, [blocks], forward, [(output, stride)], observer);
}

#[inline]
pub(super) fn compound_pair_observed(
    backend: SimdBackend,
    pairs: [[&Block<'_, u8>; 2]; 2],
    forward: i32,
    outputs: [(&mut [u8], usize); 2],
    observer: &mut impl ObserveRoute,
) {
    compound_many(backend, pairs, forward, outputs, observer);
}

#[expect(clippy::too_many_arguments)]
pub(super) fn compound_windows(
    backend: SimdBackend,
    views: [&PlaneSlice<'_, u8>; 2],
    windows: &[Window; 2],
    bounds: [[i32; 4]; 2],
    forward: i32,
    output: &mut [u8],
    stride: usize,
    observer: &mut impl ObserveRoute,
) -> bool {
    #[cfg(target_arch = "x86_64")]
    if let Some(t) = backend.avx2_token() {
        let written = avx2::compound_windows(t, views, windows, bounds, forward, output, stride);
        if written {
            observer.kernel("subpel.byte.avx2.compound-window");
        }
        return written;
    }
    #[cfg(target_arch = "aarch64")]
    if let Some(t) = backend.neon_token() {
        return neon::compound_windows(
            t, views, windows, bounds, forward, output, stride, observer,
        );
    }
    let clip = (forward, u16::from(u8::MAX));
    block::copied(
        backend, views, windows, bounds, clip, output, stride, observer,
    )
}

pub(super) fn program(
    backend: SimdBackend,
    planes: &mut [Option<Plane<'_, '_, u8>>; 2],
    shape: (usize, usize),
    cells: &[Cell],
    clip: (i32, u16),
    observer: &mut impl ObserveRoute,
) -> Written {
    #[cfg(target_arch = "x86_64")]
    if let Some(t) = backend.avx2_token() {
        let written = avx2::program(t, planes, shape, cells, clip);
        if written != [[0; 4]; 2] {
            observer.kernel("subpel.byte.avx2.cell-program");
        }
        return written;
    }
    #[cfg(target_arch = "aarch64")]
    if let Some(t) = backend.neon_token() {
        return neon::program(t, planes, shape, cells, clip, observer);
    }
    let _ = (backend, planes, shape, cells, clip, observer);
    [[0; 4]; 2]
}
