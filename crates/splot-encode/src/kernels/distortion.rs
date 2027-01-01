// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! SAD, SSE, residual, and Hadamard SATD over strided sample blocks.
//!
//! One kernel serves both sample types: a load widens `u8` in the register.
//! Every slice holds the whole block, and samples have at most 10 bits, so
//! differences and 8x8 Hadamard partial sums fit `i16`, and 4,096 squares fit
//! a `u32` lane. Loops keep two sums, because one waits for each addition.

#[cfg(target_arch = "x86_64")]
use fearless_simd::SimdInto as _;
use fearless_simd::{
    Bytes as _, Simd, SimdBase, SimdCombine as _, SimdInt, SimdIntWiden as _, SimdNarrow as _,
    SimdSplit as _, SimdWiden as _, i16x8, i16x16, i32x4, i32x8, u8x16, u8x32, u16x8, u16x16,
    u32x4, u32x8, u64x4,
};
use splot_core::simd::SimdBackend;
use splot_recon::{PlaneSlice, ReconSample};

mod source;
pub(crate) use source::{read_column, source_intra};

use super::motion::load8;
use super::{BlockDims, fresh_lanes, load_last_i32x8, load_last16};

/// The first `dims.height()` rows of a strided block, each `dims.width()` wide.
#[cfg(test)]
fn rows<T>(samples: &[T], stride: usize, dims: BlockDims) -> impl Iterator<Item = &[T]> {
    let (width, height) = (dims.width(), dims.height());
    assert!(stride >= width && samples.len() >= (height - 1) * stride + width);
    samples
        .chunks(stride)
        .take(height)
        .map(move |row| &row[..width])
}

#[cfg(test)]
fn row_pairs<'a, T>(
    src: &'a [T],
    src_stride: usize,
    pred: &'a [T],
    pred_stride: usize,
    dims: BlockDims,
) -> impl Iterator<Item = (&'a [T], &'a [T])> {
    rows(src, src_stride, dims).zip(rows(pred, pred_stride, dims))
}

#[cfg(test)]
pub(super) fn sad_scalar<T: ReconSample>(
    src: &[T],
    src_stride: usize,
    pred: &[T],
    pred_stride: usize,
    dims: BlockDims,
) -> u32 {
    row_pairs(src, src_stride, pred, pred_stride, dims)
        .flat_map(|(a, b)| a.iter().zip(b))
        .map(|(a, b)| u32::from(a.to_u16().abs_diff(b.to_u16())))
        .sum()
}

#[cfg(test)]
pub(super) fn sse_row_scalar<T: ReconSample>(a: &[T], b: &[T]) -> u64 {
    a.iter()
        .zip(b)
        .map(|(a, b)| u64::from(a.to_u16().abs_diff(b.to_u16())).pow(2))
        .sum()
}

/// Four rows of four samples in raster order.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(super) fn load4x4<S: Simd, T: ReconSample>(simd: S, [a, b, c, d]: [&[T; 4]; 4]) -> u16x16<S> {
    if T::u16_slice(a).is_some() {
        let row = {
            #[inline(always)]
            |[a, b, c, d]: &[T; 4]| {
                let at = |x: &T, lane: u32| u64::from(x.to_u16()) << (16 * lane);
                at(a, 0) | at(b, 1) | at(c, 2) | at(d, 3)
            }
        };
        return u64x4::load_array(simd, [row(a), row(b), row(c), row(d)]).bitcast();
    }
    let row = {
        #[inline(always)]
        |[a, b, c, d]: &[T; 4]| {
            let byte = |x: &T| x.to_u16() as u8;
            u32::from_le_bytes([byte(a), byte(b), byte(c), byte(d)])
        }
    };
    let rows = u32x4::load_array(simd, [row(a), row(b), row(c), row(d)]);
    let (lo, hi) = rows.bitcast::<u8x16<S>>().widen();
    lo.combine(hi)
}

/// The first four samples of four rows.
#[expect(
    clippy::inline_always,
    reason = "its checks fold into those of the caller"
)]
#[inline(always)]
pub(super) fn rows4x4<T>(samples: &[T], stride: usize) -> [&[T; 4]; 4] {
    let row = {
        #[inline(always)]
        |i: usize| &samples[i * stride..].as_chunks().0[0]
    };
    [row(0), row(1), row(2), row(3)]
}

/// Two rows of eight samples.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(super) fn load8x2<S: Simd, T: ReconSample>(simd: S, samples: &[T], stride: usize) -> u16x16<S> {
    load8(simd, samples).combine(load8(simd, &samples[stride..]))
}

/// Calls `visit` with the samples of two rows of one length, sixteen at a
/// time. The last group of another length has only its fresh samples set.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn row_packs<S: Simd, T: ReconSample>(
    simd: S,
    a: &[T],
    b: &[T],
    mut visit: impl FnMut(u16x16<S>, u16x16<S>),
) {
    for (a, b) in a.as_chunks().0.iter().zip(b.as_chunks().0) {
        visit(T::lanes(simd, a), T::lanes(simd, b));
    }
    if !a.len().is_multiple_of(16) {
        let fresh = u16x16::load_array(simd, fresh_lanes(a.len() % 16));
        visit(load_last16(simd, a) & fresh, load_last16(simd, b) & fresh);
    }
}

/// `rows` rows of a block that is `width` wide. With a bounded stride the
/// length cannot overflow, so this check covers each row.
#[expect(
    clippy::inline_always,
    reason = "its check folds into those of the caller"
)]
#[inline(always)]
pub(super) fn window<T>(samples: &[T], stride: usize, rows: usize, width: usize) -> &[T] {
    assert!(stride <= 1 << 24);
    &samples[..(rows - 1) * stride + width]
}

/// Calls `visit` with each `ROWS` rows of both blocks. The last row of the
/// prediction has `more` samples after the block. With bounded strides the
/// length of a window cannot overflow, so one check of each block covers the
/// rows of a group and the step to the next one. Without `more`, a slice can
/// go on to the end of its last stride.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(super) fn row_groups<T, const ROWS: usize>(
    (mut src, sa): (&[T], usize),
    (mut pred, sb): (&[T], usize),
    (width, height, more): (usize, usize, usize),
    mut visit: impl FnMut(&[T], &[T]),
) {
    assert!([sa, sb, more].iter().all(|&len| len <= 1 << 24));
    let spans = [(ROWS - 1) * sa + width, (ROWS - 1) * sb + width + more];
    assert!(height < 2 * ROWS || sa >= width && sb >= width);
    for _ in 1..height / ROWS {
        let (a, b);
        (a, src) = src.split_at(ROWS * sa);
        if more == 0 {
            (b, pred) = pred.split_at(ROWS * sb);
            visit(a, b);
        } else {
            assert!(pred.len() >= spans[1].max(ROWS * sb));
            (b, pred) = (&pred[..spans[1]], &pred[ROWS * sb..]);
            visit(&a[..spans[0]], b);
        }
    }
    visit(&src[..spans[0]], &pred[..spans[1]]);
}

/// Calls `visit` with the source and prediction samples of a block in raster
/// order: one or two groups of sixteen samples at a time.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(super) fn packs<S: Simd, T: ReconSample>(
    simd: S,
    src: (&[T], usize),
    pred: (&[T], usize),
    dims: BlockDims,
    mut visit: impl FnMut(&[[u16x16<S>; 2]]),
) {
    let (width, height) = (dims.width(), dims.height());
    let load = {
        #[inline(always)]
        |samples: &[T]| T::lanes(simd, &samples.as_chunks().0[0])
    };
    let mut wide = {
        #[inline(always)]
        |width: usize| {
            row_groups::<_, 2>(
                src,
                pred,
                (width, height, 0),
                #[inline(always)]
                |a, b| {
                    for y in 0..2 {
                        let (a, b) = (&a[y * src.1..][..width], &b[y * pred.1..][..width]);
                        for (a, b) in a.as_chunks::<32>().0.iter().zip(b.as_chunks::<32>().0) {
                            visit(&[[load(a), load(b)], [load(&a[16..]), load(&b[16..])]]);
                        }
                    }
                },
            );
        }
    };
    match width {
        4 => row_groups::<_, 4>(
            src,
            pred,
            (4, height, 0),
            #[inline(always)]
            |a, b| {
                visit(&[[
                    load4x4(simd, rows4x4(a, src.1)),
                    load4x4(simd, rows4x4(b, pred.1)),
                ]]);
            },
        ),
        8 => row_groups::<_, 2>(
            src,
            pred,
            (8, height, 0),
            #[inline(always)]
            |a, b| visit(&[[load8x2(simd, a, src.1), load8x2(simd, b, pred.1)]]),
        ),
        16 => row_groups::<_, 2>(
            src,
            pred,
            (16, height, 0),
            #[inline(always)]
            |a, b| visit(&[[load(a), load(b)], [load(&a[src.1..]), load(&b[pred.1..])]]),
        ),
        32 => wide(32),
        64 => wide(64),
        _ => wide(width),
    }
}

/// Four rows of eight bytes.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(super) fn bytes8x4<S: Simd>(simd: S, samples: &[u8], stride: usize) -> u8x32<S> {
    let row = {
        #[inline(always)]
        |y: usize| u64::from_le_bytes(samples[y * stride..].as_chunks().0[0])
    };
    u64x4::load_array(simd, [row(0), row(1), row(2), row(3)]).bitcast()
}

/// Two rows of sixteen bytes.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(super) fn bytes16x2<S: Simd>(simd: S, samples: &[u8], stride: usize) -> u8x32<S> {
    let row = {
        #[inline(always)]
        |samples: &[u8]| u8x16::load_array_ref(simd, &samples.as_chunks().0[0])
    };
    row(samples).combine(row(&samples[stride..]))
}

