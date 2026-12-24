// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! SAD, SSE, residual, and Hadamard SATD over strided sample blocks.
//!
//! One kernel serves both sample types: a load widens `u8` in the register.
//! Every slice holds the whole block, and samples have at most 10 bits, so
//! differences and 8x8 Hadamard partial sums fit `i16`, and 4,096 squares fit
//! a `u32` lane.

#[cfg(target_arch = "x86_64")]
use fearless_simd::SimdInto as _;
use fearless_simd::{
    Bytes as _, Simd, SimdBase, SimdCombine as _, SimdInt, SimdIntWiden as _, SimdNarrow as _,
    SimdSplit as _, SimdWiden as _, i16x8, i16x16, i32x4, i32x8, u8x16, u8x32, u16x8, u16x16,
    u32x4, u32x8, u64x4,
};
use splot_recon::ReconSample;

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
fn row_pairs<'a, A, B>(
    src: &'a [A],
    src_stride: usize,
    pred: &'a [B],
    pred_stride: usize,
    dims: BlockDims,
) -> impl Iterator<Item = (&'a [A], &'a [B])> {
    rows(src, src_stride, dims).zip(rows(pred, pred_stride, dims))
}

#[cfg(test)]
pub(super) fn sad_scalar<A: ReconSample, B: ReconSample>(
    src: &[A],
    src_stride: usize,
    pred: &[B],
    pred_stride: usize,
    dims: BlockDims,
) -> u32 {
    row_pairs(src, src_stride, pred, pred_stride, dims)
        .flat_map(|(a, b)| a.iter().zip(b))
        .map(|(a, b)| u32::from(a.to_u16().abs_diff(b.to_u16())))
        .sum()
}

#[cfg(test)]
pub(super) fn sse_row_scalar<A: ReconSample, B: ReconSample>(a: &[A], b: &[B]) -> u64 {
    a.iter()
        .zip(b)
        .map(|(a, b)| u64::from(a.to_u16().abs_diff(b.to_u16())).pow(2))
        .sum()
}

/// Four rows of four samples in raster order.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(super) fn load4x4<S: Simd, T: ReconSample>(simd: S, rows: [&[T; 4]; 4]) -> u16x16<S> {
    if T::u16_slice(rows[0]).is_some() {
        let row =
            |row: &[T; 4]| (0..4).fold(0, |bits, x| bits | u64::from(row[x].to_u16()) << (16 * x));
        return u64x4::load_array(simd, rows.map(row)).bitcast();
    }
    let row = |row: &[T; 4]| u32::from_le_bytes(row.map(|sample| sample.to_u16() as u8));
    let rows = u32x4::load_array(simd, rows.map(row));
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
    core::array::from_fn(
        #[inline(always)]
        |i| &samples[i * stride..].as_chunks().0[0],
    )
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
fn row_packs<S: Simd, A: ReconSample, B: ReconSample>(
    simd: S,
    a: &[A],
    b: &[B],
    mut visit: impl FnMut(u16x16<S>, u16x16<S>),
) {
    for (a, b) in a.as_chunks().0.iter().zip(b.as_chunks().0) {
        visit(A::lanes(simd, a), B::lanes(simd, b));
    }
    if !a.len().is_multiple_of(16) {
        let fresh = u16x16::load_array(simd, fresh_lanes(a.len() % 16));
        visit(load_last16(simd, a) & fresh, load_last16(simd, b) & fresh);
    }
}

/// Calls `visit` with each `ROWS` rows of both blocks. A group before the last
/// one holds whole strides, so its rows need no further length checks.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn row_groups<A, B, const ROWS: usize>(
    (mut src, sa): (&[A], usize),
    (mut pred, sb): (&[B], usize),
    (width, height): (usize, usize),
    mut visit: impl FnMut(&[A], &[B]),
) {
    assert!(sa >= width && sb >= width, "stride below the block width");
    for _ in 1..height / ROWS {
        let (a, b);
        (a, src) = src.split_at(ROWS * sa);
        (b, pred) = pred.split_at(ROWS * sb);
        visit(a, b);
    }
    visit(src, pred);
}

