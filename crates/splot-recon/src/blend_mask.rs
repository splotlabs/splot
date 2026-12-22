// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! § 7.13.3.30 mask blends of two compound predictors, and the § 7.13.3.28 difference-weight mask made in the same pass: `i16` predictors into `u8` samples at eight bits, `i32` predictors into `u8` or `u16` samples at either bit depth.

use fearless_simd::{Simd, i16x8, i32x4, i32x8, prelude::*, u8x16, u8x32, u16x8, u64x2};
use splot_core::simd::SimdBackend;

use crate::{BitDepth, ReconSample};

#[expect(clippy::inline_always)]
#[inline(always)]
fn blend_i16_simd<S: Simd, O: NarrowOut, const TEN_BIT: bool>(
    simd: S,
    output: &mut [O],
    output_stride: usize,
    preds: [&[i16]; 2],
    mask: (&[u8], usize),
    size @ (w, _): (usize, usize),
) {
    let blend8 = |a: &[i16; 8], b: &[i16; 8], wt: u16x8<S>| {
        blend_i16::<S, TEN_BIT>(
            i16x8::load_array_ref(simd, a),
            i16x8::load_array_ref(simd, b),
            wt.bitcast(),
        )
    };
    if w >= 16 {
        let Some((preds, mask_slice)) = validate_mask_block(output_stride, preds, mask, size)
        else {
            return;
        };
        let chunk16 = |p0: &[i16; 16], p1: &[i16; 16], m: &[u8; 16], out: &mut [O; 16]| {
            let (m_lo, m_hi) = u8x16::load_array_ref(simd, m).widen();
            if let ([a0, a1], [b0, b1]) = (p0.as_chunks::<8>().0, p1.as_chunks::<8>().0) {
                O::put16(blend8(a0, b0, m_lo), blend8(a1, b1, m_hi), out);
            }
        };
        match w {
            16 => rows_block::<_, _, 16, 1>(
                (output, output_stride),
                preds,
                (mask_slice, mask.1),
                w,
                chunk16,
            ),
            32 => rows_block::<_, _, 16, 2>(
                (output, output_stride),
                preds,
                (mask_slice, mask.1),
                w,
                chunk16,
            ),
            64 => rows_block::<_, _, 16, 4>(
                (output, output_stride),
                preds,
                (mask_slice, mask.1),
                w,
                chunk16,
            ),
            _ => rows_block::<_, _, 16, 0>(
                (output, output_stride),
                preds,
                (mask_slice, mask.1),
                w,
                chunk16,
            ),
        }
        return;
    }
    mask_block(
        (output, output_stride),
        preds,
        mask,
        size,
        |p0, p1, m, out| {
            O::put(blend8(p0, p1, load_bytes(simd, *m).bitcast()), out);
        },
    );
}

macro_rules! with_wide_simd {
    ($backend:expr, $output:expr, $simd:ident, $out:ident => $body:expr) => {
        if let Some($out) = O::u8_slice_mut(&mut *$output) {
            splot_core::with_simd!($backend, $simd => $body);
        } else if let Some($out) = O::u16_slice_mut($output) {
            splot_core::with_simd!($backend, $simd => $body);
        }
    };
}

const LANES: usize = 8;

type ChromaMask<'a> = Option<(&'a mut [u8], usize, (u32, u32))>;

type Chunk<'a, P, O> = ((&'a [P; LANES], &'a [P; LANES]), &'a mut [O; LANES]);

/// Blends two eight-bit compound predictors with a caller mask (§ 7.13.3.30).
#[inline]
pub fn blend_mask_u8_with(
    backend: SimdBackend,
    output: &mut [u8],
    output_stride: usize,
    preds: [&[i16]; 2],
    mask: &[u8],
    size: (usize, usize),
) {
    blend_mask_u8_with_kernels(
        backend,
        crate::KernelSelection::default(),
        output,
        output_stride,
        preds,
        mask,
        size,
    );
}

/// Blends two eight-bit compound predictors with a caller mask (§ 7.13.3.30) using `kernels`.
#[doc(hidden)]
#[inline]
pub fn blend_mask_u8_with_kernels(
    backend: SimdBackend,
    kernels: crate::KernelSelection,
    output: &mut [u8],
    output_stride: usize,
    preds: [&[i16]; 2],
    mask: &[u8],
    (w, h): (usize, usize),
) {
    #[cfg(not(target_arch = "x86_64"))]
    let _ = kernels;
    #[cfg(target_arch = "x86_64")]
    if let Some(v4) = kernels.avx512_v4()
        && w >= 32
        && crate::avx512_v4::blend_mask_u8(v4, output, output_stride, preds, mask, (w, h))
    {
        return;
    }
    blend_mask_strided_u8_with(backend, output, output_stride, preds, (mask, w), (w, h));
}

/// Blends two eight-bit compound predictors with a strided caller mask (§ 7.13.3.30).
#[inline]
pub fn blend_mask_strided_u8_with(
    backend: SimdBackend,
    output: &mut [u8],
    output_stride: usize,
    preds: [&[i16]; 2],
    mask: (&[u8], usize),
    (w, h): (usize, usize),
) {
    splot_core::with_simd!(backend, simd => {
        blend_i16_simd::<_, _, false>(simd, output, output_stride, preds, mask, (w, h));
    });
}

/// Blends two compound `i16` predictors (eight-bit unbiased or `-8192`-biased ten-bit) with a strided caller mask (§ 7.13.3.30).
#[inline]
pub fn blend_mask_strided_i16_with<O: ReconSample>(
    backend: SimdBackend,
    output: &mut [O],
    output_stride: usize,
    preds: [&[i16]; 2],
    mask: (&[u8], usize),
    (w, h): (usize, usize),
    bit_depth: BitDepth,
) {
    with_wide_simd!(backend, output, simd, out => {
        if matches!(bit_depth, BitDepth::Ten) {
            blend_i16_simd::<_, _, true>(simd, out, output_stride, preds, mask, (w, h));
        } else {
            blend_i16_simd::<_, _, false>(simd, out, output_stride, preds, mask, (w, h));
        }
    });
}

