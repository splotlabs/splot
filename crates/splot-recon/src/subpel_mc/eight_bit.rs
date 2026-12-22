// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Eight-bit unscaled § 7.13.3.18 interpolation in byte lanes.

use super::block::{self, Block, Sink, Taps, Window, is_cell};
use super::cell::{Cell, Plane, Shape, Written};
use crate::PlaneSlice;
use crate::format::ReconSample;
use crate::wide_kernels::KernelSelection;
use fearless_simd::{Simd, SimdBase, i16x8};
use splot_core::simd::SimdBackend;

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
macro_rules! with_byte_sink {
    ($sink:expr, $w:expr, |$out:ident| $run:expr) => {{
        use $crate::subpel_mc::block::Sink;
        use $crate::subpel_mc::rows::{Average, Prep, Put};
        macro_rules! apply {
            ($row:expr) => {{
                let $out = &mut $row;
                $run
            }};
        }
        match $sink {
            Sink::Put { output, stride } => apply!(Put {
                output,
                stride: *stride
            }),
            Sink::PrepNarrow { output, stride } => apply!(Prep {
                output,
                stride: *stride
            }),
            Sink::AverageNarrow {
                pred0,
                forward,
                output,
                stride,
            } => apply!(Average {
                pred0,
                w: $w,
                forward: *forward,
                output,
                stride: *stride,
            }),
            Sink::PutWide { .. }
            | Sink::Prep { .. }
            | Sink::Average { .. }
            | Sink::AverageWide { .. }
            | Sink::AverageWideNarrow { .. } => {}
        }
    }};
}
#[cfg(all(test, target_arch = "aarch64"))]
pub(super) use with_byte_sink;

#[cfg(target_arch = "x86_64")]
pub(super) mod avx2;
#[cfg(target_arch = "x86_64")]
pub(crate) mod avx512;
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

pub(super) fn predict<T: ReconSample>(
    backend: SimdBackend,
    kernels: KernelSelection,
    block: &Block<'_, T>,
    sink: &mut Sink<'_>,
) -> bool {
    let Some(source) = T::u8_slice(block.source).filter(|_| fits(block)) else {
        return false;
    };
    let block = block.with_source(source);
    match sink {
        Sink::Put { .. } | Sink::PrepNarrow { .. } | Sink::AverageNarrow { .. } => {
            predict_u8(backend, kernels, &block, sink);
        }
        Sink::Prep { output, stride } if *stride == block.w => {
            prep_wide(backend, kernels, &block, output);
        }
        _ => return false,
    }
    true
}

/// Writes the packed `i32` predictors of `block`, widened from the `i16` ones.
#[inline(never)]
fn prep_wide(
    backend: SimdBackend,
    kernels: KernelSelection,
    block: &Block<'_, u8>,
    output: &mut [i32],
) {
    super::with_compound_pred0_narrow(block.w * block.h, |narrow| {
        predict_u8(
            backend,
            kernels,
            block,
            &mut Sink::PrepNarrow {
                output: &mut *narrow,
                stride: block.w,
            },
        );
        splot_core::with_simd!(backend, simd => widen(simd, narrow, output));
    });
}

#[inline]
fn widen<S: Simd>(simd: S, narrow: &[i16], output: &mut [i32]) {
    splot_core::in_scope!(simd, {
        let store = |slot: &mut [i32; 8], lanes: &[i16; 8]| {
            let (low, high) = simd.widen_i16x8(i16x8::load_array_ref(simd, lanes));
            simd.combine_i32x4(low, high).store_array(slot);
        };
        let Some(output) = output.get_mut(..narrow.len()) else {
            return;
        };
        if let (Some(slot), Some(lanes)) = (output.last_chunk_mut(), narrow.last_chunk()) {
            store(slot, lanes);
        }
        for (slot, lanes) in output
            .as_chunks_mut::<8>()
            .0
            .iter_mut()
            .zip(narrow.as_chunks::<8>().0)
        {
            store(slot, lanes);
        }
    });
}

#[cfg(target_arch = "x86_64")]
#[cold]
#[inline(never)]
fn predict_u8_v4(
    backend: SimdBackend,
    v4: splot_core::simd::Avx512V4,
    block: &Block<'_, u8>,
    sink: &mut Sink<'_>,
) {
    if ((block.w >= 32 && block.horizontal.is_some() && block.vertical.is_some())
        || (block.w >= 64 && (block.horizontal.is_some() || block.vertical.is_some())))
        && crate::avx512_v4::subpel_u8_predict(v4, block, sink)
    {
        return;
    }
    kernel_or!(
        backend,
        predict(block, sink),
        block::portable(backend, block, sink, None)
    );
}