/// Calls `visit` with the source and prediction samples of a block, sixteen
/// at a time in raster order.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(super) fn packs<S: Simd, A: ReconSample, B: ReconSample>(
    simd: S,
    src: (&[A], usize),
    pred: (&[B], usize),
    dims: BlockDims,
    mut visit: impl FnMut(u16x16<S>, u16x16<S>),
) {
    let (width, height) = (dims.width(), dims.height());
    let mut wide = {
        #[inline(always)]
        |width: usize| {
            row_groups::<_, _, 1>(
                src,
                pred,
                (width, height),
                #[inline(always)]
                |a, b| {
                    row_packs(simd, &a[..width], &b[..width], &mut visit);
                },
            );
        }
    };
    match width {
        4 => row_groups::<_, _, 4>(
            src,
            pred,
            (4, height),
            #[inline(always)]
            |a, b| {
                visit(
                    load4x4(simd, rows4x4(a, src.1)),
                    load4x4(simd, rows4x4(b, pred.1)),
                );
            },
        ),
        8 => row_groups::<_, _, 2>(
            src,
            pred,
            (8, height),
            #[inline(always)]
            |a, b| {
                visit(load8x2(simd, a, src.1), load8x2(simd, b, pred.1));
            },
        ),
        16 => wide(16),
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

/// Calls `visit` with the bytes of two blocks at least 8 wide, 32 at a time
/// in raster order.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn byte_packs<S: Simd>(
    simd: S,
    src: (&[u8], usize),
    pred: (&[u8], usize),
    dims: BlockDims,
    mut visit: impl FnMut(u8x32<S>, u8x32<S>),
) {
    let height = dims.height();
    let mut wide = {
        #[inline(always)]
        |width: usize| {
            row_groups::<_, _, 1>(
                src,
                pred,
                (width, height),
                #[inline(always)]
                |a, b| {
                    let packs = a[..width].as_chunks().0.iter();
                    for (a, b) in packs.zip(b[..width].as_chunks().0) {
                        visit(
                            u8x32::load_array_ref(simd, a),
                            u8x32::load_array_ref(simd, b),
                        );
                    }
                },
            );
        }
    };
    match dims.width() {
        8 => row_groups::<_, _, 4>(
            src,
            pred,
            (8, height),
            #[inline(always)]
            |a, b| visit(bytes8x4(simd, a, src.1), bytes8x4(simd, b, pred.1)),
        ),
        16 => row_groups::<_, _, 2>(
            src,
            pred,
            (16, height),
            #[inline(always)]
            |a, b| visit(bytes16x2(simd, a, src.1), bytes16x2(simd, b, pred.1)),
        ),
        32 => wide(32),
        64 => wide(64),
        width => wide(width),
    }
}

/// Lanes that add up to the sum of the absolute differences of `a` and `b`.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(super) fn byte_sad<S: Simd>(simd: S, a: u8x32<S>, b: u8x32<S>) -> u32x8<S> {
    #[cfg(target_arch = "x86_64")]
    if let Some(t) = simd.level().as_avx2() {
        use core::arch::x86_64::{__m256i, _mm256_sad_epu8};
        fearless_simd::kernel!(
            #[inline]
            fn sad_epu8(_t: Avx2, a: __m256i, b: __m256i) -> __m256i {
                _mm256_sad_epu8(a, b)
            }
        );
        return sad_epu8(t, a.into(), b.into()).simd_into(simd);
    }
    let pairs = simd.pairwise_widening_add_u8x32(a.max(b) - a.min(b));
    simd.pairwise_widening_add_u16x16(pairs)
}