/// Calls `visit` with the bytes of two blocks at least 8 wide in raster order:
/// one or two groups of 32 bytes at a time.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn byte_packs<S: Simd>(
    simd: S,
    src: (&[u8], usize),
    pred: (&[u8], usize),
    dims: BlockDims,
    mut visit: impl FnMut(&[[u8x32<S>; 2]]),
) {
    let height = dims.height();
    let load = {
        #[inline(always)]
        |bytes: &[u8]| u8x32::load_array_ref(simd, &bytes.as_chunks().0[0])
    };
    let mut wide = {
        #[inline(always)]
        |width: usize| {
            row_groups::<_, 2>(
                src,
                pred,
                (width, height, 0),
                #[inline(always)]
                |a, b| {
                    for y in 0..2 {
                        let (a, b) = (&a[y * src.1..][..width], &b[y * pred.1..][..width]);
                        for (a, b) in a.as_chunks::<64>().0.iter().zip(b.as_chunks::<64>().0) {
                            visit(&[[load(a), load(b)], [load(&a[32..]), load(&b[32..])]]);
                        }
                    }
                },
            );
        }
    };
    match dims.width() {
        8 => row_groups::<_, 4>(
            src,
            pred,
            (8, height, 0),
            #[inline(always)]
            |a, b| visit(&[[bytes8x4(simd, a, src.1), bytes8x4(simd, b, pred.1)]]),
        ),
        16 => row_groups::<_, 4>(
            src,
            pred,
            (16, height, 0),
            #[inline(always)]
            |a, b| {
                let rows = {
                    #[inline(always)]
                    |y: usize| {
                        let (a, b) = (&a[y * src.1..], &b[y * pred.1..]);
                        [bytes16x2(simd, a, src.1), bytes16x2(simd, b, pred.1)]
                    }
                };
                visit(&[rows(0), rows(2)]);
            },
        ),
        32 => row_groups::<_, 2>(
            src,
            pred,
            (32, height, 0),
            #[inline(always)]
            |a, b| visit(&[[load(a), load(b)], [load(&a[src.1..]), load(&b[pred.1..])]]),
        ),
        64 => wide(64),
        width => wide(width),
    }
}

/// Lanes that add up to the sum of the absolute differences in each group of
/// eight bytes.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(super) fn group_sads<S: Simd>(simd: S, a: u8x32<S>, b: u8x32<S>) -> u16x16<S> {
    #[cfg(target_arch = "x86_64")]
    if let Some(t) = simd.level().as_avx2() {
        use core::arch::x86_64::{__m256i, _mm256_sad_epu8};
        fearless_simd::kernel!(
            #[inline]
            fn sad_epu8(_t: Avx2, a: __m256i, b: __m256i) -> __m256i {
                _mm256_sad_epu8(a, b)
            }
        );
        let sums: u8x32<S> = sad_epu8(t, a.into(), b.into()).simd_into(simd);
        return sums.bitcast();
    }
    #[cfg(target_arch = "x86_64")]
    if let Some(t) = simd.level().as_sse2() {
        use core::arch::x86_64::{__m128i, _mm_sad_epu8};
        fearless_simd::kernel!(
            #[inline]
            fn sad_epu8(_t: Sse2, a: __m128i, b: __m128i) -> __m128i {
                _mm_sad_epu8(a, b)
            }
        );
        let (a0, a1) = a.split();
        let (b0, b1) = b.split();
        let lo: u8x16<S> = sad_epu8(t, a0.into(), b0.into()).simd_into(simd);
        let hi: u8x16<S> = sad_epu8(t, a1.into(), b1.into()).simd_into(simd);
        return lo.combine(hi).bitcast();
    }
    simd.pairwise_widening_add_u8x32(a.max(b) - a.min(b))
}

/// Lanes that add up to the sum of the absolute differences of `pairs`, at
/// most 32 of them.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(super) fn byte_sad<S: Simd>(simd: S, pairs: &[[u8x32<S>; 2]]) -> u32x8<S> {
    let mut sums = u16x16::splat(simd, 0);
    for &[a, b] in pairs {
        sums += group_sads(simd, a, b);
    }
    pair_groups(simd, sums)
}

/// Adds the lanes of each pair in a sum of [`group_sads`]. On x86-64 the first
/// lane of a group already holds its complete sum.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(super) fn pair_groups<S: Simd>(simd: S, sums: u16x16<S>) -> u32x8<S> {
    #[cfg(target_arch = "x86_64")]
    if simd.level().as_sse2().is_some() {
        return sums.bitcast();
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = simd;
    sums.pairwise_widening_add()
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn abs_diff_u16<S: Simd>(a: u16x16<S>, b: u16x16<S>) -> u16x16<S> {
    if cfg!(target_arch = "aarch64") {
        a.max(b) - a.min(b)
    } else {
        (a - b).cast_signed().unsigned_abs()
    }
}

/// Lanes that add up to the sum of the absolute differences of `a` and `b`,
/// samples with at most 10 bits. On arm64 the unsigned form and the addition to
/// a sum are two instructions, `uabd` and `uadalp`.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(super) fn sample_sad<S: Simd>(a: u16x16<S>, b: u16x16<S>) -> u32x8<S> {
    if cfg!(target_arch = "aarch64") {
        return (a.max(b) - a.min(b)).pairwise_widening_add();
    }
    let diff = (a - b).cast_signed().abs();
    diff.pairwise_widening_add().cast_unsigned()
}

const GAIN_SHIFT: u32 = 12;

/// The high half of (sample << 5) * gain is the Q12 product with one
/// rounding bit. At gain 65536, using 65535 subtracts at most 1023 before
/// rounding, less than half a unit from an exact integer.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn brighter<S: Simd, T: ReconSample>(simd: S, v: u16x16<S>, gain: u32) -> u16x16<S> {
    let peak = u16x16::splat(simd, T::MAX_VALUE.min(1023));
    let gain = u16x16::splat(simd, u16::try_from(gain).unwrap_or(u16::MAX));
    let (a, b) = (v << 5).widening_mul(gain);
    let high = (a >> 16).relaxed_narrow(b >> 16);
    ((high + 1) >> 1).min(peak)
}

/// Q12 gain that reduces the measured SAD by more than a tenth.
pub(crate) fn match_gain<'a, T: ReconSample>(
    backend: SimdBackend,
    rows: impl Iterator<Item = (&'a [T], &'a [T])> + Clone,
) -> Option<u32> {
    super::encode_simd!(Some(backend), simd => {
        let mut totals = [0u64; 3];
        for (src, pred) in rows.clone() {
            let mut sums = [u32x8::splat(simd, 0); 3];
            row_packs(simd, src, pred, #[inline(always)] |a, b| {
                sums[0] += a.pairwise_widening_add();
                sums[1] += b.pairwise_widening_add();
                sums[2] += sample_sad(a, b);
            });
            for (total, sum) in totals.iter_mut().zip(sums) {
                *total += u64::from(sum.reduce_sum());
            }
        }
        let [source, reference, plain] = totals;
        let gain = ((source << GAIN_SHIFT) / reference.max(1)).min(16 << GAIN_SHIFT) as u32;
        (10 * scaled_sad_with(simd, rows, gain) < 9 * plain).then_some(gain)
    })
}

pub(crate) fn scaled_sad<'a, T: ReconSample>(
    backend: Option<SimdBackend>,
    rows: impl Iterator<Item = (&'a [T], &'a [T])>,
    gain: u32,
) -> u64 {
    super::encode_simd!(backend, simd => scaled_sad_with(simd, rows, gain))
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn scaled_sad_with<'a, S: Simd, T: ReconSample>(
    simd: S,
    rows: impl Iterator<Item = (&'a [T], &'a [T])>,
    gain: u32,
) -> u64 {
    let mut total = 0;
    for (src, pred) in rows {
        let mut sum = u32x8::splat(simd, 0);
        row_packs(
            simd,
            src,
            pred,
            #[inline(always)]
            |a, b| {
                sum += sample_sad(a, brighter::<_, T>(simd, b, gain));
            },
        );
        total += u64::from(sum.reduce_sum());
    }
    total
}

pub(crate) fn scale_samples<T: ReconSample>(
    backend: SimdBackend,
    src: &[T],
    dst: &mut [T],
    gain: u32,
) {
    super::encode_simd!(Some(backend), simd => {
        for (a, b) in src.as_chunks().0.iter().zip(dst.as_chunks_mut().0) {
            super::motion::store16(brighter::<_, T>(simd, T::lanes(simd, a), gain), b);
        }
        if !src.len().is_multiple_of(16) {
            let mut buf = [T::default(); 16];
            super::motion::store16(brighter::<_, T>(simd, load_last16(simd, src), gain), &mut buf);
            super::store_last(dst, &buf);
        }
    });
}

/// Sum and sum of squares of an 8x8 block.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(crate) fn moments8x8<S: Simd, T: ReconSample>(
    simd: S,
    block: &[T],
    stride: usize,
) -> (u64, u64) {
    let mut sum = i32x8::splat(simd, 0);
    let mut squares = i32x8::splat(simd, 0);
    for y in (0..8).step_by(2) {
        let v = load8x2(simd, &block[y * stride..], stride).cast_signed();
        sum += v.pairwise_widening_add();
        squares = add_products(squares, v, v);
    }
    (sum.reduce_sum() as u64, squares.reduce_sum() as u64)
}

/// 1D strip-projection between-strip variance gains for binary, 3-way
/// (`1:2:1`), and uneven 4-way (`4A`/`4B`) splits on each axis (`0` rows/Horz,
/// `1` columns/Vert).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PartitionProjection {
    pub(crate) two_way: [u64; 2],
    pub(crate) three_way: [u64; 2],
    pub(crate) four_a: [u64; 2],
    pub(crate) four_b: [u64; 2],
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn line_sums<S: Simd, T: ReconSample>(
    simd: S,
    block: &[T],
    stride: usize,
    (w, h, row_step): (usize, usize, usize),
    row_sums: &mut [u64; 64],
    col_sums: &mut [u64; 64],
) -> (u64, usize, usize) {
    let zero = u16x16::splat(simd, 0);
    let mut cols = [zero; 8];
    let mut total = 0u64;
    let rows = h / row_step;
    for (r, row) in block.chunks(stride * row_step).take(rows).enumerate() {
        let (full, tail) = row[..w].as_chunks::<16>();
        let mut sum = zero;
        for (col, group) in cols.iter_mut().zip(full) {
            let v = T::lanes(simd, group);
            *col += v;
            sum += v;
        }
        if !tail.is_empty() {
            let v = load_last16(simd, tail);
            cols[full.len()] += v;
            sum += v;
        }
        let s: u64 = sum.as_array().iter().map(|&v| u64::from(v)).sum();
        row_sums[r] = s;
        total += s;
    }
    let cols_out = if w > 64 {
        for k in 0..64 {
            let a = cols[(2 * k) / 16].as_array()[(2 * k) % 16];
            let b = cols[(2 * k + 1) / 16].as_array()[(2 * k + 1) % 16];
            col_sums[k] = u64::from(a) + u64::from(b);
        }
        64
    } else {
        let full_cols = (w / 16) * 16;
        let tail_start = 16 - (w - full_cols);
        for (k, out) in col_sums[..w].iter_mut().enumerate() {
            let (grp, lane) = if k < full_cols {
                (k / 16, k % 16)
            } else {
                (w / 16, tail_start + (k - full_cols))
            };
            *out = u64::from(cols[grp].as_array()[lane]);
        }
        w
    };
    (total, rows, cols_out)
}

