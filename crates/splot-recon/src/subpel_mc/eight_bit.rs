// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Eight-bit unscaled § 7.13.3.18 interpolation in byte lanes.
//!
//! Every `Subpel_Filters` tap is even, so halved taps fit `i8` and one multiply
//! weighs a pair of source bytes. Eight-bit compound predictors fit `i16`
//! (`-5132..=9212`, `Sink::PrepNarrow`). Kernels dispatch to `avx2`/`neon` and
//! fall back to portable staged kernels for uncovered shapes.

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

/// Whether the byte-lane kernels cover `block`: strips of 8 columns or 4
/// columns in pairs of rows with at most two horizontal tap pairs.
#[expect(clippy::inline_always, reason = "measured put hot path")]
#[inline(always)]
pub(super) fn fits<T>(block: &Block<'_, T>) -> bool {
    block.w >= 8 || (block.w == 4 && block.h.is_multiple_of(2) && pairs(block.horizontal) <= 2)
}

/// The tap pairs of a pass, zero for a skipped pass.
#[expect(clippy::inline_always, reason = "measured put hot path")]
#[inline(always)]
pub(super) fn pairs(taps: Option<&Taps>) -> usize {
    taps.map_or(0, |taps| taps.count)
}

/// Predicts an eight-bit block in byte lanes, returning `false` without writing
/// for an uncovered shape or wider-than-8-bit sink.
pub(super) fn predict<T: ReconSample>(
    backend: SimdBackend,
    block: &Block<'_, T>,
    sink: &mut Sink<'_>,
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
    predict_u8(backend, &block, sink);
    true
}

#[inline]
fn predict_u8(backend: SimdBackend, block: &Block<'_, u8>, sink: &mut Sink<'_>) {
    kernel_or!(
        backend,
        predict(block, sink),
        super::portable::predict_staged(backend, block, sink)
    );
}

/// Stores the `Clip1` single-reference prediction of `block` into `output`.
#[expect(clippy::inline_always, reason = "measured put hot path")]
#[inline(always)]
pub(super) fn put(backend: SimdBackend, block: &Block<'_, u8>, output: &mut [u8], stride: usize) {
    if block.horizontal.is_none() && block.vertical.is_none() && copy(block, output, stride) {
        return;
    }
    if fits(block) {
        kernel_or!(
            backend,
            put(block, output, stride),
            super::portable::predict_staged(backend, block, &mut Sink::Put { output, stride })
        );
        return;
    }
    block::kernels(backend, block, &mut Sink::Put { output, stride }, None);
}

/// [`put`] of two blocks of one window (U and V planes).
#[inline]
pub(super) fn put_pair(
    backend: SimdBackend,
    blocks: [&Block<'_, u8>; 2],
    mut outputs: [(&mut [u8], usize); 2],
) {
    let filtered = blocks[0].horizontal.is_some() || blocks[0].vertical.is_some();
    if filtered && fits(blocks[0]) {
        kernel_or!(
            backend,
            put_pair(blocks, outputs.each_mut().map(|(o, s)| (&mut **o, *s))),
            for (block, (output, stride)) in blocks.into_iter().zip(outputs) {
                super::portable::predict_staged(backend, block, &mut Sink::Put { output, stride });
            }
        );
        return;
    }
    let [(first, first_stride), (second, second_stride)] = outputs;
    put(backend, blocks[0], first, first_stride);
    put(backend, blocks[1], second, second_stride);
}

/// Stores a zero-phase block directly; returns `false` if storage is too short.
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
) {
    let run_staged = |pairs: [[&Block<'_, u8>; 2]; P], outputs: [(&mut [u8], usize); P]| {
        for (blocks, (output, stride)) in pairs.into_iter().zip(outputs) {
            let _ = block::two_pass(backend, blocks, (forward, 255), output, stride);
        }
    };
    match path(pairs[0]) {
        Path::Cell => kernel_or!(
            backend,
            compound_cell(
                pairs,
                forward,
                outputs.each_mut().map(|(o, s)| (&mut **o, *s))
            ),
            run_staged(pairs, outputs)
        ),
        Path::Strips => kernel_or!(
            backend,
            compound_strips(
                pairs,
                forward,
                outputs.each_mut().map(|(o, s)| (&mut **o, *s))
            ),
            run_staged(pairs, outputs)
        ),
        Path::Fullpel if P == 1 => {
            let (output, stride) = (&mut *outputs[0].0, outputs[0].1);
            kernel_or!(
                backend,
                compound_fullpel(pairs[0], forward, output, stride),
                {
                    let _ = block::two_pass(backend, pairs[0], (forward, 255), output, stride);
                }
            );
        }
        Path::Fullpel => {
            for (blocks, (output, stride)) in pairs.into_iter().zip(outputs) {
                compound(backend, blocks, forward, output, stride);
            }
        }
        Path::Staged => run_staged(pairs, outputs),
    }
}

/// Predicts both blocks of a compound pair and stores their COMPOUND_AVERAGE.
pub(super) fn compound(
    backend: SimdBackend,
    blocks: [&Block<'_, u8>; 2],
    forward: i32,
    output: &mut [u8],
    stride: usize,
) {
    compound_many(backend, [blocks], forward, [(output, stride)]);
}

/// [`compound`] of the U and V pairs of one block sharing their windows.
#[inline]
pub(super) fn compound_pair(
    backend: SimdBackend,
    pairs: [[&Block<'_, u8>; 2]; 2],
    forward: i32,
    outputs: [(&mut [u8], usize); 2],
) {
    compound_many(backend, pairs, forward, outputs);
}

/// Stores the COMPOUND_AVERAGE of a 4x4 or 8x8 register cell from `views`.
pub(super) fn compound_windows(
    backend: SimdBackend,
    views: [&PlaneSlice<'_, u8>; 2],
    windows: &[Window; 2],
    bounds: [[i32; 4]; 2],
    forward: i32,
    output: &mut [u8],
    stride: usize,
) -> bool {
    #[cfg(target_arch = "x86_64")]
    if let Some(t) = backend.avx2_token() {
        return avx2::compound_windows(t, views, windows, bounds, forward, output, stride);
    }
    #[cfg(target_arch = "aarch64")]
    if let Some(t) = backend.neon_token() {
        return neon::compound_windows(t, views, windows, bounds, forward, output, stride);
    }
    let clip = (forward, u16::from(u8::MAX));
    block::copied(backend, views, windows, bounds, clip, output, stride)
}

/// Runs the cells of a program covered by arch-specific kernels and returns their bits.
pub(super) fn program(
    backend: SimdBackend,
    planes: &mut [Option<Plane<'_, '_, u8>>; 2],
    shape: (usize, usize),
    cells: &[Cell],
    clip: (i32, u16),
) -> Written {
    #[cfg(target_arch = "x86_64")]
    if let Some(t) = backend.avx2_token() {
        return avx2::program(t, planes, shape, cells, clip);
    }
    #[cfg(target_arch = "aarch64")]
    if let Some(t) = backend.neon_token() {
        return neon::program(t, planes, shape, cells, clip);
    }
    let _ = (backend, planes, shape, cells, clip);
    [[0; 4]; 2]
}