/// Sum and sum of squares of an 8x8 block.
#[inline]
pub(crate) fn moments8x8<T: ReconSample>(block: &[T], stride: usize) -> (u64, u64) {
    super::encode_simd!(simd => {
        let mut sum = i32x8::splat(simd, 0);
        let mut squares = i32x8::splat(simd, 0);
        for y in (0..8).step_by(2) {
            let v = load8x2(simd, &block[y * stride..], stride).cast_signed();
            sum += v.pairwise_widening_add();
            squares += v.pairwise_dot_product(v);
        }
        (sum.reduce_sum() as u64, squares.reduce_sum() as u64)
    })
}

#[inline]
pub(super) fn square_pairs<S: Simd>(a: u16x16<S>, b: u16x16<S>) -> u32x8<S> {
    let d = (a - b).cast_signed();
    d.pairwise_dot_product(d).cast_unsigned()
}

#[inline]
pub(super) fn sum_pairs<S: Simd>(acc: u32x8<S>) -> u64 {
    let (a, b) = acc.widen();
    (a + b).reduce_sum()
}

/// Samples whose squares fit the `u32` lanes of one sum.
pub(super) const SSE_BATCH: usize = 32_768;

/// [`sse_row_scalar`] in 16 lanes.
pub(super) fn sse_row_simd<A: ReconSample, B: ReconSample>(a: &[A], b: &[B]) -> u64 {
    let len = a.len().min(b.len());
    let batches = a[..len].chunks(SSE_BATCH).zip(b[..len].chunks(SSE_BATCH));
    super::encode_simd!(simd => batches
        .map(|(a, b)| {
            let mut acc = u32x8::splat(simd, 0);
            row_packs(simd, a, b, #[inline(always)] |a, b| acc += square_pairs(a, b));
            sum_pairs(acc)
        })
        .sum())
}

/// The sum and the maximum of the absolute differences of two rows of one
/// length.
pub(crate) fn abs_diff_row<A: ReconSample, B: ReconSample>(a: &[A], b: &[B]) -> (u32, u16) {
    super::encode_simd!(simd => {
        let (mut sum, mut max) = (i32x8::splat(simd, 0), i16x16::splat(simd, 0));
        row_packs(simd, a, b, #[inline(always)] |a, b| {
            let diff = (a - b).cast_signed().abs();
            sum += diff.pairwise_widening_add();
            max = max.max(diff);
        });
        (sum.reduce_sum() as u32, max.reduce_max() as u16)
    })
}

#[cfg(test)]
pub(super) fn sse_scalar<A: ReconSample, B: ReconSample>(
    src: &[A],
    src_stride: usize,
    pred: &[B],
    pred_stride: usize,
    dims: BlockDims,
) -> u64 {
    row_pairs(src, src_stride, pred, pred_stride, dims)
        .map(|(a, b)| sse_row_scalar(a, b))
        .sum()
}

pub(super) fn sse_simd<A: ReconSample, B: ReconSample>(
    src: &[A],
    src_stride: usize,
    pred: &[B],
    pred_stride: usize,
    dims: BlockDims,
) -> u64 {
    if dims.width() * dims.height() > SSE_BATCH {
        let height = dims.height() / 2;
        let half = |y: usize| {
            let (a, b) = (&src[y * src_stride..], &pred[y * pred_stride..]);
            sse_simd(a, src_stride, b, pred_stride, BlockDims { height, ..dims })
        };
        return half(0) + half(height);
    }
    super::encode_simd!(simd => {
        let mut acc = u32x8::splat(simd, 0);
        packs(simd, (src, src_stride), (pred, pred_stride), dims, #[inline(always)] |a, b| {
            acc += square_pairs(a, b);
        });
        sum_pairs(acc)
    })
}

#[cfg(test)]
pub(super) fn residual_sse_scalar<A: ReconSample, B: ReconSample>(
    (src, src_stride): (&[A], usize),
    (pred, pred_stride): (&[B], usize),
    residual: &[i32],
    dims: BlockDims,
    (width, height): (usize, usize),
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

/// The [`square_pairs`] of `a` and `b` plus the residual `lo` and `hi`. A sum
/// that saturates `i16` is past `max` too.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn changed_square_pairs<S: Simd>(
    simd: S,
    (a, b): (u16x16<S>, u16x16<S>),
    [lo, hi]: [i32x8<S>; 2],
    max: i16x16<S>,
) -> u32x8<S> {
    let sum = b.cast_signed().saturating_add(lo.saturating_narrow(hi));
    let sample = sum.max(i16x16::splat(simd, 0)).min(max);
    square_pairs(a, sample.cast_unsigned())
}