/// Variances of the row and column sums, scaled by the squared line counts.
/// Each sum of up to 64 ten-bit samples fits in a word and its square in a double word.
pub(crate) fn line_variances<T: ReconSample>(
    backend: SimdBackend,
    block: &[T],
    stride: usize,
    (w, h): (usize, usize),
) -> [u64; 2] {
    let mut row_sums = [0u64; 64];
    let mut col_sums = [0u64; 64];
    let (total, rows, cols) = super::encode_simd!(Some(backend), simd => {
        match w {
            8 => line_sums(simd, block, stride, (8, h, 1), &mut row_sums, &mut col_sums),
            16 => line_sums(simd, block, stride, (16, h, 1), &mut row_sums, &mut col_sums),
            32 => line_sums(simd, block, stride, (32, h, 1), &mut row_sums, &mut col_sums),
            64 => line_sums(simd, block, stride, (64, h, 1), &mut row_sums, &mut col_sums),
            _ => line_sums(simd, block, stride, (w, h, 1), &mut row_sums, &mut col_sums),
        }
    });
    let row_sq: u64 = row_sums[..rows].iter().map(|&s| s * s).sum();
    let col_sq: u64 = col_sums[..cols].iter().map(|&s| s * s).sum();
    let square = total * total;
    [h as u64 * row_sq - square, w as u64 * col_sq - square]
}

fn axis_projection(sums: &[u64]) -> (u64, u64, u64, u64) {
    let step = sums.len() / 8;
    let e: [u128; 8] = core::array::from_fn(|i| {
        sums[i * step..(i + 1) * step]
            .iter()
            .map(|&v| u128::from(v))
            .sum()
    });
    let total = e.iter().sum::<u128>();
    let sq = total * total;
    let half0 = e[0] + e[1] + e[2] + e[3];
    let half1 = total - half0;
    let two = (2 * (half0 * half0 + half1 * half1)).saturating_sub(sq) as u64;
    let (a, b, c) = (e[0] + e[1], e[2] + e[3] + e[4] + e[5], e[6] + e[7]);
    let three = (4 * a * a + 2 * b * b + 4 * c * c).saturating_sub(sq) as u64;
    let (a1, a2) = (e[1] + e[2], e[3] + e[4] + e[5] + e[6]);
    let four_a =
        (8 * e[0] * e[0] + 4 * a1 * a1 + 2 * a2 * a2 + 8 * e[7] * e[7]).saturating_sub(sq) as u64;
    let (b1, b2) = (e[1] + e[2] + e[3] + e[4], e[5] + e[6]);
    let four_b =
        (8 * e[0] * e[0] + 2 * b1 * b1 + 4 * b2 * b2 + 8 * e[7] * e[7]).saturating_sub(sq) as u64;
    (two, three, four_a, four_b)
}

/// Evaluates between-strip variance projection gains across rows (`[0]`) and
/// columns (`[1]`) for blocks with `8 <= w.min(h)` and `w.max(h) <= 128`.
pub(crate) fn luma_projection_scores<T: ReconSample>(
    backend: SimdBackend,
    block: &[T],
    stride: usize,
    (w, h): (usize, usize),
) -> Option<PartitionProjection> {
    if w.min(h) < 8 || w.max(h) > 128 || !w.is_power_of_two() || !h.is_power_of_two() {
        return None;
    }
    let row_step = if h > 64 { 2 } else { 1 };
    let mut row_sums = [0u64; 64];
    let mut col_sums = [0u64; 64];
    let (_, rows, cols) = super::encode_simd!(Some(backend), simd => {
        line_sums(simd, block, stride, (w, h, row_step), &mut row_sums, &mut col_sums)
    });
    let h_scores = axis_projection(&row_sums[..rows]);
    let v_scores = axis_projection(&col_sums[..cols]);
    Some(PartitionProjection {
        two_way: [h_scores.0, v_scores.0],
        three_way: [h_scores.1, v_scores.1],
        four_a: [h_scores.2, v_scores.2],
        four_b: [h_scores.3, v_scores.3],
    })
}

/// Widen each palette row into the reusable sample buffer.
pub(crate) fn luma_values<T: ReconSample>(
    backend: SimdBackend,
    block: &[T],
    stride: usize,
    (w, h): (usize, usize),
    out: &mut Vec<u16>,
) {
    out.clear();
    out.reserve(w * h);
    super::encode_simd!(Some(backend), simd => {
        let mut copy = {
            #[inline(always)]
            |width: usize| {
                for row in block.chunks(stride).take(h) {
                    let row = &row[..width];
                    if let Some(words) = T::u16_slice(row) {
                        out.extend_from_slice(words);
                    } else {
                        let (full, tail) = row.as_chunks::<16>();
                        for group in full {
                            out.extend_from_slice(T::lanes(simd, group).as_array());
                        }
                        if !tail.is_empty() {
                            let last = load_last16(simd, tail);
                            out.extend_from_slice(&last.as_array()[16 - tail.len()..]);
                        }
                    }
                }
            }
        };
        match w {
            4 if h.is_multiple_of(4) => {
                for row in block.chunks(4 * stride).take(h / 4) {
                    out.extend_from_slice(load4x4(simd, rows4x4(row, stride)).as_array());
                }
            }
            8 if h.is_multiple_of(2) => {
                for row in block.chunks(2 * stride).take(h / 2) {
                    out.extend_from_slice(load8x2(simd, row, stride).as_array());
                }
            }
            16 => copy(16),
            32 => copy(32),
            64 => copy(64),
            _ => copy(w),
        }
    });
}

/// Accumulates the lane-wise products of `a` and `b` into `acc`. Each lane of
/// `acc` receives two products, matching the lane dynamic range of
/// `pairwise_dot_product` while lowering to four `smlal`/`smlal2` instructions
/// on AArch64 NEON.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(crate) fn add_products<S: Simd>(acc: i32x8<S>, a: i16x16<S>, b: i16x16<S>) -> i32x8<S> {
    #[cfg(target_arch = "aarch64")]
    if let Some(t) = acc.simd.level().as_neon() {
        use core::arch::aarch64::{int16x8_t, int32x4_t, vget_low_s16, vmlal_high_s16, vmlal_s16};
        use fearless_simd::SimdInto as _;
        fearless_simd::kernel!(
            #[inline]
            fn smlal_pair(
                _t: Neon,
                acc: [int32x4_t; 2],
                a: [int16x8_t; 2],
                b: [int16x8_t; 2],
            ) -> [int32x4_t; 2] {
                let lo = vmlal_s16(acc[0], vget_low_s16(a[0]), vget_low_s16(b[0]));
                let hi = vmlal_high_s16(acc[1], a[0], b[0]);
                let lo = vmlal_s16(lo, vget_low_s16(a[1]), vget_low_s16(b[1]));
                let hi = vmlal_high_s16(hi, a[1], b[1]);
                [lo, hi]
            }
        );
        let ((acc0, acc1), (a0, a1), (b0, b1)) = (acc.split(), a.split(), b.split());
        let [lo, hi] = smlal_pair(
            t,
            [acc0.into(), acc1.into()],
            [a0.into(), a1.into()],
            [b0.into(), b1.into()],
        );
        let lo: i32x4<S> = lo.simd_into(acc.simd);
        let hi: i32x4<S> = hi.simd_into(acc.simd);
        return lo.combine(hi);
    }
    acc + a.pairwise_dot_product(b)
}

/// Accumulates the lane-wise products of eight `i16` lanes into four `i32` lanes.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(crate) fn add_products8<S: Simd>(acc: i32x4<S>, a: i16x8<S>, b: i16x8<S>) -> i32x4<S> {
    #[cfg(target_arch = "aarch64")]
    if let Some(t) = acc.simd.level().as_neon() {
        use core::arch::aarch64::{int16x8_t, int32x4_t, vget_low_s16, vmlal_high_s16, vmlal_s16};
        use fearless_simd::SimdInto as _;
        fearless_simd::kernel!(
            #[inline]
            fn smlal_one(_t: Neon, acc: int32x4_t, a: int16x8_t, b: int16x8_t) -> int32x4_t {
                let acc = vmlal_s16(acc, vget_low_s16(a), vget_low_s16(b));
                vmlal_high_s16(acc, a, b)
            }
        );
        return smlal_one(t, acc.into(), a.into(), b.into()).simd_into(acc.simd);
    }
    acc + a.pairwise_dot_product(b)
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(super) fn add_square_pairs<S: Simd>(acc: u32x8<S>, a: u16x16<S>, b: u16x16<S>) -> u32x8<S> {
    let d = (a - b).cast_signed();
    add_products(acc.cast_signed(), d, d).cast_unsigned()
}

#[inline]
pub(super) fn sum_pairs<S: Simd>(acc: u32x8<S>) -> u64 {
    let (a, b) = acc.widen();
    (a + b).reduce_sum()
}

/// Samples whose squares fit the `u32` lanes of one sum.
pub(super) const SSE_BATCH: usize = 32_768;

/// [`sse_row_scalar`] in 16 lanes.
pub(super) fn sse_row_simd<T: ReconSample>(a: &[T], b: &[T]) -> u64 {
    sse_rows(crate::simd_backend(), core::iter::once((a, b)))
}

pub(crate) fn sse_rows<'a, T: ReconSample>(
    backend: Option<SimdBackend>,
    rows: impl Iterator<Item = (&'a [T], &'a [T])>,
) -> u64 {
    super::encode_simd!(backend, simd => error_moments::<_, _, false>(simd, rows).1)
}