/// Derives the § 7.13.3.28 difference-weight mask of two eight-bit compound predictors and blends the luma block with it (§ 7.13.3.30), in one pass.
#[inline]
pub fn blend_diff_weighted_u8_with(
    backend: SimdBackend,
    output: &mut [u8],
    output_stride: usize,
    preds: [&[i16]; 2],
    size: (usize, usize),
    inverse: bool,
    chroma_mask: Option<(&mut [u8], usize, (u32, u32))>,
) {
    blend_diff_weighted_u8_with_kernels(
        backend,
        crate::KernelSelection::default(),
        output,
        output_stride,
        preds,
        size,
        inverse,
        chroma_mask,
    );
}

/// Derives the § 7.13.3.28 difference-weight mask and blends the luma block (§ 7.13.3.30) using `kernels`.
#[doc(hidden)]
#[expect(clippy::too_many_arguments)]
#[inline]
pub fn blend_diff_weighted_u8_with_kernels(
    backend: SimdBackend,
    kernels: crate::KernelSelection,
    output: &mut [u8],
    output_stride: usize,
    preds: [&[i16]; 2],
    (w, h): (usize, usize),
    inverse: bool,
    mut chroma_mask: Option<(&mut [u8], usize, (u32, u32))>,
) {
    #[cfg(not(target_arch = "x86_64"))]
    let _ = (kernels, &mut chroma_mask);
    #[cfg(target_arch = "x86_64")]
    if let Some(v4) = kernels.avx512_v4()
        && w >= 32
        && w.is_multiple_of(32)
        && crate::avx512_v4::blend_diff_weighted_u8(
            v4,
            output,
            output_stride,
            preds,
            (w, h),
            inverse,
            chroma_mask.as_mut().map(|(m, s, sub)| (&mut **m, *s, *sub)),
        )
    {
        return;
    }
    splot_core::with_simd!(backend, simd => {
        let flip = i16x8::splat(simd, if inverse { 64 } else { 0 });
        diff_block(simd, (output, output_stride), preds, (w, h), chroma_mask, #[inline(always)] |p0, p1, out| {
            let (p0, p1) = (i16x8::load_array_ref(simd, p0), i16x8::load_array_ref(simd, p1));
            let diff = p0 - p1;
            let m = (flip - (((diff.abs() + 8) >> 8) + 38).min(64)).abs();
            *out = to_bytes(blend_i16::<_, false>(p0, p1, m));
            m
        });
    });
}

/// Derives the § 7.13.3.28 difference-weight mask of two compound `i16` predictors (eight-bit unbiased or `-8192`-biased ten-bit) and blends in one pass.
#[inline]
pub fn blend_diff_weighted_i16_with<O: ReconSample>(
    backend: SimdBackend,
    output: &mut [O],
    output_stride: usize,
    preds: [&[i16]; 2],
    (w, h): (usize, usize),
    (inverse, bit_depth): (bool, BitDepth),
    chroma_mask: Option<(&mut [u8], usize, (u32, u32))>,
) {
    with_wide_simd!(backend, output, simd, out => {
        let flip = i16x8::splat(simd, if inverse { 64 } else { 0 });
        if matches!(bit_depth, BitDepth::Ten) {
            diff_block(simd, (out, output_stride), preds, (w, h), chroma_mask, #[inline(always)] |p0, p1, out| {
                let (p0, p1) = (i16x8::load_array_ref(simd, p0), i16x8::load_array_ref(simd, p1));
                let diff = (p0.max(p1) - p0.min(p1)).bitcast::<u16x8<_>>();
                let wt = (((diff + 32) >> 10) + 38).min(u16x8::splat(simd, 64)).bitcast::<i16x8<_>>();
                let m = (flip - wt).abs();
                NarrowOut::put(blend_i16::<_, true>(p0, p1, m), out);
                m
            });
        } else {
            diff_block(simd, (out, output_stride), preds, (w, h), chroma_mask, #[inline(always)] |p0, p1, out| {
                let (p0, p1) = (i16x8::load_array_ref(simd, p0), i16x8::load_array_ref(simd, p1));
                let diff = p0 - p1;
                let m = (flip - (((diff.abs() + 8) >> 8) + 38).min(64)).abs();
                NarrowOut::put(blend_i16::<_, false>(p0, p1, m), out);
                m
            });
        }
    });
}

/// `blend_mask_u8_with` of `i32` compound predictors at either bit depth, into `u8` or `u16` samples.
pub fn blend_mask_wide_with<O: ReconSample>(
    backend: SimdBackend,
    output: &mut [O],
    output_stride: usize,
    preds: [&[i32]; 2],
    mask: &[u8],
    size: (usize, usize),
    bit_depth: BitDepth,
) {
    blend_mask_wide_with_kernels(
        backend,
        crate::KernelSelection::default(),
        output,
        output_stride,
        preds,
        mask,
        size,
        bit_depth,
    );
}