/// [`residual_sse_scalar`] in 16 lanes.
pub(super) fn residual_sse_simd<A: ReconSample, B: ReconSample>(
    (src, src_stride): (&[A], usize),
    (pred, pred_stride): (&[B], usize),
    residual: &[i32],
    dims: BlockDims,
    (width, height): (usize, usize),
    max: u16,
) -> u64 {
    assert!(width * height <= SSE_BATCH, "block of too many samples");
    super::encode_simd!(simd => {
        let max = i16x16::splat(simd, max as i16);
        let mut acc = u32x8::splat(simd, 0);
        if (width, height) == (dims.width(), dims.height()) {
            let mut groups = residual[..width * height].as_chunks::<8>().0.iter();
            packs(simd, (src, src_stride), (pred, pred_stride), dims, #[inline(always)] |a, b| {
                if let (Some(lo), Some(hi)) = (groups.next(), groups.next()) {
                    let residual = [lo, hi].map(|group| i32x8::load_array_ref(simd, group));
                    acc += changed_square_pairs(simd, (a, b), residual, max);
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
                    acc += changed_square_pairs(simd, (a, b), group, max);
                    residual = rest;
                });
            }
        }
        sum_pairs(acc)
    })
}

/// [`sad_scalar`] in 16 lanes.
pub(super) fn sad_simd<A: ReconSample, B: ReconSample>(
    src: &[A],
    src_stride: usize,
    pred: &[B],
    pred_stride: usize,
    dims: BlockDims,
) -> u32 {
    super::encode_simd!(simd => sad_kernel(simd, src, src_stride, pred, pred_stride, dims))
}

#[inline]
fn sad_kernel<S: Simd, A: ReconSample, B: ReconSample>(
    simd: S,
    src: &[A],
    src_stride: usize,
    pred: &[B],
    pred_stride: usize,
    dims: BlockDims,
) -> u32 {
    if let (Some(src), Some(pred)) = (A::u16_slice(src), B::u16_slice(pred)) {
        let (width, height) = (dims.width(), dims.height());
        if let Some(sum) = splot_recon::encode_v4::distortion::sad_u16_v4(
            crate::simd_backend(),
            src,
            src_stride,
            pred,
            pred_stride,
            width,
            height,
        ) {
            return sum;
        }
        #[cfg(target_arch = "aarch64")]
        if width >= 8
            && let Some(t) = simd.level().as_neon()
        {
            use core::arch::aarch64::*;
            fearless_simd::kernel!(
                fn neon_sad_rows(
                    t: Neon,
                    src: &[u16],
                    src_stride: usize,
                    pred: &[u16],
                    pred_stride: usize,
                    dims: (usize, usize),
                ) -> u32 {
                    let (width, height) = dims;
                    let mut acc0 = vdupq_n_u32(0);
                    let mut acc1 = vdupq_n_u32(0);
                    for (a, b) in src
                        .chunks(src_stride)
                        .zip(pred.chunks(pred_stride))
                        .take(height)
                    {
                        let (a, b) = (&a[..width], &b[..width]);
                        let (ac16, ar16) = a.as_chunks::<16>();
                        let (bc16, br16) = b.as_chunks::<16>();
                        for (ca, cb) in ac16.iter().zip(bc16) {
                            let (a8, _) = ca.as_chunks::<8>();
                            let (b8, _) = cb.as_chunks::<8>();
                            let va0: uint16x8_t = u16x8::from_slice(t, &a8[0]).into();
                            let vb0: uint16x8_t = u16x8::from_slice(t, &b8[0]).into();
                            let va1: uint16x8_t = u16x8::from_slice(t, &a8[1]).into();
                            let vb1: uint16x8_t = u16x8::from_slice(t, &b8[1]).into();
                            acc0 = vpadalq_u16(acc0, vabdq_u16(va0, vb0));
                            acc1 = vpadalq_u16(acc1, vabdq_u16(va1, vb1));
                        }
                        for (ca, cb) in ar16.as_chunks::<8>().0.iter().zip(br16.as_chunks::<8>().0)
                        {
                            let va: uint16x8_t = u16x8::from_slice(t, ca).into();
                            let vb: uint16x8_t = u16x8::from_slice(t, cb).into();
                            acc0 = vpadalq_u16(acc0, vabdq_u16(va, vb));
                        }
                    }
                    vaddvq_u32(vaddq_u32(acc0, acc1))
                }
            );
            let last = height - 1;
            let src = &src[..last * src_stride + width];
            let pred = &pred[..last * pred_stride + width];
            return neon_sad_rows(t, src, src_stride, pred, pred_stride, (width, height));
        }
    }
    if dims.width() >= 8
        && let (Some(src), Some(pred)) = (A::u8_slice(src), B::u8_slice(pred))
    {
        let mut acc = u32x8::splat(simd, 0);
        byte_packs(
            simd,
            (src, src_stride),
            (pred, pred_stride),
            dims,
            #[inline(always)]
            |a, b| acc += byte_sad(simd, a, b),
        );
        return acc.reduce_sum();
    }
    let mut acc = i32x8::splat(simd, 0);
    packs(
        simd,
        (src, src_stride),
        (pred, pred_stride),
        dims,
        #[inline(always)]
        |a, b| {
            acc += (a - b).cast_signed().abs().pairwise_widening_add();
        },
    );
    acc.reduce_sum() as u32
}