/// The rows of pairs of squared 10-bit differences whose sum fits a `u32`.
const MAX_PAIR_ROWS: usize = 2048;

/// The SSE of each block of `(width, height)` samples of two planes, in raster
/// order. `width` is even, or not less than that of `a`. The rows of `b` can be
/// longer than those of `a`.
pub(crate) fn sse_blocks<T: ReconSample>(
    backend: Option<SimdBackend>,
    a: PlaneSlice<'_, T>,
    b: PlaneSlice<'_, T>,
    block: (usize, usize),
) -> Vec<u64> {
    super::encode_simd!(backend, simd => block_errors(simd, a, b, block))
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn block_errors<S: Simd, T: ReconSample>(
    simd: S,
    a: PlaneSlice<'_, T>,
    b: PlaneSlice<'_, T>,
    (width, height): (usize, usize),
) -> Vec<u64> {
    let columns = a.width().div_ceil(width);
    let mut sums = vec![0; columns * a.height().div_ceil(height)];
    let mut line = vec![0; a.width().div_ceil(16) * 8];
    let add = {
        #[inline(always)]
        |out: &mut [u32; 8], [a, b]: [&[T; 16]; 2]| {
            let change = (T::lanes(simd, a) - T::lanes(simd, b)).cast_signed();
            let squares = change.pairwise_dot_product(change).cast_unsigned();
            (u32x8::load_array_ref(simd, out) + squares).store_array(out);
        }
    };
    for y in 0..a.height() {
        let [(groups_a, last_a), (groups_b, last_b)] =
            [a, b].map(|plane| plane.row(y)[..a.width()].as_chunks());
        let out = line.as_chunks_mut().0;
        for ((out, a), b) in out.iter_mut().zip(groups_a).zip(groups_b) {
            add(out, [a, b]);
        }
        if let (Some(out), false) = (out.last_mut(), last_a.is_empty()) {
            let last = [last_a, last_b].map(|last| {
                let mut group = [T::default(); 16];
                super::copy_short(&mut group[..last.len()], last);
                group
            });
            add(out, last.each_ref());
        }
        let next = y + 1;
        if next % height == 0 || next == a.height() || next % MAX_PAIR_ROWS == 0 {
            let blocks = line[..a.width().div_ceil(2)].chunks(width.div_ceil(2));
            for (sum, block) in sums[y / height * columns..].iter_mut().zip(blocks) {
                let (groups, last) = block.as_chunks();
                for group in groups {
                    *sum += sum_pairs(u32x8::load_array_ref(simd, group));
                }
                if !last.is_empty() {
                    let mut group = [0; 8];
                    super::copy_short(&mut group[..last.len()], last);
                    *sum += sum_pairs(u32x8::load_array(simd, group));
                }
            }
            line.fill(0);
        }
    }
    sums
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn error_moments<'a, S: Simd, T: ReconSample, const DC: bool>(
    simd: S,
    rows: impl Iterator<Item = (&'a [T], &'a [T])>,
) -> (i64, u64) {
    let mut total = u64x4::splat(simd, 0);
    let mut delta = fearless_simd::i64x4::splat(simd, 0);
    for (a, b) in rows {
        let len = a.len().min(b.len());
        for (a, b) in a[..len].chunks(SSE_BATCH).zip(b[..len].chunks(SSE_BATCH)) {
            let mut sq = u32x8::splat(simd, 0);
            let mut sum = i32x8::splat(simd, 0);
            row_packs(
                simd,
                a,
                b,
                #[inline(always)]
                |a, b| {
                    sq = add_square_pairs(sq, a, b);
                    if DC {
                        sum += (a - b).cast_signed().pairwise_widening_add();
                    }
                },
            );
            let (lo, hi) = sq.widen();
            total += lo + hi;
            if DC {
                let (lo, hi) = sum.widen();
                delta += lo + hi;
            }
        }
    }
    (delta.reduce_sum(), total.reduce_sum())
}

pub(crate) fn copy_moments<T: ReconSample>(
    backend: Option<SimdBackend>,
    a: &[T],
    b: &[T],
    stride: usize,
    (width, height): (usize, usize),
) -> (i64, u64) {
    super::encode_simd!(backend, simd => {
        if width * height <= SSE_BATCH && (width..=1 << 24).contains(&stride)
            && let Ok(dims) = BlockDims::new(width, height)
        {
            let mut sum = i32x8::splat(simd, 0);
            let mut sq = u32x8::splat(simd, 0);
            packs(simd, (a, stride), (b, stride), dims, #[inline(always)] |pairs| {
                for &[a, b] in pairs {
                    sum += (a - b).cast_signed().pairwise_widening_add();
                    sq = add_square_pairs(sq, a, b);
                }
            });
            (i64::from(sum.reduce_sum()), sum_pairs(sq))
        } else {
            let rows = (0..height).map(#[inline(always)] |y| {
                let at = y * stride;
                (&a[at..at + width], &b[at..at + width])
            });
            error_moments::<_, _, true>(simd, rows)
        }
    })
}

/// Each lane sums at most 2,048 differences capped at 16 before widening.
pub(crate) fn luma_contrast<T: ReconSample>(
    backend: Option<SimdBackend>,
    luma: &[T],
    width: usize,
) -> (u64, u64) {
    let least = (luma.len() / 256) as u64;
    let total = super::encode_simd!(backend,simd => {
        let mut total = u64x4::splat(simd, 0);
        let mut add = {
            #[inline(always)]
            |a: &[T], b: &[T]| {
                for (a, b) in a.chunks(SSE_BATCH).zip(b.chunks(SSE_BATCH)) {
                    let mut sums = u16x16::splat(simd, 0);
                    row_packs(simd, a, b, #[inline(always)] |a, b| {
                        let diff = abs_diff_u16(a, b);
                        let diff = if T::MAX_VALUE == 255 { diff } else { diff >> 2 };
                        sums += diff.min(16);
                    });
                    let (lo, hi) = sums.pairwise_widening_add().widen();
                    total += lo + hi;
                }
            }
        };
        for row in luma.chunks_exact(width) {
            add(&row[..width - 1], &row[1..]);
        }
        add(&luma[..luma.len() - width], &luma[width..]);
        total.reduce_sum()
    });
    (least + total, least)
}

/// The sum and the maximum of the absolute differences of two rows of one
/// length.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(crate) fn abs_diff_row<S: Simd, T: ReconSample>(simd: S, a: &[T], b: &[T]) -> (u32, u16) {
    let (mut sum, mut max) = (i32x8::splat(simd, 0), i16x16::splat(simd, 0));
    row_packs(
        simd,
        a,
        b,
        #[inline(always)]
        |a, b| {
            let diff = (a - b).cast_signed().abs();
            sum += diff.pairwise_widening_add();
            max = max.max(diff);
        },
    );
    (sum.reduce_sum() as u32, max.reduce_max() as u16)
}

#[cfg(test)]
pub(super) fn sse_scalar<T: ReconSample>(
    _: Option<SimdBackend>,
    (src, src_stride): (&[T], usize),
    (pred, pred_stride): (&[T], usize),
    dims: BlockDims,
) -> u64 {
    row_pairs(src, src_stride, pred, pred_stride, dims)
        .map(|(a, b)| sse_row_scalar(a, b))
        .sum()
}

pub(super) fn sse_simd<T: ReconSample>(
    backend: Option<SimdBackend>,
    (src, src_stride): (&[T], usize),
    (pred, pred_stride): (&[T], usize),
    dims: BlockDims,
) -> u64 {
    if dims.width() * dims.height() > SSE_BATCH {
        let height = dims.height() / 2;
        let half = |y: usize| {
            let (a, b) = (&src[y * src_stride..], &pred[y * pred_stride..]);
            sse_simd(
                backend,
                (a, src_stride),
                (b, pred_stride),
                BlockDims { height, ..dims },
            )
        };
        return half(0) + half(height);
    }
    super::encode_simd!(backend, simd => sse_block(simd, (src, src_stride), (pred, pred_stride), dims))
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(crate) fn sse_block<S: Simd, T: ReconSample>(
    simd: S,
    (src, src_stride): (&[T], usize),
    (pred, pred_stride): (&[T], usize),
    dims: BlockDims,
) -> u64 {
    debug_assert!(dims.width() * dims.height() <= SSE_BATCH);
    let mut sums = [u32x8::splat(simd, 0); 2];
    if cfg!(target_arch = "aarch64")
        && dims.width() >= 8
        && let (Some(src), Some(pred)) = (T::u8_slice(src), T::u8_slice(pred))
    {
        byte_packs(
            simd,
            (src, src_stride),
            (pred, pred_stride),
            dims,
            #[inline(always)]
            |pairs| {
                for (sum, &[a, b]) in sums.iter_mut().zip(pairs) {
                    let diff = a.max(b) - a.min(b);
                    let (lo, hi) = diff.widening_mul(diff);
                    *sum += lo.pairwise_widening_add() + hi.pairwise_widening_add();
                }
            },
        );
    } else {
        packs(
            simd,
            (src, src_stride),
            (pred, pred_stride),
            dims,
            #[inline(always)]
            |pairs| {
                for (sum, &[a, b]) in sums.iter_mut().zip(pairs) {
                    *sum = add_square_pairs(*sum, a, b);
                }
            },
        );
    }
    sum_pairs(sums[0] + sums[1])
}

#[cfg(test)]
pub(super) fn residual_sse_scalar<T: ReconSample>(
    _: Option<SimdBackend>,
    (src, src_stride): (&[T], usize),
    (pred, pred_stride): (&[T], usize),
    residual: &[i32],
    (dims, (width, height)): (BlockDims, (usize, usize)),
    max: u16,
) -> u64 {
    (0..height)
        .flat_map(|y| (0..width).map(move |x| (x, y)))
        .map(|(x, y)| {
            let change = i64::from(residual[y * dims.width() + x]);
            let sample = i64::from(pred[y * pred_stride + x].to_u16()) + change;
            let source = i64::from(src[y * src_stride + x].to_u16());
            source.abs_diff(sample.clamp(0, max.into())).pow(2)
        })
        .sum()
}

/// Adds squared differences of `a` and `b` plus the residual `lo` and `hi` into
/// `acc`. A sum that saturates `i16` is past `max` too.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn add_changed_square_pairs<S: Simd>(
    simd: S,
    acc: u32x8<S>,
    (a, b): (u16x16<S>, u16x16<S>),
    [lo, hi]: [i32x8<S>; 2],
    max: i16x16<S>,
) -> u32x8<S> {
    let sum = b.cast_signed().saturating_add(lo.saturating_narrow(hi));
    let sample = sum.max(i16x16::splat(simd, 0)).min(max);
    add_square_pairs(acc, a, sample.cast_unsigned())
}