/// `blend_mask_wide_with` using caller-selected `kernels`.
#[doc(hidden)]
#[expect(clippy::too_many_arguments)]
pub fn blend_mask_wide_with_kernels<O: ReconSample>(
    backend: SimdBackend,
    kernels: crate::KernelSelection,
    output: &mut [O],
    output_stride: usize,
    preds: [&[i32]; 2],
    mask: &[u8],
    size: (usize, usize),
    bit_depth: BitDepth,
) {
    #[cfg(not(target_arch = "x86_64"))]
    let _ = kernels;
    #[cfg(target_arch = "x86_64")]
    if let Some(v4) = kernels.avx512_v4()
        && size.0 >= 16
        && let Some(out) = O::u16_slice_mut(&mut *output)
        && crate::avx512_v4::blend_mask_wide_u16(
            v4,
            out,
            output_stride,
            preds,
            mask,
            size,
            i32::from(bit_depth.max_sample()),
        )
    {
        return;
    }
    blend_mask_strided_wide_with(
        backend,
        output,
        output_stride,
        preds,
        (mask, size.0),
        size,
        bit_depth,
    );
}

/// `blend_mask_strided_u8_with` of `i32` compound predictors at either bit depth, into `u8` or `u16` samples.
pub fn blend_mask_strided_wide_with<O: ReconSample>(
    backend: SimdBackend,
    output: &mut [O],
    output_stride: usize,
    preds: [&[i32]; 2],
    mask: (&[u8], usize),
    size: (usize, usize),
    bit_depth: BitDepth,
) {
    let max = i32::from(bit_depth.max_sample());
    with_wide_simd!(backend, output, simd, out => {
        mask_block((out, output_stride), preds, mask, size, |p0, p1, m, out| {
            WideSample::put(wide_blend(simd, (p0, p1), load_bytes(simd, *m), max), out);
        });
    });
}

/// `blend_diff_weighted_u8_with` of `i32` compound predictors at either bit depth, into `u8` or `u16` samples.
pub fn blend_diff_weighted_wide_with<O: ReconSample>(
    backend: SimdBackend,
    output: &mut [O],
    output_stride: usize,
    preds: [&[i32]; 2],
    size: (usize, usize),
    inv_depth: (bool, BitDepth),
    chroma_mask: Option<(&mut [u8], usize, (u32, u32))>,
) {
    blend_diff_weighted_wide_with_kernels(
        backend,
        crate::KernelSelection::default(),
        output,
        output_stride,
        preds,
        size,
        inv_depth,
        chroma_mask,
    );
}

/// `blend_diff_weighted_wide_with` using caller-selected `kernels`.
#[doc(hidden)]
#[expect(clippy::too_many_arguments)]
pub fn blend_diff_weighted_wide_with_kernels<O: ReconSample>(
    backend: SimdBackend,
    kernels: crate::KernelSelection,
    output: &mut [O],
    output_stride: usize,
    preds: [&[i32]; 2],
    size: (usize, usize),
    (inverse, bit_depth): (bool, BitDepth),
    mut chroma_mask: Option<(&mut [u8], usize, (u32, u32))>,
) {
    #[cfg(not(target_arch = "x86_64"))]
    let _ = (kernels, &mut chroma_mask);
    let max = i32::from(bit_depth.max_sample());
    let diff_round = u32::from(bit_depth.bits() - 8) + 4;
    let weights = (1 << (diff_round - 1), diff_round + 4);
    #[cfg(target_arch = "x86_64")]
    if let Some(v4) = kernels.avx512_v4()
        && size.0 >= 16
        && size.0.is_multiple_of(16)
        && let Some(out) = O::u16_slice_mut(&mut *output)
        && crate::avx512_v4::blend_diff_weighted_wide_u16(
            v4,
            out,
            output_stride,
            preds,
            size,
            (inverse, max, weights),
            chroma_mask.as_mut().map(|(m, s, sub)| (&mut **m, *s, *sub)),
        )
    {
        return;
    }
    with_wide_simd!(backend, output, simd, out => {
        let flip = i16x8::splat(simd, if inverse { 64 } else { 0 });
        diff_block(simd, (out, output_stride), preds, size, chroma_mask, #[inline(always)] |p0, p1, out| {
            let m = wide_weight(simd, (p0, p1), flip, weights);
            WideSample::put(wide_blend(simd, (p0, p1), m, max), out);
            m
        });
    });
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn blend_i16<S: Simd, const TEN_BIT: bool>(p0: i16x8<S>, p1: i16x8<S>, mask: i16x8<S>) -> u16x8<S> {
    let simd = p1.simd;
    splot_core::in_scope!(simd, {
        let (low, high, bias_round, max) = if TEN_BIT {
            let m1 = i16x8::splat(simd, 64) - mask;
            #[cfg(target_arch = "aarch64")]
            let (low, high) = {
                let (l0, h0) = p0.widening_mul(mask);
                let (l1, h1) = p1.widening_mul(m1);
                (l1 + l0, h1 + h0)
            };
            #[cfg(not(target_arch = "aarch64"))]
            let (low, high) = (
                p0.zip_low(p1).pairwise_dot_product(mask.zip_low(m1)),
                p0.zip_high(p1).pairwise_dot_product(mask.zip_high(m1)),
            );
            (low, high, (512 << 10) + 512, 1023i16)
        } else {
            let (diff, scale) = (p0 - p1, i16x8::splat(simd, 64));
            (
                diff.zip_low(p1).pairwise_dot_product(mask.zip_low(scale)),
                diff.zip_high(p1).pairwise_dot_product(mask.zip_high(scale)),
                512,
                255i16,
            )
        };
        ((low + bias_round) >> 10)
            .narrow((high + bias_round) >> 10)
            .max(0)
            .min(max)
            .bitcast()
    })
}

trait NarrowOut: Copy + Default {
    fn put<S: Simd>(values: u16x8<S>, output: &mut [Self; LANES]);
    fn put16<S: Simd>(a: u16x8<S>, b: u16x8<S>, output: &mut [Self; 16]);
}