/// The SAD of `src` against each block of `pred` starting at `pred[k]` for
/// `k` in `0..out.len()`, one sample apart horizontally.
#[cfg(test)]
pub(super) fn sad_row_scalar<A: ReconSample, B: ReconSample>(
    src: &[A],
    src_stride: usize,
    pred: &[B],
    pred_stride: usize,
    dims: BlockDims,
    out: &mut [u32],
) {
    for (k, out) in out.iter_mut().enumerate() {
        *out = sad_scalar(src, src_stride, &pred[k..], pred_stride, dims);
    }
}

/// [`sad_row_scalar`] with 8 candidates per lane group: each source sample
/// is splat against 8 consecutive candidate samples. Lanes across candidates
/// only beat lanes across a row in 4-wide blocks with enough candidates, so
/// other calls, and slices that end before the last group, take one SAD per
/// candidate.
pub(super) fn sad_row_simd<A: ReconSample, B: ReconSample>(
    src: &[A],
    src_stride: usize,
    pred: &[B],
    pred_stride: usize,
    dims: BlockDims,
    out: &mut [u32],
) {
    if dims.width() == 4
        && let (Some(src), Some(pred)) = (A::u16_slice(src), B::u16_slice(pred))
        && splot_recon::encode_v4::distortion::sad_row_candidates_v4(
            crate::simd_backend(),
            src,
            src_stride,
            pred,
            pred_stride,
            dims.height(),
            out,
        )
    {
        return;
    }
    super::encode_simd!(simd => {
        if prefer_candidate_lanes(dims, out.len())
            && candidate_lanes_fit(pred, pred_stride, dims, out.len())
        {
            sad_row_candidates(simd, src, src_stride, pred, pred_stride, dims, out);
        } else {
            sad_row_by_block(simd, src, src_stride, pred, pred_stride, dims, out);
        }
    });
}

const SAD_ROW_LANES: usize = 8;

#[inline]
fn prefer_candidate_lanes(dims: BlockDims, candidates: usize) -> bool {
    dims.width() == 4 && candidates >= 6
}