#[inline]
fn predict_u8(
    backend: SimdBackend,
    kernels: KernelSelection,
    block: &Block<'_, u8>,
    sink: &mut Sink<'_>,
) {
    #[cfg(target_arch = "x86_64")]
    if let Some(v4) = kernels.avx512_v4() {
        return predict_u8_v4(backend, v4, block, sink);
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = kernels;
    kernel_or!(
        backend,
        predict(block, sink),
        block::portable(backend, block, sink, None)
    );
}

#[cfg(target_arch = "x86_64")]
#[cold]
#[inline(never)]
fn put_u8_v4(
    backend: SimdBackend,
    v4: splot_core::simd::Avx512V4,
    block: &Block<'_, u8>,
    output: &mut [u8],
    stride: usize,
) {
    if ((block.w >= 32 && block.horizontal.is_some() && block.vertical.is_some())
        || (block.w >= 64 && (block.horizontal.is_some() || block.vertical.is_some())))
        && crate::avx512_v4::subpel_u8_put(v4, block, output, stride)
    {
        return;
    }
    kernel_or!(
        backend,
        put(block, output, stride),
        block::portable(backend, block, &mut Sink::Put { output, stride }, None)
    );
}

#[expect(clippy::inline_always, reason = "measured put hot path")]
#[inline(always)]
pub(super) fn put(
    backend: SimdBackend,
    kernels: KernelSelection,
    block: &Block<'_, u8>,
    output: &mut [u8],
    stride: usize,
) {
    if block.horizontal.is_none() && block.vertical.is_none() && copy(block, output, stride) {
        return;
    }
    if fits(block) {
        #[cfg(target_arch = "x86_64")]
        if let Some(v4) = kernels.avx512_v4() {
            return put_u8_v4(backend, v4, block, output, stride);
        }
        kernel_or!(
            backend,
            put(block, output, stride),
            block::portable(backend, block, &mut Sink::Put { output, stride }, None)
        );
        return;
    }
    block::kernels(
        backend,
        kernels,
        block,
        &mut Sink::Put { output, stride },
        None,
    );
}

#[cfg(target_arch = "x86_64")]
#[cold]
#[inline(never)]
fn put_pair_v4(
    backend: SimdBackend,
    v4: splot_core::simd::Avx512V4,
    blocks: [&Block<'_, u8>; 2],
    mut outputs: [(&mut [u8], usize); 2],
) {
    if blocks[0].w >= 32
        && blocks[0].horizontal.is_some()
        && blocks[0].vertical.is_some()
        && blocks[1].horizontal.is_some()
        && blocks[1].vertical.is_some()
        && crate::avx512_v4::subpel_u8_put(v4, blocks[0], outputs[0].0, outputs[0].1)
        && crate::avx512_v4::subpel_u8_put(v4, blocks[1], outputs[1].0, outputs[1].1)
    {
        return;
    }
    kernel_or!(
        backend,
        put_pair(blocks, outputs.each_mut().map(|(o, s)| (&mut **o, *s))),
        for (b, (output, stride)) in blocks.into_iter().zip(outputs) {
            block::portable(backend, b, &mut Sink::Put { output, stride }, None);
        }
    );
}

#[inline]
pub(super) fn put_pair(
    backend: SimdBackend,
    kernels: KernelSelection,
    blocks: [&Block<'_, u8>; 2],
    mut outputs: [(&mut [u8], usize); 2],
) {
    let filtered = blocks[0].horizontal.is_some() || blocks[0].vertical.is_some();
    if filtered && fits(blocks[0]) {
        #[cfg(target_arch = "x86_64")]
        if let Some(v4) = kernels.avx512_v4() {
            return put_pair_v4(backend, v4, blocks, outputs);
        }
        kernel_or!(
            backend,
            put_pair(blocks, outputs.each_mut().map(|(o, s)| (&mut **o, *s))),
            for (b, (output, stride)) in blocks.into_iter().zip(outputs) {
                block::portable(backend, b, &mut Sink::Put { output, stride }, None);
            }
        );
        return;
    }
    let [(first, first_stride), (second, second_stride)] = outputs;
    put(backend, kernels, blocks[0], first, first_stride);
    put(backend, kernels, blocks[1], second, second_stride);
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
fn compound_many_base<const P: usize>(
    backend: SimdBackend,
    kernels: KernelSelection,
    pairs: [[&Block<'_, u8>; 2]; P],
    forward: i32,
    mut outputs: [(&mut [u8], usize); P],
) {
    let run_staged = |pairs: [[&Block<'_, u8>; 2]; P], outputs: [(&mut [u8], usize); P]| {
        for (blocks, (output, stride)) in pairs.into_iter().zip(outputs) {
            let _ = block::two_pass(backend, kernels, blocks, (forward, 255), output, stride);
        }
    };
    match path(pairs[0]) {
        Path::Cell => {
            kernel_or!(
                backend,
                compound_cell(
                    pairs,
                    forward,
                    outputs.each_mut().map(|(o, s)| (&mut **o, *s))
                ),
                run_staged(pairs, outputs)
            );
        }
        Path::Strips => {
            kernel_or!(
                backend,
                compound_strips(
                    pairs,
                    forward,
                    outputs.each_mut().map(|(o, s)| (&mut **o, *s))
                ),
                run_staged(pairs, outputs)
            );
        }
        Path::Fullpel if P == 1 => {
            let (output, stride) = (&mut *outputs[0].0, outputs[0].1);
            kernel_or!(
                backend,
                compound_fullpel(pairs[0], forward, output, stride),
                {
                    let _ =
                        block::two_pass(backend, kernels, pairs[0], (forward, 255), output, stride);
                }
            );
        }
        Path::Fullpel => {
            for (blocks, (output, stride)) in pairs.into_iter().zip(outputs) {
                compound(backend, kernels, blocks, forward, output, stride);
            }
        }
        Path::Staged => run_staged(pairs, outputs),
    }
}

#[cfg(target_arch = "x86_64")]
#[cold]
#[inline(never)]
fn compound_many_v4<const P: usize>(
    backend: SimdBackend,
    kernels: KernelSelection,
    v4: splot_core::simd::Avx512V4,
    pairs: [[&Block<'_, u8>; 2]; P],
    forward: i32,
    mut outputs: [(&mut [u8], usize); P],
) {
    match path(pairs[0]) {
        Path::Cell if pairs[0][0].w == 8 && pairs[0][0].h == 8 => {
            let mut ok = true;
            for i in 0..P {
                if !crate::avx512_v4::subpel_u8_compound_cell(
                    v4,
                    pairs[i],
                    forward,
                    outputs[i].0,
                    outputs[i].1,
                ) {
                    ok = false;
                    break;
                }
            }
            if ok {
                return;
            }
        }
        Path::Strips
            if pairs[0][0].w >= 32
                && pairs[0][0].horizontal.is_some()
                && pairs[0][0].vertical.is_some()
                && pairs[0][1].horizontal.is_some()
                && pairs[0][1].vertical.is_some() =>
        {
            let (w, h) = (pairs[0][0].w, pairs[0][0].h);
            let mut ok = true;
            super::with_compound_pred0_narrow(w * h, |pred0| {
                for i in 0..P {
                    let p0_ok = crate::avx512_v4::subpel_u8_predict(
                        v4,
                        pairs[i][0],
                        &mut Sink::PrepNarrow {
                            output: pred0,
                            stride: w,
                        },
                    );
                    let p1_ok = p0_ok
                        && crate::avx512_v4::subpel_u8_predict(
                            v4,
                            pairs[i][1],
                            &mut Sink::AverageNarrow {
                                pred0,
                                forward,
                                output: outputs[i].0,
                                stride: outputs[i].1,
                            },
                        );
                    if !p1_ok {
                        ok = false;
                        break;
                    }
                }
            });
            if ok {
                return;
            }
        }
        Path::Fullpel if P == 1 && forward == 8 && pairs[0][0].w >= 64 => {
            crate::avx512_v4::subpel_u8_still_average64(v4, pairs[0], outputs[0].0, outputs[0].1);
            return;
        }
        _ => {}
    }
    compound_many_base(backend, kernels, pairs, forward, outputs);
}

#[expect(clippy::inline_always, reason = "measured compound hot path")]
#[inline(always)]
fn compound_many<const P: usize>(
    backend: SimdBackend,
    kernels: KernelSelection,
    pairs: [[&Block<'_, u8>; 2]; P],
    forward: i32,
    outputs: [(&mut [u8], usize); P],
) {
    #[cfg(target_arch = "x86_64")]
    if let Some(v4) = kernels.avx512_v4() {
        return compound_many_v4(backend, kernels, v4, pairs, forward, outputs);
    }
    compound_many_base(backend, kernels, pairs, forward, outputs);
}

pub(super) fn compound(
    backend: SimdBackend,
    kernels: KernelSelection,
    blocks: [&Block<'_, u8>; 2],
    forward: i32,
    output: &mut [u8],
    stride: usize,
) {
    compound_many(backend, kernels, [blocks], forward, [(output, stride)]);
}

#[inline]
pub(super) fn compound_pair(
    backend: SimdBackend,
    kernels: KernelSelection,
    pairs: [[&Block<'_, u8>; 2]; 2],
    forward: i32,
    outputs: [(&mut [u8], usize); 2],
) {
    compound_many(backend, kernels, pairs, forward, outputs);
}

#[expect(clippy::inline_always, reason = "inlined AVX2 hot path")]
#[expect(clippy::too_many_arguments)]
#[inline(always)]
fn compound_windows_base(
    backend: SimdBackend,
    kernels: KernelSelection,
    views: [&PlaneSlice<'_, u8>; 2],
    windows: &[Window; 2],
    bounds: [[i32; 4]; 2],
    forward: i32,
    output: &mut [u8],
    stride: usize,
) -> bool {
    #[cfg(target_arch = "x86_64")]
    if let Some(t) = backend.avx2_token() {
        return avx2::cell::compound_windows(t, views, windows, bounds, forward, output, stride);
    }
    #[cfg(target_arch = "aarch64")]
    if let Some(t) = backend.neon_token() {
        return neon::compound_windows(t, views, windows, bounds, forward, output, stride);
    }
    let clip = (forward, u16::from(u8::MAX));
    block::copied(
        backend, kernels, views, windows, bounds, clip, output, stride,
    )
}

#[cfg(target_arch = "x86_64")]
#[cold]
#[inline(never)]
#[expect(clippy::too_many_arguments)]
fn compound_windows_v4(
    backend: SimdBackend,
    kernels: KernelSelection,
    v4: splot_core::simd::Avx512V4,
    views: [&PlaneSlice<'_, u8>; 2],
    windows: &[Window; 2],
    bounds: [[i32; 4]; 2],
    forward: i32,
    output: &mut [u8],
    stride: usize,
) -> bool {
    if windows[0].w == 8
        && windows[0].h == 8
        && crate::avx512_v4::subpel_u8_compound_windows(
            v4, views, windows, bounds, forward, output, stride,
        )
    {
        return true;
    }
    compound_windows_base(
        backend, kernels, views, windows, bounds, forward, output, stride,
    )
}

#[expect(clippy::too_many_arguments)]
pub(super) fn compound_windows(
    backend: SimdBackend,
    kernels: KernelSelection,
    views: [&PlaneSlice<'_, u8>; 2],
    windows: &[Window; 2],
    bounds: [[i32; 4]; 2],
    forward: i32,
    output: &mut [u8],
    stride: usize,
) -> bool {
    #[cfg(target_arch = "x86_64")]
    if let Some(v4) = kernels.avx512_v4() {
        return compound_windows_v4(
            backend, kernels, v4, views, windows, bounds, forward, output, stride,
        );
    }
    compound_windows_base(
        backend, kernels, views, windows, bounds, forward, output, stride,
    )
}

pub(super) fn program(
    backend: SimdBackend,
    kernels: KernelSelection,
    planes: &mut [Option<Plane<'_, '_, u8>>; 2],
    shape: &Shape,
    cells: &[Cell],
    clip: (i32, u16),
) -> Written {
    #[cfg(target_arch = "x86_64")]
    if let Some(v4) = kernels.avx512_v4()
        && shape.1 == 8
    {
        return crate::avx512_v4::subpel_u8_program(v4, planes, shape, cells, clip);
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = kernels;
    #[cfg(target_arch = "x86_64")]
    if let Some(t) = backend.avx2_token() {
        return avx2::cell::program(t, planes, shape, cells, clip);
    }
    #[cfg(target_arch = "aarch64")]
    if let Some(t) = backend.neon_token() {
        return neon::program(t, planes, shape, cells, clip);
    }
    let _ = (backend, planes, shape, cells, clip);
    [[0; 4]; 2]
}