impl NarrowOut for u8 {
    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn put<S: Simd>(values: u16x8<S>, output: &mut [u8; LANES]) {
        *output = to_bytes(values);
    }
    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn put16<S: Simd>(a: u16x8<S>, b: u16x8<S>, output: &mut [u8; 16]) {
        a.narrow(b).store_array(output);
    }
}

impl NarrowOut for u16 {
    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn put<S: Simd>(values: u16x8<S>, output: &mut [u16; LANES]) {
        *output = values.to_array();
    }
    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn put16<S: Simd>(a: u16x8<S>, b: u16x8<S>, output: &mut [u16; 16]) {
        a.combine(b).store_array(output);
    }
}

#[inline]
fn wide_blend<S: Simd>(
    simd: S,
    (p0, p1): (&[i32; LANES], &[i32; LANES]),
    mask: i16x8<S>,
    max: i32,
) -> [i32x4<S>; 2] {
    splot_core::in_scope!(simd, {
        let (low, high) = mask.widen();
        let mask = simd.combine_i32x4(low, high);
        let (p0, p1) = (i32x8::from_slice(simd, p0), i32x8::from_slice(simd, p1));
        let value = (((p1 << 6) + mask * (p0 - p1) + 512) >> 10).max(0).min(max);
        let (low, high) = simd.split_i32x8(value);
        [low, high]
    })
}

#[inline]
fn wide_weight<S: Simd>(
    simd: S,
    (p0, p1): (&[i32; LANES], &[i32; LANES]),
    flip: i16x8<S>,
    (round, shift): (i32, u32),
) -> i16x8<S> {
    splot_core::in_scope!(simd, {
        let (p0, p1) = (i32x8::from_slice(simd, p0), i32x8::from_slice(simd, p1));
        let weight = ((((p0 - p1).abs() + round) >> shift) + 38).min(64);
        let (low, high) = simd.split_i32x8(weight);
        (flip - low.narrow(high)).abs()
    })
}

trait WideSample: Copy + Default {
    fn put<S: Simd>(values: [i32x4<S>; 2], output: &mut [Self; LANES]);
}

impl WideSample for u8 {
    #[inline]
    fn put<S: Simd>(values: [i32x4<S>; 2], output: &mut [u8; LANES]) {
        let values: i16x8<S> = values[0].saturating_narrow(values[1]);
        *output = to_bytes(values.bitcast());
    }
}

impl WideSample for u16 {
    #[inline]
    fn put<S: Simd>(values: [i32x4<S>; 2], output: &mut [u16; LANES]) {
        let values: i16x8<S> = values[0].saturating_narrow(values[1]);
        *output = values.bitcast::<u16x8<S>>().to_array();
    }
}

#[inline]
fn load_bytes<S: Simd>(simd: S, bytes: [u8; LANES]) -> i16x8<S> {
    let (low, _) = u64x2::splat(simd, u64::from_le_bytes(bytes))
        .bitcast::<u8x16<S>>()
        .widen();
    low.bitcast()
}

#[inline]
fn to_bytes<S: Simd>(values: u16x8<S>) -> [u8; LANES] {
    values.narrow(values).bitcast::<u64x2<S>>()[0].to_le_bytes()
}

#[inline]
fn validate_mask_block<'a, P>(
    stride: usize,
    preds: [&'a [P]; 2],
    (mask, mask_stride): (&'a [u8], usize),
    (w, h): (usize, usize),
) -> Option<([&'a [P]; 2], &'a [u8])> {
    if w == 0 || h == 0 || stride < w || mask_stride < w {
        return None;
    }
    let mask_len = (h - 1).checked_mul(mask_stride)?.checked_add(w)?;
    let len = w.checked_mul(h)?;
    Some((
        [preds[0].get(..len)?, preds[1].get(..len)?],
        mask.get(..mask_len)?,
    ))
}

#[inline]
fn pad<V: Copy + Default>(tail: &[V]) -> [V; LANES] {
    let mut lanes = [V::default(); LANES];
    if let Some(lanes) = lanes.get_mut(..tail.len()) {
        lanes.copy_from_slice(tail); // splot-copy-ok: narrow strided or tail row into one vector
    }
    lanes
}

#[inline]
fn mask_block<P: Copy + Default, O: Copy + Default>(
    (output, stride): (&mut [O], usize),
    preds: [&[P]; 2],
    (mask, mask_stride): (&[u8], usize),
    (w, h): (usize, usize),
    chunk: impl Fn(&[P; LANES], &[P; LANES], &[u8; LANES], &mut [O; LANES]),
) {
    let Some((preds, mask)) = validate_mask_block(stride, preds, (mask, mask_stride), (w, h))
    else {
        return;
    };
    if mask_stride != w && w < LANES {
        small_strided_rows((output, stride), preds, (mask, mask_stride), w, &chunk);
        return;
    }
    match w {
        1 => small_block::<P, O, 1>((output, stride), preds, mask, chunk),
        2 => small_block::<P, O, 2>((output, stride), preds, mask, chunk),
        4 => small_block::<P, O, 4>((output, stride), preds, mask, chunk),
        8 => rows_block::<P, O, LANES, 1>((output, stride), preds, (mask, mask_stride), w, chunk),
        16 => rows_block::<P, O, LANES, 2>((output, stride), preds, (mask, mask_stride), w, chunk),
        32 => rows_block::<P, O, LANES, 4>((output, stride), preds, (mask, mask_stride), w, chunk),
        9.. => rows_block::<P, O, LANES, 0>((output, stride), preds, (mask, mask_stride), w, chunk),
        _ => {}
    }
}

#[inline]
fn emit_row<'a, O: Copy>(output: &'a mut [O], stride: usize, values: &[O]) -> &'a mut [O] {
    let (out, rest) = output.split_at_mut(stride.min(output.len()));
    if let Some(out) = out.get_mut(..values.len()) {
        out.copy_from_slice(values); // splot-copy-ok: narrow block strided or tail row
    }
    rest
}