/// Whether `pred` holds the last whole lane group of the last row.
#[inline]
fn candidate_lanes_fit<T>(
    pred: &[T],
    pred_stride: usize,
    dims: BlockDims,
    candidates: usize,
) -> bool {
    let columns = dims.width() - 1 + candidates.next_multiple_of(SAD_ROW_LANES);
    pred.len() >= (dims.height() - 1) * pred_stride + columns
}

#[cfg(test)]
pub(super) fn register_sad_row(
    case: &super::timings::registration::Workload<impl FnOnce() -> u64>,
    (src, stride): (&[u16], usize),
    (pred, pred_stride): (&[u16], usize),
    dims: BlockDims,
    count: usize,
    initial: impl Fn() -> Vec<u32>,
) {
    use super::{EncoderKernels as _, ScalarKernels, kernels};
    use std::hint::black_box;

    const LANES: (&str, &str) = ("candidates", "encoder-sad-row-candidates");
    const BLOCKS: (&str, &str) = ("by-block", "encoder-sad-row-by-block");
    let admitted = candidate_lanes_fit(pred, pred_stride, dims, count);
    let scalar = |dst: &mut Vec<u32>| {
        ScalarKernels.sad_row(src, stride, pred, pred_stride, dims, &mut dst[..count]);
    };
    case.entry(
        if admitted && prefer_candidate_lanes(dims, count) {
            LANES.1
        } else {
            BLOCKS.1
        },
        &initial,
        scalar,
        |dst| {
            kernels().sad_row(
                black_box(src),
                stride,
                black_box(pred),
                pred_stride,
                dims,
                &mut dst[..count],
            );
        },
    );
    if admitted {
        super::encode_simd!(token => {
            case.bound(LANES, &initial, |dst| sad_row_candidates(token, black_box(src), stride, black_box(pred), pred_stride, dims, &mut dst[..count]), scalar);
            case.bound(BLOCKS, &initial, |dst| sad_row_by_block(token, black_box(src), stride, black_box(pred), pred_stride, dims, &mut dst[..count]), scalar);
        });
    }
}

#[inline]
fn sad_row_by_block<S: Simd, A: ReconSample, B: ReconSample>(
    simd: S,
    src: &[A],
    src_stride: usize,
    pred: &[B],
    pred_stride: usize,
    dims: BlockDims,
    out: &mut [u32],
) {
    for (k, out) in out.iter_mut().enumerate() {
        *out = sad_kernel(simd, src, src_stride, &pred[k..], pred_stride, dims);
    }
}

#[inline]
fn sad_row_candidates<S: Simd, A: ReconSample, B: ReconSample>(
    simd: S,
    src: &[A],
    src_stride: usize,
    pred: &[B],
    pred_stride: usize,
    dims: BlockDims,
    out: &mut [u32],
) {
    const L: usize = SAD_ROW_LANES;
    let (w, h) = (dims.width(), dims.height());
    for (group, out) in out.chunks_mut(L).enumerate() {
        let mut acc = u32x8::splat(simd, 0);
        for y in 0..h {
            let row = &pred[y * pred_stride + group * L..];
            for (x, s) in src[y * src_stride..][..w].iter().enumerate() {
                let s = s.to_u16();
                let c = load8(simd, &row[x..]);
                let (lo, hi) = (c.max(s) - c.min(s)).widen();
                acc += lo.combine(hi);
            }
        }
        if out.len() == L {
            acc.store_slice(out);
        } else {
            out.copy_from_slice(&acc.as_slice()[..out.len()]);
        }
    }
}