/// [`residual_sse_scalar`] in 16 lanes.
pub(super) fn residual_sse_simd<T: ReconSample>(
    backend: Option<SimdBackend>,
    (src, src_stride): (&[T], usize),
    (pred, pred_stride): (&[T], usize),
    residual: &[i32],
    (dims, (width, height)): (BlockDims, (usize, usize)),
    max: u16,
) -> u64 {
    assert!(width * height <= SSE_BATCH, "block of too many samples");
    super::encode_simd!(backend, simd => {
        let max = i16x16::splat(simd, max as i16);
        let mut acc = u32x8::splat(simd, 0);
        if (width, height) == (dims.width(), dims.height()) {
            let mut groups = residual[..width * height].as_chunks::<8>().0.iter();
            packs(simd, (src, src_stride), (pred, pred_stride), dims, #[inline(always)] |pairs| {
                for &[a, b] in pairs {
                    if let (Some(lo), Some(hi)) = (groups.next(), groups.next()) {
                        let residual = [lo, hi].map(|group| i32x8::load_array_ref(simd, group));
                        acc = add_changed_square_pairs(simd, acc, (a, b), residual, max);
                    }
                }
            });
        } else {
            for y in 0..height {
                let mut residual = &residual[y * dims.width()..][..width];
                let (a, b) = (&src[y * src_stride..][..width], &pred[y * pred_stride..][..width]);
                row_packs(simd, a, b, #[inline(always)] |a, b| {
                    let (group, rest) = residual.split_at(residual.len().min(16));
                    let lo = &group[..group.len().saturating_sub(8)];
                    let group = [lo, group].map(|group| load_last_i32x8(simd, group));
                    acc = add_changed_square_pairs(simd, acc, (a, b), group, max);
                    residual = rest;
                });
            }
        }
        sum_pairs(acc)
    })
}

/// [`sad_scalar`] in 16 lanes.
pub(super) fn sad_simd<T: ReconSample>(
    src: &[T],
    src_stride: usize,
    pred: &[T],
    pred_stride: usize,
    dims: BlockDims,
) -> u32 {
    let backend = if super::STATIC_BASELINE {
        None
    } else {
        crate::simd_backend()
    };
    sad_with(backend, (src, src_stride), (pred, pred_stride), dims)
}