#[cold]
#[inline(never)]
fn small_strided_rows<P: Copy + Default, O: Copy + Default>(
    (mut output, stride): (&mut [O], usize),
    [p0, p1]: [&[P]; 2],
    (mask, mask_stride): (&[u8], usize),
    w: usize,
    chunk: &impl Fn(&[P; LANES], &[P; LANES], &[u8; LANES], &mut [O; LANES]),
) {
    for ((row0, row1), mrow) in p0
        .chunks_exact(w)
        .zip(p1.chunks_exact(w))
        .zip(mask.chunks(mask_stride))
    {
        let mut values = [O::default(); LANES];
        chunk(&pad(row0), &pad(row1), &pad(&mrow[..w]), &mut values);
        output = emit_row(output, stride, &values[..w]);
    }
}

#[inline]
fn rows_block<P: Copy, O: Copy, const K: usize, const N: usize>(
    (output, stride): (&mut [O], usize),
    [p0, p1]: [&[P]; 2],
    (mask, mask_stride): (&[u8], usize),
    w: usize,
    chunk: impl Fn(&[P; K], &[P; K], &[u8; K], &mut [O; K]),
) {
    let w = if N == 0 { w } else { K * N };
    let rows = p0.chunks_exact(w).zip(p1.chunks_exact(w));
    for (((row0, row1), masks), out) in rows
        .zip(mask.chunks(mask_stride))
        .zip(output.chunks_mut(stride))
    {
        let Some(out) = out.get_mut(..w) else { return };
        let masks = &masks[..w];
        let chunks = row0.as_chunks().0.iter().zip(row1.as_chunks().0);
        for ((p0, p1), (m, out)) in
            chunks.zip(masks.as_chunks().0.iter().zip(out.as_chunks_mut().0))
        {
            chunk(p0, p1, m, out);
        }
        if !w.is_multiple_of(K)
            && let (Some(p0), Some(p1), Some(m), Some(out)) = (
                row0.last_chunk(),
                row1.last_chunk(),
                masks.last_chunk(),
                out.last_chunk_mut(),
            )
        {
            chunk(p0, p1, m, out);
        }
    }
}

#[inline]
fn small_block<P: Copy + Default, O: Copy + Default, const W: usize>(
    (output, stride): (&mut [O], usize),
    [p0, p1]: [&[P]; 2],
    mask: &[u8],
    chunk: impl Fn(&[P; LANES], &[P; LANES], &[u8; LANES], &mut [O; LANES]),
) {
    let mut output = output;
    let ((chunks0, tail0), (chunks1, tail1)) = (p0.as_chunks(), p1.as_chunks());
    let (masks, tail_mask) = mask.as_chunks();
    for ((p0, p1), m) in chunks0.iter().zip(chunks1).zip(masks) {
        let mut values = [O::default(); LANES];
        chunk(p0, p1, m, &mut values);
        for values in values.as_chunks::<W>().0.iter().take(LANES / W) {
            output = emit_row(output, stride, values);
        }
    }
    if !tail0.is_empty() {
        let mut values = [O::default(); LANES];
        chunk(&pad(tail0), &pad(tail1), &pad(tail_mask), &mut values);
        for values in values.chunks_exact(W).take(tail0.len() / W) {
            output = emit_row(output, stride, values);
        }
    }
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn diff_block<S: Simd, P: Copy, O: Copy>(
    simd: S,
    (output, stride): (&mut [O], usize),
    preds: [&[P]; 2],
    (w, h): (usize, usize),
    chroma: ChromaMask<'_>,
    weighted: impl Fn(&[P; LANES], &[P; LANES], &mut [O; LANES]) -> i16x8<S>,
) {
    let len = w.wrapping_mul(h);
    let (Some(p0), Some(p1)) = (preds[0].get(..len), preds[1].get(..len)) else {
        return;
    };
    if w < LANES || stride < w || chroma.as_ref().is_some_and(|c| c.1 < (w >> c.2.0)) {
        return;
    }
    diff_rows(simd, (output, stride), [p0, p1], w, chroma, weighted);
}

#[inline]
fn diff_rows<S: Simd, P: Copy, O: Copy>(
    simd: S,
    (output, stride): (&mut [O], usize),
    [p0, p1]: [&[P]; 2],
    w: usize,
    chroma: ChromaMask<'_>,
    weighted: impl Fn(&[P; LANES], &[P; LANES], &mut [O; LANES]) -> i16x8<S>,
) {
    splot_core::in_scope!(simd, {
        let weights = {
            #[inline(always)]
            |((p0, p1), out): Chunk<'_, P, O>| weighted(p0, p1, out)
        };
        let rows = p0
            .chunks_exact(w)
            .zip(p1.chunks_exact(w))
            .zip(output.chunks_mut(stride));
        let Some((mask, mask_stride, sub)) = chroma else {
            for ((row0, row1), out) in rows {
                let Some(chunks) = row(row0, row1, out) else {
                    return;
                };
                chunks.for_each(|c| {
                    weights(c);
                });
            }
            return;
        };
        let mut masks = mask
            .chunks_mut(mask_stride)
            .map(|m| m.get_mut(..w >> sub.0));
        if matches!(sub, (0 | 1, 0)) {
            for ((row0, row1), out) in rows {
                let (Some(chunks), Some(mask)) = (row(row0, row1, out), masks.next().flatten())
                else {
                    return;
                };
                if sub.0 == 0 {
                    for (c, m) in chunks.zip(mask.as_chunks_mut().0) {
                        *m = to_bytes(weights(c).bitcast());
                    }
                } else {
                    for (c, m) in chunks.zip(mask.as_chunks_mut().0) {
                        store_quarter((weights(c).pairwise_widening_add() + 1) >> 1, m);
                    }
                }
            }
        } else if sub == (1, 1) {
            let pairs = p0.chunks_exact(2 * w).zip(p1.chunks_exact(2 * w));
            for ((rows0, rows1), (out, mask)) in pairs.zip(output.chunks_mut(2 * stride).zip(masks))
            {
                let ((u0, l0), (u1, l1)) = (rows0.split_at(w), rows1.split_at(w));
                let (uo, lo) = out.split_at_mut(stride.min(out.len()));
                let (Some(upper), Some(lower), Some(mask)) =
                    (row(u0, u1, uo), row(l0, l1, lo), mask)
                else {
                    return;
                };
                for ((u, l), mask) in upper.zip(lower).zip(mask.as_chunks_mut().0) {
                    store_quarter(
                        (weights(u).pairwise_widening_add()
                            + weights(l).pairwise_widening_add()
                            + 2)
                            >> 2,
                        mask,
                    );
                }
            }
        }
    });
}

#[inline]
fn row<'a, P, O>(
    row0: &'a [P],
    row1: &'a [P],
    out: &'a mut [O],
) -> Option<impl Iterator<Item = Chunk<'a, P, O>>> {
    let chunks = row0.as_chunks().0.iter().zip(row1.as_chunks().0);
    Some(chunks.zip(out.get_mut(..row0.len())?.as_chunks_mut().0))
}