#[cfg(test)]
pub(super) fn residual_scalar<A: ReconSample, B: ReconSample>(
    src: &[A],
    src_stride: usize,
    pred: &[B],
    pred_stride: usize,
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

pub(super) fn residual_simd<A: ReconSample, B: ReconSample>(
    src: &[A],
    src_stride: usize,
    pred: &[B],
    pred_stride: usize,
    dims: BlockDims,
    out: &mut [i32],
) {
    if let (Some(src), Some(pred)) = (A::u16_slice(src), B::u16_slice(pred))
        && splot_recon::encode_v4::distortion::residual_u16_v4(
            crate::simd_backend(),
            src,
            src_stride,
            pred,
            pred_stride,
            (dims.width(), dims.height()),
            out,
        )
    {
        return;
    }
    super::encode_simd!(simd => {
        let out = &mut out[..dims.width() * dims.height()];
        let mut out = out.as_chunks_mut::<8>().0.iter_mut();
        packs(simd, (src, src_stride), (pred, pred_stride), dims, #[inline(always)] |a, b| {
            let (lo, hi) = (a - b).cast_signed().widen();
            for half in [lo, hi] {
                if let Some(out) = out.next() {
                    half.store_slice(out);
                }
            }
        });
    });
}

/// The SATD tile side for `dims`: 8 when both sides allow it, else 4.
pub(super) fn satd_tile(dims: BlockDims) -> usize {
    if dims.width() >= 8 && dims.height() >= 8 {
        8
    } else {
        4
    }
}

#[cfg(test)]
pub(super) fn satd_scalar<A: ReconSample, B: ReconSample>(
    src: &[A],
    src_stride: usize,
    pred: &[B],
    pred_stride: usize,
    dims: BlockDims,
) -> u64 {
    let tile = satd_tile(dims);
    let mut residual = vec![0; dims.width() * dims.height()];
    residual_scalar(src, src_stride, pred, pred_stride, dims, &mut residual);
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

pub(super) fn satd_simd<A: ReconSample, B: ReconSample>(
    src: &[A],
    src_stride: usize,
    pred: &[B],
    pred_stride: usize,
    dims: BlockDims,
) -> u64 {
    let (src, pred) = ((src, src_stride), (pred, pred_stride));
    if dims == BlockDims::SQUARE_8 {
        return satd8x8(src, pred);
    }
    let size = (dims.width(), dims.height());
    if satd_tile(dims) == 4 {
        return super::encode_simd!(simd => satd4x4_tiles(simd, src, pred, size));
    }
    if let (Some(src), Some(pred)) = (A::u16_slice(src.0), B::u16_slice(pred.0))
        && let Some(sum) = splot_recon::encode_v4::distortion::satd_8x8_block_v4(
            crate::simd_backend(),
            src,
            src_stride,
            pred,
            pred_stride,
            size.0,
            size.1,
        )
    {
        return sum;
    }
    super::encode_simd!(simd => satd8x8_pairs(simd, src, pred, size))
}

/// The 4x4 Hadamard transform of a tile is the 16-point transform of its
/// samples in raster order.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn satd4x4_tiles<S: Simd, A: ReconSample, B: ReconSample>(
    simd: S,
    (src, sa): (&[A], usize),
    (pred, sb): (&[B], usize),
    (width, height): (usize, usize),
) -> u64 {
    let mut acc = i32x4::splat(simd, 0);
    for y in (0..height).step_by(4) {
        for x in (0..width).step_by(4) {
            let a = load4x4(simd, rows4x4(&src[y * sa + x..], sa));
            let b = load4x4(simd, rows4x4(&pred[y * sb + x..], sb));
            let (lo, hi) = (a - b).cast_signed().split();
            acc += hadamard_pair::<S, _, 16>(lo, hi, SimdBase::interleave).pairwise_widening_add();
        }
    }
    2 * acc.reduce_sum() as u64
}

/// Eight rows of `width` samples from row `y` of a strided block, sixteen at a
/// time.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn rows_at<T>((samples, stride): (&[T], usize), y: usize, width: usize) -> [&[[T; 16]]; 8] {
    let mut rows = [Default::default(); 8];
    for (i, row) in rows.iter_mut().enumerate() {
        *row = samples[(y + i) * stride..][..width].as_chunks().0;
    }
    rows
}