pub(crate) fn sad_with<T: ReconSample>(
    backend: Option<SimdBackend>,
    (src, src_stride): (&[T], usize),
    (pred, pred_stride): (&[T], usize),
    dims: BlockDims,
) -> u32 {
    super::encode_simd!(backend, simd => sad_kernel(simd, src, src_stride, pred, pred_stride, dims))
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn sad_kernel<S: Simd, T: ReconSample>(
    simd: S,
    src: &[T],
    src_stride: usize,
    pred: &[T],
    pred_stride: usize,
    dims: BlockDims,
) -> u32 {
    if dims.width() >= 8
        && let (Some(src), Some(pred)) = (T::u8_slice(src), T::u8_slice(pred))
    {
        let mut acc = u32x8::splat(simd, 0);
        byte_packs(
            simd,
            (src, src_stride),
            (pred, pred_stride),
            dims,
            #[inline(always)]
            |pairs| acc += byte_sad(simd, pairs),
        );
        return acc.reduce_sum();
    }
    let mut sums = [u32x8::splat(simd, 0); 2];
    packs(
        simd,
        (src, src_stride),
        (pred, pred_stride),
        dims,
        #[inline(always)]
        |pairs| {
            for (sum, &[a, b]) in sums.iter_mut().zip(pairs) {
                *sum += sample_sad(a, b);
            }
        },
    );
    (sums[0] + sums[1]).reduce_sum()
}

/// The SAD of `src` against each block of `pred` starting at `pred[k]` for
/// `k` in `0..out.len()`, one sample apart horizontally.
#[cfg(test)]
pub(super) fn sad_row_scalar<T: ReconSample>(
    src: &[T],
    src_stride: usize,
    pred: &[T],
    pred_stride: usize,
    dims: BlockDims,
    out: &mut [u32],
) {
    for (k, out) in out.iter_mut().enumerate() {
        *out = sad_scalar(src, src_stride, &pred[k..], pred_stride, dims);
    }
}

/// SADs at consecutive horizontal offsets, with at most 10 bits per sample.
#[inline]
pub(super) fn sad_row_simd<T: ReconSample>(
    src: &[T],
    src_stride: usize,
    pred: &[T],
    pred_stride: usize,
    dims: BlockDims,
    out: &mut [u32],
) {
    sad_row_with(
        crate::simd_backend(),
        (src, src_stride),
        (pred, pred_stride),
        dims,
        out,
    );
}

#[expect(clippy::inline_always, reason = "inline the SAD row dispatch")]
#[inline(always)]
pub(crate) fn sad_row_with<T: ReconSample>(
    backend: Option<SimdBackend>,
    (src, src_stride): (&[T], usize),
    (pred, pred_stride): (&[T], usize),
    dims: BlockDims,
    out: &mut [u32],
) {
    if out.is_empty() {
        return;
    }
    if let (Some(src), Some(pred)) = (T::u8_slice(src), T::u8_slice(pred))
        && super::motion::sad_offsets(backend, (src, src_stride), (pred, pred_stride), dims, out)
    {
        return;
    }
    if dims == BlockDims::SQUARE_8 {
        return super::motion::sad8x8_row(backend, (src, src_stride), (pred, pred_stride), out);
    }
    if dims.width() == 4
        && out.len() >= 16
        && let (Some(src), Some(pred)) = (T::u16_slice(src), T::u16_slice(pred))
    {
        #[cfg(target_arch = "x86_64")]
        if let Some(simd) = sad_words_token(backend, src_stride, pred_stride, out.len()) {
            return sad_row_words16(
                simd,
                (src, src_stride),
                (pred, pred_stride),
                dims.height(),
                out,
            );
        }
        if splot_recon::encode_v4::distortion::sad_row_candidates_v4(
            backend,
            src,
            src_stride,
            pred,
            pred_stride,
            dims.height(),
            out,
        ) {
            return;
        }
    }
    super::encode_simd!(backend, simd => {
        if four_offsets::<T>(dims, out.len()) {
            sad_row_four(simd, (src, src_stride), (pred, pred_stride), dims.height(), out);
        } else if word_offsets::<T>(dims, out.len()) {
            sad_row_offsets(simd, (src, src_stride), (pred, pred_stride), dims, out);
        } else if prefer_candidate_lanes::<T>(dims, out.len())
            && candidate_lanes_fit(pred, pred_stride, dims, out.len())
        {
            sad_row_candidates(simd, src, src_stride, pred, pred_stride, dims, out);
        } else {
            sad_row_by_block(simd, src, src_stride, pred, pred_stride, dims, out);
        }
    });
}

#[cfg(target_arch = "x86_64")]
const SAD_WORD_ROWS: usize = u16::MAX as usize / (2 * 1023);

#[cfg(target_arch = "x86_64")]
#[inline]
fn sad_words_token(
    backend: Option<SimdBackend>,
    ss: usize,
    ps: usize,
    count: usize,
) -> Option<fearless_simd::Avx512> {
    let token = backend?.avx512_token()?;
    if (4..=1 << 24).contains(&ss) && (count + 3..=1 << 24).contains(&ps) {
        Some(token)
    } else {
        None
    }
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn sad_word_pairs<S: Simd>(simd: S, s: &[u16; 4], p: &[u16; 19]) -> fearless_simd::u16x32<S> {
    use fearless_simd::{u16x32, u32x16};
    let overlapping = u16x16::from_slice(simd, &p[..16])
        .combine(u16x16::from_slice(simd, &p[3..]))
        .to_array();
    let diff = {
        #[inline(always)]
        |k: usize| {
            let bits = u32::from(s[k]) | (u32::from(s[k + 1]) << 16);
            let source = u32x16::splat(simd, bits).bitcast::<u16x32<_>>();
            let lanes = splot_core::simd::lanes_from_fn(
                #[inline(always)]
                |lane| {
                    let pos = k + ((lane + 1) >> 1);
                    overlapping[if pos < 16 { pos } else { pos + (16 - 3) }]
                },
            );
            let candidates = u16x32::load_array_ref(simd, &lanes);
            (source - candidates).cast_signed().unsigned_abs()
        }
    };
    diff(0) + diff(2)
}

#[cfg(target_arch = "x86_64")]
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn sad_word_groups<S: Simd, const WINDOW: usize, const GROUPS: usize>(
    simd: S,
    (src, ss): (&[u16], usize),
    (pred, ps): (&[u16], usize),
    height: usize,
    out: &mut [u32],
    offsets: [usize; GROUPS],
) {
    let mut sums = [fearless_simd::u16x32::splat(simd, 0); GROUPS];
    row_groups::<_, 2>(
        (src, ss),
        (pred, ps),
        (4, height, WINDOW - 4),
        #[inline(always)]
        |a, b| {
            for row in 0..2 {
                let s = &a[row * ss..].as_chunks::<4>().0[0];
                let p = &b[row * ps..].as_chunks::<WINDOW>().0[0];
                for (sum, offset) in sums.iter_mut().zip(offsets) {
                    *sum += sad_word_pairs(simd, s, &p[offset..].as_chunks::<19>().0[0]);
                }
            }
        },
    );
    for (sum, offset) in sums.into_iter().zip(offsets) {
        simd.pairwise_widening_add_u16x32(sum)
            .store_slice(&mut out[offset..offset + 16]);
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn sad_row_words16<S: Simd>(
    simd: S,
    src: (&[u16], usize),
    (pred, ps): (&[u16], usize),
    height: usize,
    out: &mut [u32],
) {
    if height > SAD_WORD_ROWS {
        return sad_tall_words(simd, src, (pred, ps), height, out);
    }
    simd.vectorize(
        #[inline(always)]
        move || {
            let count = out.len();
            if count == 65 {
                sad_word_groups::<_, 68, 5>(simd, src, (pred, ps), height, out, [0, 1, 17, 33, 49]);
                return;
            }
            for col in (0..count).step_by(16) {
                let col = col.min(count - 16);
                sad_word_groups::<_, 19, 1>(
                    simd,
                    src,
                    (&pred[col..], ps),
                    height,
                    &mut out[col..col + 16],
                    [0],
                );
            }
        },
    );
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn sad_tall_words<S: Simd>(
    simd: S,
    src: (&[u16], usize),
    (pred, ps): (&[u16], usize),
    height: usize,
    out: &mut [u32],
) {
    simd.vectorize(
        #[inline(always)]
        || {
            use fearless_simd::u32x16;
            let (src, ss) = src;
            for col in (0..out.len()).step_by(16) {
                let col = col.min(out.len() - 16);
                let part = {
                    #[inline(always)]
                    |start: usize| {
                        let mut chunk = [0; 16];
                        sad_word_groups::<_, 19, 1>(
                            simd,
                            (&src[start * ss..], ss),
                            (&pred[start * ps + col..], ps),
                            SAD_WORD_ROWS,
                            &mut chunk,
                            [0],
                        );
                        u32x16::load_array_ref(simd, &chunk)
                    }
                };
                let mut total = part(0);
                for start in (SAD_WORD_ROWS..height).step_by(SAD_WORD_ROWS) {
                    total += part(start);
                }
                total.store_slice(&mut out[col..col + 16]);
            }
        },
    );
}

const SAD_ROW_LANES: usize = 8;

/// Block sides are powers of two. Each lane adds at most 64 differences of 1023.
#[inline]
fn four_offsets<T: ReconSample>(dims: BlockDims, count: usize) -> bool {
    cfg!(target_arch = "aarch64")
        && T::MAX_VALUE > 255
        && dims.width() == 4
        && dims.height() <= 64
        && count >= 16
}

#[inline(never)]
fn sad_row_four<S: Simd, T: ReconSample>(
    simd: S,
    (src, ss): (&[T], usize),
    (pred, ps): (&[T], usize),
    height: usize,
    out: &mut [u32],
) {
    splot_core::in_scope!(simd, {
        let src = window(src, ss, height, 4);
        for col in (0..out.len()).step_by(16) {
            let first = col.min(out.len() - 16);
            let block = window(&pred[first..], ps, height, 19);
            let mut sums = [u16x8::splat(simd, 0); SAD_ROW_LANES];
            for y in 0..height {
                let s = src[y * ss..].as_chunks::<4>().0[0];
                let a = load8(simd, [s, s].as_flattened());
                let row = &block[y * ps..][..19];
                for (i, group) in sums.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    for (j, sum) in group.iter_mut().enumerate() {
                        let b = load8(simd, &row[8 * i + j..]);
                        *sum += a.max(b) - a.min(b);
                    }
                }
            }
            let dst = out[first..first + 16].as_chunks_mut::<8>().0;
            for (group, slot) in sums.as_chunks::<4>().0.iter().zip(dst) {
                let [a, b, c, d] = group.map(u16x8::pairwise_widening_add);
                let pair = |x: u32x4<S>, y| {
                    let (lo, hi) = x.deinterleave(y);
                    lo + hi
                };
                let (lo, hi) = pair(a, b).deinterleave(pair(c, d));
                lo.combine(hi).store_array(slot);
            }
        }
    });
}

#[inline]
fn word_offsets<T: ReconSample>(dims: BlockDims, count: usize) -> bool {
    cfg!(target_arch = "aarch64")
        && T::MAX_VALUE > 255
        && count >= SAD_ROW_LANES
        && dims.width() >= 8
        && dims.width() * dims.height() <= 512
}

#[inline]
fn sad_row_offsets<S: Simd, T: ReconSample>(
    simd: S,
    (src, ss): (&[T], usize),
    (pred, ps): (&[T], usize),
    dims: BlockDims,
    out: &mut [u32],
) {
    splot_core::in_scope!(simd, {
        let (width, height) = (dims.width(), dims.height());
        let src = window(src, ss, height, width);
        for col in (0..out.len()).step_by(SAD_ROW_LANES) {
            let first = col.min(out.len() - SAD_ROW_LANES);
            let columns = width + SAD_ROW_LANES - 1;
            let block = window(&pred[first..], ps, height, columns);
            let mut sums = [u16x8::splat(simd, 0); SAD_ROW_LANES];
            for y in 0..height {
                let row = &block[y * ps..][..columns];
                for (group, chunk) in src[y * ss..][..width].as_chunks::<8>().0.iter().enumerate() {
                    let a = load8(simd, chunk);
                    let offsets = &row[group * 8..][..8 + SAD_ROW_LANES - 1];
                    for (offset, sum) in sums.iter_mut().enumerate() {
                        let b = load8(simd, &offsets[offset..]);
                        *sum += a.max(b) - a.min(b);
                    }
                }
            }
            out[first..first + SAD_ROW_LANES]
                .copy_from_slice(&sums.map(|v| v.pairwise_widening_add().reduce_sum()));
        }
    });
}

#[inline]
fn prefer_candidate_lanes<T: ReconSample>(dims: BlockDims, candidates: usize) -> bool {
    (dims.width() == 4 && candidates >= 5)
        || (dims.width() == 8 && const { T::MAX_VALUE > 255 } && candidates >= 8)
}

/// Whether `pred` holds every column read by [`sad_row_candidates`].
#[inline]
fn candidate_lanes_fit<T>(
    pred: &[T],
    pred_stride: usize,
    dims: BlockDims,
    candidates: usize,
) -> bool {
    if candidates == 0 {
        return true;
    }
    let columns = dims.width() - 1 + candidates.max(SAD_ROW_LANES);
    dims.width() <= 128 && pred.len() >= (dims.height() - 1) * pred_stride + columns
}

#[cfg(test)]
pub(super) fn register_sad_row<T: ReconSample>(
    case: &super::timings::registration::Workload<impl FnOnce() -> u64>,
    (src, stride): (&[T], usize),
    (pred, pred_stride): (&[T], usize),
    dims: BlockDims,
    count: usize,
    initial: impl Fn() -> Vec<u32>,
) {
    use super::timings::registration::Implementation;
    use super::{EncoderKernels as _, ScalarKernels};
    use std::hint::black_box;

    const FOUR: (&str, &str) = ("word-offsets", "encoder-sad-row-four-offsets");
    const WORDS: (&str, &str) = ("word-offsets", "encoder-sad-row-word-offsets");
    const LANES: (&str, &str) = ("candidates", "encoder-sad-row-candidates");
    const BLOCKS: (&str, &str) = ("by-block", "encoder-sad-row-by-block");
    let backend = crate::simd_backend();
    let admitted = candidate_lanes_fit(pred, pred_stride, dims, count);
    let scalar = |dst: &mut Vec<u32>| {
        ScalarKernels.sad_row(src, stride, pred, pred_stride, dims, &mut dst[..count]);
    };
    let offsets = T::u8_slice(src)
        .zip(T::u8_slice(pred))
        .is_some_and(|(src, pred)| {
            let mut out = vec![0; count];
            super::motion::sad_offsets(backend, (src, stride), (pred, pred_stride), dims, &mut out)
        });
    let implementation = if offsets || dims == BlockDims::SQUARE_8 {
        Implementation::offset_row(offsets, count)
    } else if four_offsets::<T>(dims, count) {
        FOUR.1.into()
    } else if word_offsets::<T>(dims, count) {
        WORDS.1.into()
    } else {
        let id = if admitted && prefer_candidate_lanes::<T>(dims, count) {
            LANES.1
        } else {
            BLOCKS.1
        };
        let words = dims.width() == 4 && count >= 16 && T::u16_slice(src).is_some();
        #[cfg(target_arch = "x86_64")]
        let wide = words && sad_words_token(backend, stride, pred_stride, count).is_some();
        #[cfg(not(target_arch = "x86_64"))]
        let wide = false;
        if wide {
            Implementation::wide_generic(id)
        } else {
            Implementation::with_v4(id, words && stride >= 4 && pred_stride >= count + 3)
        }
    };
    case.entry(implementation, &initial, scalar, |dst| {
        sad_row_with(
            backend,
            (black_box(src), stride),
            (black_box(pred), pred_stride),
            dims,
            &mut dst[..count],
        );
    });
    if admitted {
        super::encode_simd!(backend, token => {
            if four_offsets::<T>(dims, count) {
                case.bound(FOUR, &initial, |dst| sad_row_four(token, (black_box(src), stride), (black_box(pred), pred_stride), dims.height(), &mut dst[..count]), scalar);
            } else if word_offsets::<T>(dims, count) {
                case.bound(WORDS, &initial, |dst| sad_row_offsets(token, (black_box(src), stride), (black_box(pred), pred_stride), dims, &mut dst[..count]), scalar);
            }
            case.bound(LANES, &initial, |dst| sad_row_candidates(token, black_box(src), stride, black_box(pred), pred_stride, dims, &mut dst[..count]), scalar);
            case.bound(BLOCKS, &initial, |dst| sad_row_by_block(token, black_box(src), stride, black_box(pred), pred_stride, dims, &mut dst[..count]), scalar);
        });
    }
}

#[inline]
fn sad_row_by_block<S: Simd, T: ReconSample>(
    simd: S,
    src: &[T],
    src_stride: usize,
    pred: &[T],
    pred_stride: usize,
    dims: BlockDims,
    out: &mut [u32],
) {
    splot_core::in_scope!(simd, {
        for (k, out) in out.iter_mut().enumerate() {
            *out = sad_kernel(simd, src, src_stride, &pred[k..], pred_stride, dims);
        }
    });
}

#[inline]
fn sad_row_group16<S: Simd, T: ReconSample>(
    simd: S,
    (src, ss): (&[T], usize),
    (pred, ps): (&[T], usize),
    (width, height): (usize, usize),
    out: &mut [u32],
) {
    splot_core::in_scope!(simd, {
        let load = {
            #[inline(always)]
            |row: &[T]| T::lanes(simd, &row.as_chunks::<16>().0[0])
        };
        if width == 4 && height <= 32 {
            let (mut even, mut odd) = (u16x16::splat(simd, 0), u16x16::splat(simd, 0));
            row_groups::<_, 1>(
                (src, ss),
                (pred, ps),
                (4, height, 15),
                #[inline(always)]
                |sr, pr| {
                    let src4 = &sr.as_chunks::<4>().0[0];
                    even += abs_diff_u16(load(pr), u16x16::splat(simd, src4[0].to_u16()));
                    odd += abs_diff_u16(load(&pr[1..]), u16x16::splat(simd, src4[1].to_u16()));
                    even += abs_diff_u16(load(&pr[2..]), u16x16::splat(simd, src4[2].to_u16()));
                    odd += abs_diff_u16(load(&pr[3..]), u16x16::splat(simd, src4[3].to_u16()));
                },
            );
            let ((l0, h0), (l1, h1)) = (even.widen(), odd.widen());
            (l0 + l1).store_slice(&mut out[..8]);
            (h0 + h1).store_slice(&mut out[8..16]);
            return;
        }
        let (mut lo, mut hi) = (u32x8::splat(simd, 0), u32x8::splat(simd, 0));
        let batch = 128 >> width.trailing_zeros();
        let mut row = 0;
        while row < height {
            let rows = batch.min(height - row);
            let (mut even, mut odd) = (u16x16::splat(simd, 0), u16x16::splat(simd, 0));
            row_groups::<_, 1>(
                (&src[row * ss..], ss),
                (&pred[row * ps..], ps),
                (width, rows, 15),
                #[inline(always)]
                |sr, pr| {
                    for (cx, src4) in sr.as_chunks::<4>().0.iter().enumerate() {
                        let win = &pr[4 * cx..][..19];
                        even += abs_diff_u16(load(win), u16x16::splat(simd, src4[0].to_u16()));
                        odd += abs_diff_u16(load(&win[1..]), u16x16::splat(simd, src4[1].to_u16()));
                        even +=
                            abs_diff_u16(load(&win[2..]), u16x16::splat(simd, src4[2].to_u16()));
                        odd += abs_diff_u16(load(&win[3..]), u16x16::splat(simd, src4[3].to_u16()));
                    }
                },
            );
            let ((l0, h0), (l1, h1)) = (even.widen(), odd.widen());
            lo += l0 + l1;
            hi += h0 + h1;
            row += rows;
        }
        lo.store_slice(&mut out[..8]);
        hi.store_slice(&mut out[8..16]);
    });
}

#[inline]
fn sad_row_group8<S: Simd, T: ReconSample>(
    simd: S,
    (src, ss): (&[T], usize),
    (pred, ps): (&[T], usize),
    (width, height): (usize, usize),
) -> u32x8<S> {
    splot_core::in_scope!(simd, {
        let mut total = u32x8::splat(simd, 0);
        let batch = 128 >> width.trailing_zeros();
        let mut row = 0;
        while row < height {
            let rows = batch.min(height - row);
            let (mut even, mut odd) = (u16x16::splat(simd, 0), u16x16::splat(simd, 0));
            row_groups::<_, 1>(
                (&src[row * ss..], ss),
                (&pred[row * ps..], ps),
                (width, rows, 7),
                #[inline(always)]
                |sr, pr| {
                    for (cx, src4) in sr.as_chunks::<4>().0.iter().enumerate() {
                        let win = &pr[4 * cx..][..11];
                        let s02 = u16x8::splat(simd, src4[0].to_u16())
                            .combine(u16x8::splat(simd, src4[2].to_u16()));
                        let s13 = u16x8::splat(simd, src4[1].to_u16())
                            .combine(u16x8::splat(simd, src4[3].to_u16()));
                        even += abs_diff_u16(load8(simd, win).combine(load8(simd, &win[2..])), s02);
                        odd += abs_diff_u16(
                            load8(simd, &win[1..]).combine(load8(simd, &win[3..])),
                            s13,
                        );
                    }
                },
            );
            let ((l0, h0), (l1, h1)) = (even.widen(), odd.widen());
            total += l0 + h0 + l1 + h1;
            row += rows;
        }
        total
    })
}

#[inline]
fn sad_row_candidates<S: Simd, T: ReconSample>(
    simd: S,
    src: &[T],
    src_stride: usize,
    pred: &[T],
    pred_stride: usize,
    dims: BlockDims,
    out: &mut [u32],
) {
    let (src, shape, count) = ((src, src_stride), (dims.width(), dims.height()), out.len());
    if count == 0 {
        return;
    }
    if count >= 16 {
        let mut col = 0;
        while col < count {
            let start = if col + 16 <= count { col } else { count - 16 };
            sad_row_group16(
                simd,
                src,
                (&pred[start..], pred_stride),
                shape,
                &mut out[start..start + 16],
            );
            col += 16;
        }
    } else if pred
        .len()
        .saturating_sub((dims.height() - 1).saturating_mul(pred_stride))
        >= dims.width() + 15
    {
        let mut buf = [0u32; 16];
        sad_row_group16(simd, src, (pred, pred_stride), shape, &mut buf);
        out.copy_from_slice(&buf[..count]);
    } else if count >= 8 {
        if let Some(head) = out.first_chunk_mut::<8>() {
            sad_row_group8(simd, src, (pred, pred_stride), shape).store_array(head);
        }
        if count > 8
            && let Some(tail) = out.last_chunk_mut::<8>()
        {
            sad_row_group8(simd, src, (&pred[count - 8..], pred_stride), shape).store_array(tail);
        }
    } else {
        let acc = sad_row_group8(simd, src, (pred, pred_stride), shape);
        out.copy_from_slice(&acc.as_slice()[..count]);
    }
}

#[cfg(test)]
pub(super) fn residual_scalar<T: ReconSample>(
    _: Option<SimdBackend>,
    (src, src_stride): (&[T], usize),
    (pred, pred_stride): (&[T], usize),
    dims: BlockDims,
    out: &mut [i32],
) {
    let rows = row_pairs(src, src_stride, pred, pred_stride, dims);
    for (out, (a, b)) in out.chunks_exact_mut(dims.width()).zip(rows) {
        for (slot, (a, b)) in out.iter_mut().zip(a.iter().zip(b)) {
            *slot = i32::from(a.to_u16()) - i32::from(b.to_u16());
        }
    }
}

pub(super) fn residual_simd<T: ReconSample>(
    backend: Option<SimdBackend>,
    src: (&[T], usize),
    pred: (&[T], usize),
    dims: BlockDims,
    out: &mut [i32],
) {
    if dims.width() <= 8 {
        return fearless_simd::dispatch!(fearless_simd::Level::baseline(), simd => {
            residual_kernel(simd, src, pred, dims, out);
        });
    }
    super::encode_simd!(backend, simd => residual_kernel(simd, src, pred, dims, out));
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn residual_kernel<S: Simd, T: ReconSample>(
    simd: S,
    src: (&[T], usize),
    pred: (&[T], usize),
    dims: BlockDims,
    out: &mut [i32],
) {
    let out = &mut out[..dims.width() * dims.height()];
    let mut out = out.as_chunks_mut::<16>().0.iter_mut();
    packs(
        simd,
        src,
        pred,
        dims,
        #[inline(always)]
        |pairs| {
            for &[a, b] in pairs {
                let (lo, hi) = (a - b).cast_signed().widen();
                if let Some(out) = out.next() {
                    lo.combine(hi).store_array(out);
                }
            }
        },
    );
}

/// Tile side of the unnormalized Hadamard transform, also the scale for SAD costs.
pub(crate) const fn satd_tile(w: usize, h: usize) -> u64 {
    if w >= 8 && h >= 8 { 8 } else { 4 }
}

#[cfg(test)]
pub(super) fn satd_scalar<T: ReconSample>(
    src: &[T],
    src_stride: usize,
    pred: &[T],
    pred_stride: usize,
    dims: BlockDims,
) -> u64 {
    let tile = satd_tile(dims.width(), dims.height()) as usize;
    let mut residual = vec![0; dims.width() * dims.height()];
    residual_scalar(
        None,
        (src, src_stride),
        (pred, pred_stride),
        dims,
        &mut residual,
    );
    let mut total = 0;
    for band in residual.chunks_exact(tile * dims.width()) {
        for x in (0..dims.width()).step_by(tile) {
            let rows = band.chunks_exact(dims.width());
            let mut d: Vec<i32> = rows.flat_map(|row| &row[x..x + tile]).copied().collect();
            for row in d.chunks_exact_mut(tile) {
                hadamard_scalar(row, 1);
            }
            for column in 0..tile {
                hadamard_scalar(&mut d[column..], tile);
            }
            total += d.iter().map(|c| u64::from(c.unsigned_abs())).sum::<u64>();
        }
    }
    total
}

/// The in-place unnormalized Walsh-Hadamard butterfly over the samples of `v`
/// at `0, step, 2 * step, ...` (`v.len() / step` of them, a power of two).
#[cfg(test)]
fn hadamard_scalar(v: &mut [i32], step: usize) {
    let n = v.len().div_ceil(step);
    let mut half = 1;
    while half < n {
        for base in (0..n).step_by(2 * half) {
            for k in base..base + half {
                let (a, b) = (v[k * step], v[(k + half) * step]);
                v[k * step] = a + b;
                v[(k + half) * step] = a - b;
            }
        }
        half *= 2;
    }
}

pub(super) fn satd_simd<T: ReconSample>(
    src: &[T],
    src_stride: usize,
    pred: &[T],
    pred_stride: usize,
    dims: BlockDims,
) -> u64 {
    let backend = if super::STATIC_BASELINE && T::MAX_VALUE == 255 {
        None
    } else {
        crate::simd_backend()
    };
    satd_with(backend, (src, src_stride), (pred, pred_stride), dims)
}

#[inline]
pub(crate) fn satd_with<T: ReconSample>(
    backend: Option<SimdBackend>,
    src: (&[T], usize),
    pred: (&[T], usize),
    dims: BlockDims,
) -> u64 {
    let (src_stride, pred_stride) = (src.1, pred.1);
    if dims == BlockDims::SQUARE_8 {
        return super::encode_simd!(backend, simd => satd8x8_with(simd,src,pred));
    }
    let size = (dims.width(), dims.height());
    if satd_tile(dims.width(), dims.height()) == 4 {
        return super::encode_simd!(backend, simd => satd4x4_tiles(simd, src, pred, size));
    }
    if let Some(sum) = splot_recon::encode_v4::distortion::satd_8x8_block_v4(
        backend,
        src.0,
        src_stride,
        pred.0,
        pred_stride,
        size.0,
        size.1,
    ) {
        return sum;
    }
    super::encode_simd!(backend, simd => satd8x8_pairs(simd, src, pred, size))
}

/// The 4x4 Hadamard transform of a tile is the 16-point transform of its
/// samples in raster order.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn satd4x4_tiles<S: Simd, T: ReconSample>(
    simd: S,
    (src, sa): (&[T], usize),
    (pred, sb): (&[T], usize),
    (width, height): (usize, usize),
) -> u64 {
    let mut acc = i32x4::splat(simd, 0);
    row_groups::<_, 4>(
        (src, sa),
        (pred, sb),
        (width, height, 0),
        #[inline(always)]
        |src, pred| {
            for x in (0..width).step_by(4) {
                let a = load4x4(simd, rows4x4(window(&src[x..], sa, 4, 4), sa));
                let b = load4x4(simd, rows4x4(window(&pred[x..], sb, 4, 4), sb));
                let (lo, hi) = (a - b).cast_signed().split();
                acc +=
                    hadamard_pair::<S, _, 16>(lo, hi, SimdBase::interleave).pairwise_widening_add();
            }
        },
    );
    2 * acc.reduce_sum() as u64
}

/// SATD in 8x8 tiles of a block that has two or more. Each 128-bit half holds
/// one tile: neighbours in a row, or in the column of an 8-wide block.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn satd8x8_pairs<S: Simd, T: ReconSample>(
    simd: S,
    (src, sa): (&[T], usize),
    (pred, sb): (&[T], usize),
    (width, height): (usize, usize),
) -> u64 {
    let mut acc = i32x8::splat(simd, 0);
    let mut add = {
        #[inline(always)]
        |a: &[T], b: &[T], load: fn(S, &[T], usize) -> u16x16<S>| {
            let mut rows = [i16x16::splat(simd, 0); 8];
            for (y, row) in rows.iter_mut().enumerate() {
                *row = (load(simd, &a[y * sa..], sa) - load(simd, &b[y * sb..], sb)).cast_signed();
            }
            hadamard_columns(&mut rows);
            for &[lo, hi] in rows.as_chunks::<2>().0 {
                let pairs = hadamard_pair::<S, _, 8>(lo, hi, |a, b| {
                    splot_core::in_scope!(simd, {
                        let ((a0, a1), (b0, b1)) = (a.split(), b.split());
                        let (lo0, hi0) = a0.interleave(b0);
                        let (lo1, hi1) = a1.interleave(b1);
                        (lo0.combine(lo1), hi0.combine(hi1))
                    })
                });
                acc += pairs.pairwise_widening_add();
            }
        }
    };
    if width == 8 {
        row_groups::<_, 16>(
            (src, sa),
            (pred, sb),
            (8, height, 0),
            #[inline(always)]
            |a, b| {
                add(
                    a,
                    b,
                    #[inline(always)]
                    |simd, row, stride| load8x2(simd, row, 8 * stride),
                );
            },
        );
    } else {
        row_groups::<_, 8>(
            (src, sa),
            (pred, sb),
            (width, height, 0),
            #[inline(always)]
            |a, b| {
                for x in (0..width).step_by(16) {
                    let (a, b) = (window(&a[x..], sa, 8, 16), window(&b[x..], sb, 8, 16));
                    add(
                        a,
                        b,
                        #[inline(always)]
                        |simd, row, _| T::lanes(simd, &row.as_chunks().0[0]),
                    );
                }
            },
        );
    }
    2 * acc.reduce_sum() as u64
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(crate) fn satd8x8_with<S: Simd, T: ReconSample>(
    simd: S,
    (src, sa): (&[T], usize),
    (pred, sb): (&[T], usize),
) -> u64 {
    let (src, pred) = (window(src, sa, 8, 8), window(pred, sb, 8, 8));
    let mut rows: [i16x8<_>; 8] = splot_core::simd::lanes_from_fn(
        #[inline(always)]
        |i| (load8(simd, &src[i * sa..]) - load8(simd, &pred[i * sb..])).cast_signed(),
    );
    hadamard_columns(&mut rows);
    satd_from_columns(simd, rows) as u64
}

/// DC, vertical and horizontal over strided 4×4 or 8×8 tiles. Both axes of a
/// 4×4 tile repeat, scaling SAD and the unnormalised Hadamard cost by four.
/// Samples are at most 10 bits, so each 8×8 sum is at most 65,472.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn intra_tile<S: Simd, T: ReconSample, const N: usize>(
    simd: S,
    (src, stride): (&[T], usize),
    above: &[T; N],
    left: &[T; N],
    dc: Option<u16>,
) -> [u32; 3] {
    let load = |s: &[T]| {
        if N == 8 {
            load8(simd, s)
        } else {
            u16x8::load_array(simd, core::array::from_fn(|i| s[i % N].to_u16()))
        }
    };
    let top = load(above);
    let side = load(left);
    let dc = dc.unwrap_or_else(|| {
        let pairs = (top + side).cast_signed().pairwise_widening_add();
        (pairs.reduce_sum() as u16 + 8) >> 4
    });
    let row = |i: usize| load(&src[i * stride..]);
    let rows = splot_core::simd::lanes_from_fn(
        #[inline(always)]
        |i| row(i % N).cast_signed(),
    );
    intra_satds(simd, rows, dc, top, side)
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(crate) fn intra_costs8x8<S: Simd>(
    simd: S,
    src: (&[u8], usize),
    above: [u8; 8],
    left: [u8; 8],
) -> [u32; 3] {
    intra_tile(simd, src, &above, &left, None)
}

/// Costs in IntraMode order for a complete block with one DC value across all tiles.
#[inline]
pub(crate) fn intra_costs<T: ReconSample>(
    backend: SimdBackend,
    src: (&[T], usize),
    above: &[T],
    left: &[T],
    dc: u16,
    fast: bool,
) -> [u32; 3] {
    #[expect(clippy::inline_always, reason = "retain SIMD target features")]
    #[inline(always)]
    fn accumulate<S: Simd, T: ReconSample, const N: usize>(
        t: S,
        (src, stride): (&[T], usize),
        above: &[T],
        left: &[T],
        dc: u16,
    ) -> [u32; 3] {
        let mut totals = [0; 3];
        for (y, l) in left.as_chunks::<N>().0.iter().enumerate() {
            for (x, a) in above.as_chunks::<N>().0.iter().enumerate() {
                let block = (&src[N * (y * stride + x)..], stride);
                let costs = intra_tile(t, block, a, l, Some(dc));
                for (sum, c) in totals.iter_mut().zip(costs) {
                    *sum += c;
                }
            }
        }
        totals.map(|v| v / (64 / (N * N)) as u32)
    }
    super::encode_simd!(Some(backend), simd => if fast {
        source::mode_sads(simd, src, above, left, u16x16::splat(simd, dc))
    } else if above.len().min(left.len()) >= 8 {
        accumulate::<_, _, 8>(simd, src, above, left, dc)
    } else {
        accumulate::<_, _, 4>(simd, src, above, left, dc)
    })
}

/// Repeating an edge changes only the zero frequency along the repeated axis.
/// The paired transform groups corrected then original half-magnitudes,
/// so a dot product with weights +2 and -2 gives the change in SATD.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn intra_satds<S: Simd>(
    simd: S,
    mut rows: [i16x8<S>; 8],
    dc: u16,
    top: u16x8<S>,
    side: u16x8<S>,
) -> [u32; 3] {
    let mut row_sums = rows;
    for n in [4, 2, 1] {
        for i in 0..n {
            let (lo, hi) = row_sums[i].interleave(row_sums[i + n]);
            row_sums[i] = lo + hi;
        }
    }
    hadamard_columns(&mut rows);
    let total = satd_from_columns(simd, rows);
    let replace = |sums: i16x8<S>, edge: u16x8<S>| {
        splot_core::in_scope!(simd, {
            let diff = sums - (edge.cast_signed() << 3);
            let pairs = hadamard_pair::<_, _, 8>(diff, sums, SimdBase::interleave);
            if cfg!(target_arch = "aarch64") {
                let (lo, hi) = pairs.widen();
                return (total + 2 * (lo - hi).reduce_sum()) as u32;
            }
            let signs = i16x8::load_array(simd, [2, 2, 2, 2, -2, -2, -2, -2]);
            (total + pairs.pairwise_dot_product(signs).reduce_sum()) as u32
        })
    };
    let sum = i32::from(rows[0].cast_unsigned().reduce_sum());
    let dc = (total - sum) as u32 + sum.abs_diff(i32::from(dc) * 64);
    [dc, replace(rows[0], top), replace(row_sums[0], side)]
}

/// The final butterfly gives |a+b| + |a-b| = 2 max(|a|,|b|). For 10-bit
/// inputs each partial magnitude is at most 32 * 1023, within i16.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn hadamard_pair<S: Simd, V: SimdInt<S>, const N: usize>(
    mut lo: V,
    mut hi: V,
    zip: impl Fn(V, V) -> (V, V),
) -> V {
    for _ in 1..N.trailing_zeros() {
        let (a, b) = zip(lo, hi);
        (lo, hi) = (a + b, a - b);
    }
    let (lo, hi) = (lo.abs(), hi.abs());
    let (a, b) = zip(lo, hi);
    a.max(b)
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn satd_from_columns<S: Simd>(simd: S, rows: [i16x8<S>; 8]) -> i32 {
    let mut acc = i32x4::splat(simd, 0);
    for &[lo, hi] in rows.as_chunks::<2>().0 {
        acc += hadamard_pair::<S, _, 8>(lo, hi, SimdBase::interleave).pairwise_widening_add();
    }
    2 * acc.reduce_sum()
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn hadamard_columns<S: Simd, V: SimdInt<S>, const N: usize>(v: &mut [V; N]) {
    let mut half = 1;
    while half < N {
        for base in (0..N).step_by(2 * half) {
            for k in base..base + half {
                let (x, y) = (v[k], v[k + half]);
                v[k] = x + y;
                v[k + half] = x - y;
            }
        }
        half *= 2;
    }
}

#[cfg(test)]
mod tests;