#[inline]
pub(crate) fn subsample_mask_with_kernels(
    backend: SimdBackend,
    kernels: crate::KernelSelection,
    luma: &[u8],
    stride: usize,
    mask: &mut [u8],
    w: usize,
    sub_y: u32,
) {
    #[cfg(not(target_arch = "x86_64"))]
    let _ = kernels;
    #[cfg(target_arch = "x86_64")]
    if let Some(v4) = kernels.avx512_v4()
        && w >= 32
        && w.is_multiple_of(32)
        && crate::avx512_v4::subsample_mask(v4, luma, stride, mask, w, sub_y)
    {
        return;
    }
    splot_core::with_simd!(backend, simd => subsample_mask_simd(simd, luma, stride, mask, w, sub_y));
}

#[inline]
fn subsample_mask_simd<S: Simd>(
    simd: S,
    luma: &[u8],
    stride: usize,
    mask: &mut [u8],
    w: usize,
    sub_y: u32,
) {
    let pairs = |y: usize| {
        luma.get(y * stride..)
            .unwrap_or_default()
            .get(..2 * w)
            .unwrap_or_default()
    };
    for (y, out) in mask.chunks_exact_mut(w.max(1)).enumerate() {
        let (upper, lower) = (pairs(y << sub_y), pairs((y << sub_y) + sub_y as usize));
        let ((wide_upper, upper), (wide_lower, lower)) =
            (upper.as_chunks::<32>(), lower.as_chunks::<32>());
        let (wide_out, out) = out.as_chunks_mut::<16>();
        for ((upper, lower), out) in wide_upper.iter().zip(wide_lower).zip(wide_out) {
            let sums = u8x32::load_array_ref(simd, upper).pairwise_widening_add()
                + u8x32::load_array_ref(simd, lower).pairwise_widening_add();
            let (low, high) = simd.split_u16x16((sums + 2) >> 2);
            low.narrow(high).store_array(out);
        }
        let rows = upper.as_chunks().0.iter().zip(lower.as_chunks().0);
        for ((upper, lower), out) in rows.zip(out.as_chunks_mut().0) {
            let sums = load_bytes(simd, *upper).pairwise_widening_add()
                + load_bytes(simd, *lower).pairwise_widening_add();
            store_quarter((sums + 2) >> 2, out);
        }
    }
}