/// SATD in 8x8 tiles of a block that has two or more. Each 128-bit half holds
/// one tile: neighbours in a row, or in the column of an 8-wide block.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn satd8x8_pairs<S: Simd, A: ReconSample, B: ReconSample>(
    simd: S,
    src: (&[A], usize),
    pred: (&[B], usize),
    (width, height): (usize, usize),
) -> u64 {
    let mut acc = i32x8::splat(simd, 0);
    let mut add = {
        #[inline(always)]
        |mut rows: [i16x16<S>; 8]| {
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
        for y in (0..height).step_by(16) {
            add(core::array::from_fn(|i| {
                let a = load8x2(simd, &src.0[(y + i) * src.1..], 8 * src.1);
                let b = load8x2(simd, &pred.0[(y + i) * pred.1..], 8 * pred.1);
                (a - b).cast_signed()
            }));
        }
    } else {
        for y in (0..height).step_by(8) {
            let (a, b) = (rows_at(src, y, width), rows_at(pred, y, width));
            for x in 0..width / 16 {
                add(core::array::from_fn(|i| {
                    (A::lanes(simd, &a[i][x]) - B::lanes(simd, &b[i][x])).cast_signed()
                }));
            }
        }
    }
    2 * acc.reduce_sum() as u64
}

/// SATD of an 8x8 block.
#[inline]
pub(crate) fn satd8x8<A: ReconSample, B: ReconSample>(
    (src, sa): (&[A], usize),
    (pred, sb): (&[B], usize),
) -> u64 {
    super::encode_simd!(simd => {
        let mut rows: [i16x8<_>; 8] = core::array::from_fn(|i| {
            (load8(simd, &src[i * sa..]) - load8(simd, &pred[i * sb..])).cast_signed()
        });
        hadamard_columns(&mut rows);
        satd_from_columns(simd, rows) as u64
    })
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
    fast: bool,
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
    if fast {
        let mut sums = [u16x16::splat(simd, 0); 3];
        let dc = u16x16::splat(simd, dc);
        let vertical = top.combine(top);
        for (i, &[a, b]) in left.as_chunks::<2>().0.iter().enumerate() {
            let pair = row(2 * i).combine(row(2 * i + 1));
            let splat = |v: T| u16x8::splat(simd, v.to_u16());
            let horizontal = splat(a).combine(splat(b));
            for (sum, pred) in sums.iter_mut().zip([dc, vertical, horizontal]) {
                *sum += (pair - pred).cast_signed().unsigned_abs();
            }
        }
        sums.map(|v| v.cast_signed().pairwise_widening_add().reduce_sum() as u32 * (8 / N) as u32)
    } else {
        let rows = core::array::from_fn(|i| row(i % N).cast_signed());
        intra_satds(simd, rows, dc, top, side)
    }
}

#[inline]
pub(crate) fn intra_costs8x8(
    src: (&[u8], usize),
    above: [u8; 8],
    left: [u8; 8],
    fast: bool,
) -> [u32; 3] {
    super::encode_simd!(simd => intra_tile(simd, src, &above, &left, None, fast))
}

/// Costs in IntraMode order for a complete block with one DC value across all tiles.
#[inline]
pub(crate) fn intra_costs<T: ReconSample>(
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
        fast: bool,
    ) -> [u32; 3] {
        let mut totals = [0; 3];
        for (y, l) in left.as_chunks::<N>().0.iter().enumerate() {
            for (x, a) in above.as_chunks::<N>().0.iter().enumerate() {
                let block = (&src[N * (y * stride + x)..], stride);
                let costs = intra_tile(t, block, a, l, Some(dc), fast);
                for (sum, c) in totals.iter_mut().zip(costs) {
                    *sum += c;
                }
            }
        }
        totals.map(|v| v / (64 / (N * N)) as u32)
    }
    super::encode_simd!(simd => if above.len().min(left.len()) >= 8 {
        accumulate::<_, _, 8>(simd, src, above, left, dc, fast)
    } else {
        accumulate::<_, _, 4>(simd, src, above, left, dc, fast)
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