#[inline]
fn store_quarter<S: Simd>(values: i32x4<S>, output: &mut [u8; LANES / 2]) {
    let bytes = to_bytes(values.narrow(values).bitcast());
    *output = core::array::from_fn(|lane| bytes[lane]);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec_blend(p0: i32, p1: i32, m: i32, max: i32) -> u16 {
        (((m * p0 + (64 - m) * p1) + 512) >> 10).clamp(0, max) as u16
    }

    fn spec_weight(p0: i32, p1: i32, inv: bool, dr: u32) -> i32 {
        let m = (38 + (((p0 - p1).abs() + (1 << (dr - 1))) >> dr) / 16).clamp(0, 64);
        if inv { 64 - m } else { m }
    }

    fn pat_samples(len: usize, low: i32, high: i32, pat: u8, seed: usize) -> Vec<i32> {
        (0..len)
            .map(|i| match pat {
                0 => 0,
                1 => high,
                2 => {
                    if i & 1 == 0 {
                        low
                    } else {
                        high
                    }
                }
                _ => ((i * 2_654_435_761 + seed * 97) % (high - low + 1) as usize) as i32 + low,
            })
            .collect()
    }

    fn check_diff<O: ReconSample>(
        out: &[O],
        chroma: &[u8],
        p0: &[i32],
        p1: &[i32],
        w: usize,
        (sx, sy): (u32, u32),
        (inv, dr, max): (bool, u32, i32),
    ) {
        let m = |i| spec_weight(p0[i], p1[i], inv, dr);
        for (i, got) in out.iter().enumerate() {
            assert_eq!(got.to_u16(), spec_blend(p0[i], p1[i], m(i), max));
        }
        let (cw, shift) = (w >> sx, sx + sy);
        for (i, &got) in chroma.iter().enumerate() {
            let (x, y) = ((i % cw) << sx, (i / cw) << sy);
            let sum: i32 = (0..=sy as usize)
                .flat_map(|dy| (0..=sx as usize).map(move |dx| m((y + dy) * w + x + dx)))
                .sum();
            assert_eq!(i32::from(got), (sum + ((1 << shift) >> 1)) >> shift);
        }
    }

    fn wide_case<O: ReconSample>(bd: BitDepth) {
        let b = crate::test_backend();
        let (low, high) = if bd == BitDepth::Eight {
            (-5132, 9212)
        } else {
            (-20588, 36956)
        };
        let (max, dr) = (i32::from(bd.max_sample()), u32::from(bd.bits() - 8) + 4);
        for (w, h) in [(1, 8), (2, 3), (4, 6), (8, 2), (12, 3), (16, 4), (32, 2)] {
            for pat in 0..4u8 {
                let p0 = pat_samples(w * h, low, high, pat, w);
                let p1 = pat_samples(w * h, low, high, (pat + 1) % 4, h + 7);
                let refs = [p0.as_slice(), p1.as_slice()];
                let mask: Vec<u8> = (0..w * h).map(|i| ((i * 13 + w) % 65) as u8).collect();
                let mut out = vec![O::default(); w * h];
                blend_mask_wide_with(b, &mut out, w, refs, &mask, (w, h), bd);
                for (i, got) in out.iter().enumerate() {
                    assert_eq!(
                        got.to_u16(),
                        spec_blend(p0[i], p1[i], i32::from(mask[i]), max)
                    );
                }
                if w % LANES != 0 {
                    continue;
                }
                for inv in [false, true] {
                    for sub @ (sx, sy) in [(0, 0), (1, 0), (1, 1)] {
                        let mut ch = vec![0; (w >> sx) * (h >> sy)];
                        let opt = Some((&mut ch[..], w >> sx, sub));
                        blend_diff_weighted_wide_with(b, &mut out, w, refs, (w, h), (inv, bd), opt);
                        check_diff(&out, &ch, &p0, &p1, w, sub, (inv, dr, max));
                    }
                }
            }
        }
    }

    #[test]
    fn narrow_and_wide_blends_match_spec_and_never_panic() {
        let b = crate::test_backend();
        let shapes = [
            (1, 3),
            (2, 5),
            (4, 3),
            (8, 2),
            (9, 3),
            (16, 4),
            (17, 2),
            (32, 2),
            (64, 2),
        ];
        for (bw, bh) in shapes {
            for pat in 0..4u8 {
                let w0 = pat_samples(bw * bh, -5132, 9212, pat, bw);
                let w1 = pat_samples(bw * bh, -5132, 9212, (pat + 2) % 4, bh + 1);
                let p0: Vec<i16> = w0.iter().map(|&v| v as i16).collect();
                let p1: Vec<i16> = w1.iter().map(|&v| v as i16).collect();
                let mask: Vec<u8> = (0..bw * bh).map(|i| ((i * 29 + bh) % 65) as u8).collect();
                let (stride, mut out) = (bw + 5, vec![0x5a; bh * (bw + 5) + 3]);
                blend_mask_u8_with(b, &mut out, stride, [&p0, &p1], &mask, (bw, bh));
                for (idx, &got) in out.iter().enumerate() {
                    let (row, col) = (idx / stride, idx % stride);
                    let want = if row < bh && col < bw {
                        spec_blend(
                            w0[row * bw + col],
                            w1[row * bw + col],
                            i32::from(mask[row * bw + col]),
                            255,
                        ) as u8
                    } else {
                        0x5a
                    };
                    assert_eq!(got, want);
                }
                if bw % LANES == 0 && bh % 2 == 0 {
                    for inv in [false, true] {
                        for sub @ (sx, sy) in [(0, 0), (1, 0), (1, 1)] {
                            let (mut out, mut ch) =
                                (vec![0; bw * bh], vec![0; (bw >> sx) * (bh >> sy)]);
                            let opt = Some((&mut ch[..], bw >> sx, sub));
                            blend_diff_weighted_u8_with(
                                b,
                                &mut out,
                                bw,
                                [&p0, &p1],
                                (bw, bh),
                                inv,
                                opt,
                            );
                            check_diff(&out, &ch, &w0, &w1, bw, sub, (inv, 4, 255));
                        }
                    }
                }
            }
        }
        wide_case::<u8>(BitDepth::Eight);
        wide_case::<u16>(BitDepth::Eight);
        wide_case::<u16>(BitDepth::Ten);
        for (bw, bh) in [(1, 3), (4, 6), (8, 2), (16, 4), (32, 2)] {
            for pat in 0..4u8 {
                let w0 = pat_samples(bw * bh, -20588, 36956, pat, bw);
                let w1 = pat_samples(bw * bh, -20588, 36956, (pat + 1) % 4, bh + 5);
                let p0: Vec<i16> = w0.iter().map(|&v| (v - 8192) as i16).collect();
                let p1: Vec<i16> = w1.iter().map(|&v| (v - 8192) as i16).collect();
                let mask: Vec<u8> = (0..bw * bh).map(|i| ((i * 19 + bw) % 65) as u8).collect();
                let (stride, mut out) = (bw + 3, vec![0u16; bh * (bw + 3)]);
                blend_mask_strided_i16_with(
                    b,
                    &mut out,
                    stride,
                    [&p0, &p1],
                    (&mask, bw),
                    (bw, bh),
                    BitDepth::Ten,
                );
                for row in 0..bh {
                    for col in 0..bw {
                        let i = row * bw + col;
                        assert_eq!(
                            out[row * stride + col],
                            spec_blend(w0[i], w1[i], i32::from(mask[i]), 1023)
                        );
                    }
                }
                if bw % LANES == 0 && bh % 2 == 0 {
                    for inv in [false, true] {
                        for sub @ (sx, sy) in [(0, 0), (1, 0), (1, 1)] {
                            let (mut out, mut ch) =
                                (vec![0u16; bw * bh], vec![0; (bw >> sx) * (bh >> sy)]);
                            blend_diff_weighted_i16_with(
                                b,
                                &mut out,
                                bw,
                                [&p0, &p1],
                                (bw, bh),
                                (inv, BitDepth::Ten),
                                Some((&mut ch, bw >> sx, sub)),
                            );
                            check_diff(&out, &ch, &w0, &w1, bw, sub, (inv, 6, 1023));
                        }
                    }
                }
            }
        }

        let (ps, ws, mut out) = (
            [&[0i16; 64][..], &[0; 64]],
            [&[0i32; 64][..], &[0; 64]],
            [0u8; 64],
        );
        let cases = [
            (0, 64, 64, (8, 8)),
            (8, 64, 3, (4, 4)),
            (8, 64, 64, (3, 8)),
            (8, 9, 64, (8, 8)),
        ];
        for (st, len, mlen, sz) in cases {
            let (dst, m, mut ch) = (&mut out[..len], &[0; 64][..mlen], [0u8; 16]);
            blend_mask_u8_with(b, dst, st, ps, m, sz);
            blend_mask_wide_with(b, dst, st, ws, m, sz, BitDepth::Ten);
            blend_diff_weighted_u8_with(b, dst, st, ps, sz, false, Some((&mut ch, 2, (1, 1))));
            let opt = Some((&mut ch[..], 0, (2, 2)));
            blend_diff_weighted_wide_with(b, dst, st, ws, sz, (true, BitDepth::Eight), opt);
        }
        #[cfg(target_arch = "x86_64")]
        if let Some(_v4) = crate::wide_kernels::test_support::native_avx512()
            && let Ok(res) = splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Avx512)
        {
            let k = crate::KernelSelection::of(res);
            for (bw, bh) in [(32usize, 4usize), (64, 4), (48, 2)] {
                let w0 = pat_samples(bw * bh, -5132, 9212, 3, bw);
                let w1 = pat_samples(bw * bh, -5132, 9212, 2, bh + 1);
                let p0: Vec<i16> = w0.iter().map(|&v| v as i16).collect();
                let p1: Vec<i16> = w1.iter().map(|&v| v as i16).collect();
                let mask: Vec<u8> = (0..bw * bh).map(|i| ((i * 29 + bh) % 65) as u8).collect();
                let (st, mut o_v4, mut o_ref) = (
                    bw + 5,
                    vec![0x5au8; bh * (bw + 5)],
                    vec![0x5au8; bh * (bw + 5)],
                );
                blend_mask_u8_with_kernels(b, k, &mut o_v4, st, [&p0, &p1], &mask, (bw, bh));
                blend_mask_u8_with(b, &mut o_ref, st, [&p0, &p1], &mask, (bw, bh));
                assert_eq!(o_v4, o_ref);
                let (mut u_v4, mut u_ref) = (vec![0u16; bh * st], vec![0u16; bh * st]);
                blend_mask_wide_with_kernels(
                    b,
                    k,
                    &mut u_v4,
                    st,
                    [&w0, &w1],
                    &mask,
                    (bw, bh),
                    BitDepth::Ten,
                );
                blend_mask_wide_with(
                    b,
                    &mut u_ref,
                    st,
                    [&w0, &w1],
                    &mask,
                    (bw, bh),
                    BitDepth::Ten,
                );
                assert_eq!(u_v4, u_ref);
                if bw % 32 == 0 {
                    for inv in [false, true] {
                        for sub @ (sx, sy) in [(0, 0), (1, 0), (1, 1)] {
                            let (mut c_v4, mut c_ref) = (
                                vec![0u8; (bw >> sx) * (bh >> sy)],
                                vec![0u8; (bw >> sx) * (bh >> sy)],
                            );
                            blend_diff_weighted_u8_with_kernels(
                                b,
                                k,
                                &mut o_v4,
                                st,
                                [&p0, &p1],
                                (bw, bh),
                                inv,
                                Some((&mut c_v4, bw >> sx, sub)),
                            );
                            blend_diff_weighted_u8_with(
                                b,
                                &mut o_ref,
                                st,
                                [&p0, &p1],
                                (bw, bh),
                                inv,
                                Some((&mut c_ref, bw >> sx, sub)),
                            );
                            assert_eq!((&o_v4, &c_v4), (&o_ref, &c_ref));
                            blend_diff_weighted_wide_with_kernels(
                                b,
                                k,
                                &mut u_v4,
                                st,
                                [&w0, &w1],
                                (bw, bh),
                                (inv, BitDepth::Ten),
                                Some((&mut c_v4, bw >> sx, sub)),
                            );
                            blend_diff_weighted_wide_with(
                                b,
                                &mut u_ref,
                                st,
                                [&w0, &w1],
                                (bw, bh),
                                (inv, BitDepth::Ten),
                                Some((&mut c_ref, bw >> sx, sub)),
                            );
                            assert_eq!((&u_v4, &c_v4), (&u_ref, &c_ref));
                        }
                    }
                }
            }
            let luma: Vec<u8> = (0..128 * 8).map(|i| ((i * 19) % 65) as u8).collect();
            for sub_y in [0u32, 1] {
                let (mut m_v4, mut m_ref) = (vec![0u8; 64 * 4], vec![0u8; 64 * 4]);
                subsample_mask_with_kernels(b, k, &luma, 128, &mut m_v4, 64, sub_y);
                subsample_mask_with_kernels(
                    b,
                    crate::KernelSelection::default(),
                    &luma,
                    128,
                    &mut m_ref,
                    64,
                    sub_y,
                );
                assert_eq!(m_v4, m_ref);
            }
        }
    }
}
