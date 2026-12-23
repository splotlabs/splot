// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! SAD, SSE, and Hadamard SATD over strided sample blocks.
//!
//! SAD and SSE pack multiple rows into one vector for narrow blocks.
//! Each result fits its accumulator for `u16` inputs, so lane order does not change a
//! result: `|d| <= 65535` keeps a SAD lane of a 256x256 block below `2^28`
//! and its whole `u32` sum below `2^32` (`65536 * 65535`), `d * d` fits `u32`
//! before it widens into `u64` lanes, and an 8x8 Hadamard coefficient stays
//! below `64 * 65535`, so one tile's magnitudes also sum in `u32`.

use fearless_simd::{
    Bytes as _, Simd, SimdBase, SimdCombine as _, SimdInt, SimdIntWiden as _, SimdMask as _,
    SimdSplit as _, SimdWiden as _, i16x8, i16x16, i32x4, i32x8, u16x8, u16x16, u32x8, u64x2,
    u64x4,
};
use splot_recon::ReconSample;

use super::motion::load8;
use super::{BlockDims, fresh_lanes, load_last16, load_u16_as_i32, load16, pack_low_u16_8};

/// The first `dims.height()` rows of a strided block, each `dims.width()` wide.
#[cfg(test)]
fn rows<T>(samples: &[T], stride: usize, dims: BlockDims) -> impl Iterator<Item = &[T]> {
    debug_assert!(stride >= dims.width());
    samples
        .chunks(stride.max(1))
        .take(dims.height())
        .filter_map(move |row| row.get(..dims.width()))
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
        .map(|(&a, &b)| u32::from(a.to_u16().abs_diff(b.to_u16())))
        .sum()
}

#[cfg(test)]
pub(super) fn sse_row_scalar<A: ReconSample, B: ReconSample>(a: &[A], b: &[B]) -> u64 {
    a.iter()
        .zip(b)
        .map(|(&a, &b)| u64::from(a.to_u16().abs_diff(b.to_u16())).pow(2))
        .sum()
}

/// The sum and the maximum of the absolute differences of two rows of one
/// length, at most 65,536.
pub(crate) fn abs_diff_row<A: ReconSample, B: ReconSample>(a: &[A], b: &[B]) -> (u32, u16) {
    super::encode_simd!(simd => {
        let (mut sum, mut max) = (u32x8::splat(simd, 0), u16x16::splat(simd, 0));
        row_packs(simd, a, b, |a, b| {
            sum += absolute_pairs(a, b);
            max = max.max(a.max(b) - a.min(b));
        });
        (sum.reduce_sum(), max.reduce_max())
    })
}

/// Sum and sum of squares of eight rows. Missing or short rows contribute zero.
/// With d = x − 2¹⁵, each pair of d² fits u32. Recover Σx² from
/// Σd² + 2¹⁶ Σx − 64 × 2³⁰ after widening.
#[inline]
pub(crate) fn moments8x8<T: ReconSample>(block: &[T], stride: usize) -> (u64, u64) {
    super::encode_simd!(simd => {
        let full = block.len() >= 7 * stride + 8;
        let missing = [T::default(); 8];
        let load = |i: usize| {
            let at = i * stride;
            let row = if full {
                &block[at..at + 8]
            } else {
                block.get(at..at + 8).unwrap_or(&missing)
            };
            load8(simd, row)
        };
        let mut sum = i32x8::splat(simd, 0);
        let mut squares = u64x4::splat(simd, 0);
        for y in (0..8).step_by(2) {
            let v = (load(y).combine(load(y + 1)) - 32_768).cast_signed();
            sum += v.pairwise_widening_add();
            squares += v.pairwise_dot_product(v).cast_unsigned().pairwise_widening_add();
        }
        let sum = (sum.reduce_sum() + 64 * 32_768) as u64;
        (sum, squares.reduce_sum() + (sum << 16) - (64 << 30))
    })
}

/// [`sse_row_scalar`] in 16 lanes; a final group adds only its fresh lanes.
pub(super) fn sse_row_simd<A: ReconSample, B: ReconSample>(a: &[A], b: &[B]) -> u64 {
    super::encode_simd!(simd => sse_row_kernel(simd, a, b))
}

/// At most 4,096 squares of 1,023 per u32 lane.
const SSE_BATCH: usize = 32_768;

/// One signed dot product per pair. Discard the narrow sum if a sample
/// exceeds 10 bits.
#[inline]
fn square_pairs<S: Simd>(bits: &mut u16x16<S>, a: u16x16<S>, b: u16x16<S>) -> u32x8<S> {
    *bits |= a | b;
    let d = (a - b).cast_signed();
    d.pairwise_dot_product(d).cast_unsigned()
}

#[inline]
fn sum_pairs<S: Simd>(acc: u32x8<S>) -> u64 {
    let (a, b) = acc.widen();
    (a + b).reduce_sum()
}

#[inline]
fn full_packs<S: Simd, A: ReconSample, B: ReconSample>(
    simd: S,
    a: &[A],
    b: &[B],
    mut f: impl FnMut(u16x16<S>, u16x16<S>),
) {
    for (a, b) in a.as_chunks::<16>().0.iter().zip(b.as_chunks::<16>().0) {
        f(A::lanes(simd, a), B::lanes(simd, b));
    }
}

#[inline]
fn row_packs<S: Simd, A: ReconSample, B: ReconSample>(
    simd: S,
    a: &[A],
    b: &[B],
    mut f: impl FnMut(u16x16<S>, u16x16<S>),
) {
    full_packs(simd, a, b, &mut f);
    let fresh = a.len() % 16;
    if fresh != 0 {
        let mask = u16x16::load_array(simd, fresh_lanes(fresh));
        f(load_last16(simd, a) & mask, load_last16(simd, b) & mask);
    }
}

#[inline]
fn sse_row_kernel<S: Simd, A: ReconSample, B: ReconSample>(simd: S, a: &[A], b: &[B]) -> u64 {
    let len = a.len().min(b.len());
    let (a, b) = (&a[..len], &b[..len]);
    if len <= 16 {
        return sse_pack(simd, load_last16(simd, a), load_last16(simd, b));
    }
    if len <= 32 {
        let mask = u16x16::load_array(simd, fresh_lanes(len - 16));
        let (a0, a1) = (load16(simd, a), load_last16(simd, a) & mask);
        let (b0, b1) = (load16(simd, b), load_last16(simd, b) & mask);
        return sse_pack(simd, a0, b0) + sse_pack(simd, a1, b1);
    }
    if len > SSE_BATCH {
        return sse_long_row(simd, a, b);
    }
    let mut bits = u16x16::splat(simd, 0);
    let mut acc = u32x8::splat(simd, 0);
    row_packs(simd, a, b, |a, b| acc += square_pairs(&mut bits, a, b));
    if bits.simd_le(1023).all_true() {
        return sum_pairs(acc);
    }
    let mut acc = u64x4::splat(simd, 0);
    row_packs(simd, a, b, |a, b| acc += wide_squares(a, b));
    acc.reduce_sum()
}

#[cold]
fn sse_long_row<S: Simd, A: ReconSample, B: ReconSample>(simd: S, a: &[A], b: &[B]) -> u64 {
    a.chunks(SSE_BATCH)
        .zip(b.chunks(SSE_BATCH))
        .map(|(a, b)| sse_row_kernel(simd, a, b))
        .sum()
}

/// For d ≥ 2¹⁵, interpreting d as signed subtracts 2¹⁶. Restore the missing
/// d² − (d − 2¹⁶)² = (d − 2¹⁵) × 2¹⁷ after widening the pair sums.
#[inline]
fn wide_squares<S: Simd>(a: u16x16<S>, b: u16x16<S>) -> u64x4<S> {
    let d = a.max(b) - a.min(b);
    let signed = d.cast_signed();
    let squares = signed.pairwise_dot_product(signed).cast_unsigned();
    let high = d
        .saturating_sub(32_768)
        .cast_signed()
        .pairwise_widening_add()
        .cast_unsigned();
    squares.pairwise_widening_add() + (high.pairwise_widening_add() << 17)
}

#[inline]
fn sse_pack<S: Simd>(simd: S, a: u16x16<S>, b: u16x16<S>) -> u64 {
    let mut bits = u16x16::splat(simd, 0);
    let sum = square_pairs(&mut bits, a, b);
    if bits.simd_le(1023).all_true() {
        return u64::from(sum.reduce_sum());
    }
    wide_squares(a, b).reduce_sum()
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
        .flat_map(|(a, b)| a.iter().zip(b))
        .map(|(&a, &b)| {
            let d = u64::from(a.to_u16().abs_diff(b.to_u16()));
            d * d
        })
        .sum()
}

macro_rules! register_block_reduction {
    ($method:ident, $entry:ident, $kernel:ident, $register:ident: $result:ty, $packed:ident, $rows:ident) => {
        pub(super) fn $entry<A: ReconSample, B: ReconSample>(
            src: &[A],
            src_stride: usize,
            pred: &[B],
            pred_stride: usize,
            dims: BlockDims,
        ) -> $result {
            super::encode_simd!(token => {
                $kernel(token, src, src_stride, pred, pred_stride, dims)
            })
        }

        #[inline]
        fn $kernel<S: Simd, A: ReconSample, B: ReconSample>(
            token: S,
            src: &[A],
            src_stride: usize,
            pred: &[B],
            pred_stride: usize,
            dims: BlockDims,
        ) -> $result {
            if let Some(blocks) = blocks_4x4(src, src_stride, pred, pred_stride, dims) {
                $packed(token, blocks)
            } else {
                $rows(token, src, src_stride, pred, pred_stride, dims)
            }
        }

        #[cfg(test)]
        pub(super) fn $register(
            case: &super::timings::registration::Workload<impl FnOnce() -> u64>,
            src: &[u16],
            stride: usize,
            pred: &[u16],
            dims: BlockDims,
        ) {
            use super::{EncoderKernels as _, ScalarKernels, kernels};
            use std::hint::black_box;

            const PACKED: (&str, &str) = (
                "packed4x4",
                concat!("encoder-", stringify!($method), "-packed4x4"),
            );
            const ROWS: (&str, &str) = ("rows", concat!("encoder-", stringify!($method), "-rows"));
            let packed = blocks_4x4(src, stride, pred, stride, dims);
            let entry = if packed.is_some() { PACKED } else { ROWS };
            let scalar = |(): &mut ()| ScalarKernels.$method(src, stride, pred, stride, dims);
            case.entry(entry.1, || (), scalar, |()| {
                kernels().$method(black_box(src), stride, black_box(pred), stride, dims)
            });
            if let Some(blocks) = packed {
                super::encode_simd!(token => {
                    case.prepared(PACKED, || (), |()| $packed(token, *black_box(&blocks)), scalar);
                    case.bound(ROWS, || (), |()| {
                        $rows(token, black_box(src), stride, black_box(pred), stride, dims)
                    }, scalar);
                });
            }
        }
    };
}

register_block_reduction!(sad, sad_simd, sad_kernel, register_sad: u32, sad_packed_4x4, sad_rows);
register_block_reduction!(sse, sse_simd, sse_kernel, register_sse: u64, sse_packed_4x4, sse_rows);

/// Gets the four rows of a complete strided 4×4 block.
#[inline]
fn block_4x4<T>(samples: &[T], stride: usize) -> Option<[&[T; 4]; 4]> {
    if stride < 4 {
        return None;
    }
    let b = samples.get(stride..)?;
    let c = b.get(stride..)?;
    let d = c.get(stride..)?;
    Some([
        samples.first_chunk()?,
        b.first_chunk()?,
        c.first_chunk()?,
        d.first_chunk()?,
    ])
}

type PackedBlocks<'a, A, B> = ([&'a [A; 4]; 4], [&'a [B; 4]; 4]);

#[inline]
fn blocks_4x4<'a, A, B>(
    src: &'a [A],
    src_stride: usize,
    pred: &'a [B],
    pred_stride: usize,
    dims: BlockDims,
) -> Option<PackedBlocks<'a, A, B>> {
    if dims.width() != 4 || dims.height() != 4 {
        return None;
    }
    Some((block_4x4(src, src_stride)?, block_4x4(pred, pred_stride)?))
}

#[inline]
fn packed_vectors<S: Simd, A: ReconSample, B: ReconSample>(
    simd: S,
    (a, b): PackedBlocks<'_, A, B>,
) -> [u16x16<S>; 2] {
    [
        load16(simd, a.map(|&row| row).as_flattened()),
        load16(simd, b.map(|&row| row).as_flattened()),
    ]
}

/// Bias each unsigned difference into the signed range for a widening
/// multiply-add by ones. Restore both offsets after the pair has widened.
#[inline]
fn absolute_pairs<S: Simd>(a: u16x16<S>, b: u16x16<S>) -> u32x8<S> {
    let d = a.max(b) - a.min(b);
    (d - 32_768)
        .cast_signed()
        .pairwise_widening_add()
        .cast_unsigned()
        + 65_536
}

#[inline]
fn sad_packed_4x4<S: Simd, A: ReconSample, B: ReconSample>(
    simd: S,
    blocks: PackedBlocks<'_, A, B>,
) -> u32 {
    let [a, b] = packed_vectors(simd, blocks);
    absolute_pairs(a, b).reduce_sum()
}

#[inline]
fn sse_packed_4x4<S: Simd, A: ReconSample, B: ReconSample>(
    simd: S,
    blocks: PackedBlocks<'_, A, B>,
) -> u64 {
    let [a, b] = packed_vectors(simd, blocks);
    sse_pack(simd, a, b)
}

/// Pack complete rows into one to four vectors. Both block sides
/// are powers of two and at least four, so H always divides the height.
#[inline]
fn narrow_packs<S: Simd, A: ReconSample, B: ReconSample, const W: usize, const H: usize>(
    simd: S,
    (a, sa): (&[A], usize),
    (b, sb): (&[B], usize),
    h: usize,
    mut f: impl FnMut(u16x16<S>, u16x16<S>),
) {
    #[inline]
    fn load<T: ReconSample, const W: usize, const H: usize>(
        (s, stride): (&[T], usize),
        top: usize,
    ) -> [[T; W]; H] {
        core::array::from_fn(|i| {
            let offset = (top + i) * stride;
            let mut row = [T::default(); W];
            row.copy_from_slice(&s[offset..offset + W]);
            row
        })
    }
    for group in 0..h / H {
        full_packs(
            simd,
            load::<A, W, H>((a, sa), group * H).as_flattened(),
            load::<B, W, H>((b, sb), group * H).as_flattened(),
            &mut f,
        );
    }
}

#[cold]
fn partial_packs<S: Simd, A: ReconSample, B: ReconSample>(
    simd: S,
    (src, sa): (&[A], usize),
    (pred, sb): (&[B], usize),
    dims: BlockDims,
    mut f: impl FnMut(u16x16<S>, u16x16<S>),
) {
    let width = dims.width();
    if sa < width || sb < width {
        return;
    }
    for (a, b) in src.chunks(sa).zip(pred.chunks(sb)).take(dims.height()) {
        if let (Some(a), Some(b)) = (a.get(..width), b.get(..width)) {
            row_packs(simd, a, b, &mut f);
        }
    }
}

#[inline]
fn block_packs<S: Simd, A: ReconSample, B: ReconSample>(
    simd: S,
    (src, sa): (&[A], usize),
    (pred, sb): (&[B], usize),
    dims: BlockDims,
    mut visit: impl FnMut(u16x16<S>, u16x16<S>),
) {
    let (w, h) = (dims.width(), dims.height());
    if sa >= w
        && sb >= w
        && let (Some(a), Some(b)) = (src.get(..(h - 1) * sa + w), pred.get(..(h - 1) * sb + w))
    {
        match w {
            4 => narrow_packs::<_, _, _, 4, 4>(simd, (a, sa), (b, sb), h, visit),
            8 => narrow_packs::<_, _, _, 8, 2>(simd, (a, sa), (b, sb), h, visit),
            16 => narrow_packs::<_, _, _, 16, 1>(simd, (a, sa), (b, sb), h, visit),
            32 => narrow_packs::<_, _, _, 32, 1>(simd, (a, sa), (b, sb), h, visit),
            64 => narrow_packs::<_, _, _, 64, 1>(simd, (a, sa), (b, sb), h, visit),
            _ => {
                for y in 0..h {
                    let a = &a[y * sa..y * sa + w];
                    let b = &b[y * sb..y * sb + w];
                    for (a, b) in a.as_chunks::<128>().0.iter().zip(b.as_chunks::<128>().0) {
                        full_packs(simd, a, b, &mut visit);
                    }
                }
            }
        }
    } else {
        partial_packs(simd, (src, sa), (pred, sb), dims, visit);
    }
}

#[inline]
fn sad_rows<S: Simd, A: ReconSample, B: ReconSample>(
    simd: S,
    src: &[A],
    src_stride: usize,
    pred: &[B],
    pred_stride: usize,
    dims: BlockDims,
) -> u32 {
    let (width, height) = (dims.width(), dims.height());
    let words = A::u16_slice(src).zip(B::u16_slice(pred));
    if let Some((src, pred)) = words
        && let Some(sum) = splot_recon::encode_v4::distortion::sad_u16_v4(
            crate::simd_backend(),
            src,
            src_stride,
            pred,
            pred_stride,
            width,
            height,
        )
    {
        return sum;
    }
    let mut acc = u32x8::splat(simd, 0);
    let add = |a: u16x16<S>, b: u16x16<S>| {
        acc += absolute_pairs(a, b);
    };
    if src_stride >= width
        && pred_stride >= width
        && let (Some(src), Some(pred)) = (
            src.get(..(height - 1) * src_stride + width),
            pred.get(..(height - 1) * pred_stride + width),
        )
    {
        #[cfg(target_arch = "aarch64")]
        if width.is_multiple_of(8)
            && let Some((src, pred)) = A::u16_slice(src).zip(B::u16_slice(pred))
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
            return neon_sad_rows(t, src, src_stride, pred, pred_stride, (width, height));
        }
        if width == 8 {
            narrow_packs::<_, _, _, 8, 2>(
                simd,
                (src, src_stride),
                (pred, pred_stride),
                height,
                add,
            );
            return acc.reduce_sum();
        }
    }
    block_packs(simd, (src, src_stride), (pred, pred_stride), dims, add);
    acc.reduce_sum()
}

/// The SAD of `src` against each block of `pred` starting at `pred[k]` for
/// `k` in `0..out.len()`, one sample apart horizontally.
#[cfg(test)]
pub(super) fn sad_row_scalar(
    src: &[u16],
    src_stride: usize,
    pred: &[u16],
    pred_stride: usize,
    dims: BlockDims,
    out: &mut [u32],
) {
    for (k, out) in out.iter_mut().enumerate() {
        *out = sad_scalar(
            src,
            src_stride,
            pred.get(k..).unwrap_or_default(),
            pred_stride,
            dims,
        );
    }
}

/// [`sad_row_scalar`] with 8 candidates per lane group: each source sample
/// is splat against 8 consecutive candidate samples. Lanes across candidates
/// only beat lanes across a row in 4-wide blocks with enough candidates, so
/// other calls, and slices that do not hold every row, take one SAD per
/// candidate.
pub(super) fn sad_row_simd(
    src: &[u16],
    src_stride: usize,
    pred: &[u16],
    pred_stride: usize,
    dims: BlockDims,
    out: &mut [u32],
) {
    if dims.width() == 4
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
        sad_row_kernel(simd, src, src_stride, pred, pred_stride, dims, out);
    });
}

const SAD_ROW_LANES: usize = 8;

#[inline]
fn prefer_candidate_lanes(dims: BlockDims, candidates: usize) -> bool {
    dims.width() == 4 && candidates >= 6
}

#[inline]
fn sad_row_candidate_lanes_fit(
    src: &[u16],
    src_stride: usize,
    pred: &[u16],
    pred_stride: usize,
    dims: BlockDims,
    candidates: usize,
) -> bool {
    let (w, h) = (dims.width(), dims.height());
    src_stride >= w
        && pred_stride >= w
        && src.len() >= (h - 1) * src_stride + w
        && pred.len()
            >= (h - 1) * pred_stride + w + candidates.div_ceil(SAD_ROW_LANES) * SAD_ROW_LANES - 1
}

#[inline]
fn sad_row_kernel<S: Simd>(
    simd: S,
    src: &[u16],
    src_stride: usize,
    pred: &[u16],
    pred_stride: usize,
    dims: BlockDims,
    out: &mut [u32],
) {
    if prefer_candidate_lanes(dims, out.len())
        && sad_row_candidate_lanes_fit(src, src_stride, pred, pred_stride, dims, out.len())
    {
        sad_row_candidates(simd, src, src_stride, pred, pred_stride, dims, out);
    } else {
        sad_row_by_block(simd, src, src_stride, pred, pred_stride, dims, out);
    }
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
    let admitted = sad_row_candidate_lanes_fit(src, stride, pred, pred_stride, dims, count);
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
fn sad_row_by_block<S: Simd>(
    simd: S,
    src: &[u16],
    src_stride: usize,
    pred: &[u16],
    pred_stride: usize,
    dims: BlockDims,
    out: &mut [u32],
) {
    for (k, out) in out.iter_mut().enumerate() {
        *out = sad_kernel(
            simd,
            src,
            src_stride,
            pred.get(k..).unwrap_or_default(),
            pred_stride,
            dims,
        );
    }
}

#[inline]
fn sad_row_candidates<S: Simd>(
    simd: S,
    src: &[u16],
    src_stride: usize,
    pred: &[u16],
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
            for (x, &s) in src[y * src_stride..][..w].iter().enumerate() {
                let c = u16x8::from_slice(simd, &row[x..x + L]);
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

#[inline]
fn sse_rows<S: Simd, A: ReconSample, B: ReconSample>(
    simd: S,
    src: &[A],
    src_stride: usize,
    pred: &[B],
    pred_stride: usize,
    dims: BlockDims,
) -> u64 {
    if dims.width() == 256 && dims.height() == 256 {
        let band = BlockDims {
            height: dims.height() / 2,
            ..dims
        };
        let half = |y| {
            sse_rows(
                simd,
                src.get(y * src_stride..).unwrap_or_default(),
                src_stride,
                pred.get(y * pred_stride..).unwrap_or_default(),
                pred_stride,
                band,
            )
        };
        return half(0) + half(band.height());
    }
    let mut bits = u16x16::splat(simd, 0);
    let mut acc = u32x8::splat(simd, 0);
    block_packs(
        simd,
        (src, src_stride),
        (pred, pred_stride),
        dims,
        |a, b| acc += square_pairs(&mut bits, a, b),
    );
    if bits.simd_le(1023).all_true() {
        return sum_pairs(acc);
    }
    let mut acc = u64x4::splat(simd, 0);
    block_packs(
        simd,
        (src, src_stride),
        (pred, pred_stride),
        dims,
        |a, b| acc += wide_squares(a, b),
    );
    acc.reduce_sum()
}

#[cfg(test)]
pub(super) fn residual_scalar(
    src: &[u16],
    src_stride: usize,
    pred: &[u16],
    pred_stride: usize,
    dims: BlockDims,
    out: &mut [i32],
) {
    let rows = row_pairs(src, src_stride, pred, pred_stride, dims);
    for (out, (a, b)) in out.chunks_exact_mut(dims.width()).zip(rows) {
        for (slot, (&a, &b)) in out.iter_mut().zip(a.iter().zip(b)) {
            *slot = i32::from(a) - i32::from(b);
        }
    }
}

pub(super) fn residual_simd(
    src: &[u16],
    src_stride: usize,
    pred: &[u16],
    pred_stride: usize,
    dims: BlockDims,
    out: &mut [i32],
) {
    if splot_recon::encode_v4::distortion::residual_u16_v4(
        crate::simd_backend(),
        src,
        src_stride,
        pred,
        pred_stride,
        (dims.width(), dims.height()),
        out,
    ) {
        return;
    }
    super::encode_simd!(simd => {
        residual_kernel(simd, src, src_stride, pred, pred_stride, dims, out);
    });
}

#[inline]
fn residual_kernel<S: Simd>(
    simd: S,
    src: &[u16],
    src_stride: usize,
    pred: &[u16],
    pred_stride: usize,
    dims: BlockDims,
    out: &mut [i32],
) {
    let (width, height) = (dims.width(), dims.height());
    let held = |len: usize, stride: usize| {
        if stride < width {
            return 0;
        }
        if let Some(end) = (height - 1)
            .checked_mul(stride)
            .and_then(|end| end.checked_add(width))
            && len >= end
        {
            return height;
        }
        len.checked_sub(width).map_or(0, |spare| spare / stride + 1)
    };
    let out_rows = if out.len() >= width * height {
        height
    } else {
        out.len() / width
    };
    let rows = held(src.len(), src_stride)
        .min(held(pred.len(), pred_stride))
        .min(out_rows);
    if rows == 0 {
        return;
    }
    let src = &src[..(rows - 1) * src_stride + width];
    let pred = &pred[..(rows - 1) * pred_stride + width];
    let out = &mut out[..rows * width];
    match width {
        4 => {
            let mut src_at = 0;
            let mut pred_at = 0;
            let mut out_at = 0;
            let mut row = 0;
            while row + 2 <= rows {
                let a0 = &src[src_at..src_at + 4];
                let a1 = &src[src_at + src_stride..src_at + src_stride + 4];
                let b0 = &pred[pred_at..pred_at + 4];
                let b1 = &pred[pred_at + pred_stride..pred_at + pred_stride + 4];
                let a = u16x8::load_array(
                    simd,
                    [a0[0], a0[1], a0[2], a0[3], a1[0], a1[1], a1[2], a1[3]],
                );
                let b = u16x8::load_array(
                    simd,
                    [b0[0], b0[1], b0[2], b0[3], b1[0], b1[1], b1[2], b1[3]],
                );
                let ((a_lo, a_hi), (b_lo, b_hi)) = (a.widen(), b.widen());
                (a_lo.combine(a_hi).bitcast::<i32x8<S>>()
                    - b_lo.combine(b_hi).bitcast::<i32x8<S>>())
                .store_slice(&mut out[out_at..out_at + 8]);
                src_at += src_stride * 2;
                pred_at += pred_stride * 2;
                out_at += 8;
                row += 2;
            }
            if row < rows {
                let a = &src[src_at..src_at + 4];
                let b = &pred[pred_at..pred_at + 4];
                let a = u16x8::load_array(simd, [a[0], a[1], a[2], a[3], 0, 0, 0, 0])
                    .widen()
                    .0
                    .bitcast::<i32x4<S>>();
                let b = u16x8::load_array(simd, [b[0], b[1], b[2], b[3], 0, 0, 0, 0])
                    .widen()
                    .0
                    .bitcast::<i32x4<S>>();
                (a - b).store_slice(&mut out[out_at..out_at + 4]);
            }
        }
        8 => {
            for ((src_row, pred_row), dst_row) in src
                .chunks(src_stride)
                .zip(pred.chunks(pred_stride))
                .zip(out.chunks_exact_mut(8))
                .take(rows)
            {
                let a = load_u16_as_i32(simd, &src_row[..8]);
                let b = load_u16_as_i32(simd, &pred_row[..8]);
                (a - b).store_slice(dst_row);
            }
        }
        _ => {
            let groups = width / 16;
            for ((src_row, pred_row), dst_row) in src
                .chunks(src_stride)
                .zip(pred.chunks(pred_stride))
                .zip(out.chunks_exact_mut(width))
                .take(rows)
            {
                let ((a_chunks, _), (b_chunks, _), (dst_chunks, _)) = (
                    src_row[..width].as_chunks::<16>(),
                    pred_row[..width].as_chunks::<16>(),
                    dst_row.as_chunks_mut::<16>(),
                );
                for ((a, b), dst) in a_chunks
                    .iter()
                    .zip(b_chunks.iter())
                    .zip(dst_chunks.iter_mut())
                    .take(groups)
                {
                    let lo = load_u16_as_i32(simd, &a[..8]) - load_u16_as_i32(simd, &b[..8]);
                    let hi = load_u16_as_i32(simd, &a[8..]) - load_u16_as_i32(simd, &b[8..]);
                    lo.store_slice(&mut dst[..8]);
                    hi.store_slice(&mut dst[8..]);
                }
            }
        }
    }
}

/// The SATD tile side for `dims`: 8 when both sides allow it, else 4.
pub(super) fn satd_tile(dims: BlockDims) -> usize {
    if dims.width() >= 8 && dims.height() >= 8 {
        8
    } else {
        4
    }
}

/// The top-left sample offset of every SATD tile in a strided block.
fn tile_origins(dims: BlockDims, tile: usize) -> impl Iterator<Item = (usize, usize)> {
    (0..dims.height())
        .step_by(tile)
        .flat_map(move |y| (0..dims.width()).step_by(tile).map(move |x| (y, x)))
}

#[cfg(test)]
pub(super) fn satd_scalar(
    src: &[u16],
    src_stride: usize,
    pred: &[u16],
    pred_stride: usize,
    dims: BlockDims,
) -> u64 {
    let tile = satd_tile(dims);
    let mut total = 0u64;
    for (y, x) in tile_origins(dims, tile) {
        let mut d = [0i32; 64];
        for (i, row) in d.chunks_exact_mut(tile).take(tile).enumerate() {
            let a = src.get((y + i) * src_stride + x..).unwrap_or_default();
            let b = pred.get((y + i) * pred_stride + x..).unwrap_or_default();
            for (j, slot) in row.iter_mut().enumerate() {
                let sample = |s: &[u16]| i32::from(s.get(j).copied().unwrap_or(0));
                *slot = sample(a) - sample(b);
            }
        }
        let d = &mut d[..tile * tile];
        for row in d.chunks_exact_mut(tile) {
            hadamard_scalar(row, 1);
        }
        for column in 0..tile {
            hadamard_scalar(&mut d[column..], tile);
        }
        total += d.iter().map(|c| u64::from(c.unsigned_abs())).sum::<u64>();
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

pub(super) fn satd_simd(
    src: &[u16],
    src_stride: usize,
    pred: &[u16],
    pred_stride: usize,
    dims: BlockDims,
) -> u64 {
    if satd_tile(dims) == 8
        && let Some(sum) = splot_recon::encode_v4::distortion::satd_8x8_block_v4(
            crate::simd_backend(),
            src,
            src_stride,
            pred,
            pred_stride,
            dims.width(),
            dims.height(),
        )
    {
        return sum;
    }
    super::encode_simd!(simd => {
        satd_kernel(simd, src, src_stride, pred, pred_stride, dims)
    })
}

/// Each 128-bit half holds an independent 8×8 tile. Interleave within
/// each tile so that the same horizontal butterfly works for both.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn paired_satd<S: Simd>(
    t: S,
    (src, src_stride): (&[u16], usize),
    (pred, pred_stride): (&[u16], usize),
    (width, height): (usize, usize),
) -> Option<u64> {
    let mut bits = u16x16::splat(t, 0);
    let mut acc = i32x8::splat(t, 0);
    let mut diff = |s: u16x16<S>, p: u16x16<S>| {
        bits |= s | p;
        (s - p).cast_signed()
    };
    let mut add = |mut rows: [i16x16<S>; 8]| {
        splot_core::in_scope!(t, {
            hadamard_columns(&mut rows);
            for &[lo, hi] in rows.as_chunks::<2>().0 {
                let pairs = hadamard_pair::<S, _, 8>(lo, hi, |a, b| {
                    let (a0, a1) = a.split();
                    let (b0, b1) = b.split();
                    let (lo0, hi0) = a0.interleave(b0);
                    let (lo1, hi1) = a1.interleave(b1);
                    (lo0.combine(lo1), hi0.combine(hi1))
                });
                acc += pairs.pairwise_widening_add();
            }
        });
    };
    if width >= 16 {
        for y in (0..height).step_by(8) {
            let slices = core::array::from_fn::<_, 8, _>(|i| {
                let s = (y + i) * src_stride;
                let p = (y + i) * pred_stride;
                (
                    src[s..s + width].as_chunks::<16>().0,
                    pred[p..p + width].as_chunks::<16>().0,
                )
            });
            for x in 0..width / 16 {
                add(slices
                    .map(|(s, p)| diff(u16x16::load_array(t, s[x]), u16x16::load_array(t, p[x]))));
            }
        }
    } else {
        for y in (0..height).step_by(16) {
            add(core::array::from_fn(|i| {
                let load = |a: &[u16], s| {
                    let strip = &a[(y + i) * s..(y + i + 8) * s + 8];
                    let first = u16x8::from_slice(t, &strip[..8]);
                    first.combine(u16x8::from_slice(t, &strip[strip.len() - 8..]))
                };
                diff(load(src, src_stride), load(pred, pred_stride))
            }));
        }
    }
    bits.simd_le(1023)
        .all_true()
        .then(|| 2 * acc.reduce_sum() as u64)
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn satd_kernel<S: Simd>(
    simd: S,
    src: &[u16],
    src_stride: usize,
    pred: &[u16],
    pred_stride: usize,
    dims: BlockDims,
) -> u64 {
    let tile_at = |y: usize, x: usize| {
        let a = (
            src.get(y * src_stride + x..).unwrap_or_default(),
            src_stride,
        );
        let b = (
            pred.get(y * pred_stride + x..).unwrap_or_default(),
            pred_stride,
        );
        (a, b)
    };
    let mut total = 0u64;
    if satd_tile(dims) == 4 {
        for (y, x) in tile_origins(dims, 4) {
            let (a, b) = tile_at(y, x);
            total += wide_satd::<S, i32x4<S>, 4>(simd, a, b);
        }
        return total;
    }
    let (width, height) = (dims.width(), dims.height());
    if S::i16s::LEN >= 16
        && (width >= 16 || height >= 16)
        && src_stride >= width
        && pred_stride >= width
        && let (Some(s), Some(p)) = (
            src.get(..(height - 1) * src_stride + width),
            pred.get(..(height - 1) * pred_stride + width),
        )
        && let Some(sum) = paired_satd(simd, (s, src_stride), (p, pred_stride), (width, height))
    {
        return sum;
    }
    for (y, x) in tile_origins(dims, 8) {
        let (a, b) = tile_at(y, x);
        total += if let (Some(src), Some(pred)) = (
            a.0.get(..7 * src_stride + 8),
            b.0.get(..7 * pred_stride + 8),
        ) {
            satd8x8_kernel(simd, (src, src_stride), (pred, pred_stride))
        } else {
            wide_satd::<S, i32x8<S>, 8>(simd, a, b)
        };
    }
    total
}

#[inline]
pub(crate) fn satd8x8((src, sa): (&[u8], usize), (pred, sb): (&[u8], usize)) -> u64 {
    let a = (&src[..7 * sa + 8], sa);
    let b = (&pred[..7 * sb + 8], sb);
    super::encode_simd!(simd => satd8x8_kernel(simd, a, b))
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
pub(crate) fn intra_costs(
    src: (&[u16], usize),
    above: &[u16],
    left: &[u16],
    dc: u16,
    fast: bool,
) -> [u32; 3] {
    #[expect(clippy::inline_always, reason = "retain SIMD target features")]
    #[inline(always)]
    fn accumulate<S: Simd, const N: usize>(
        t: S,
        (src, stride): (&[u16], usize),
        above: &[u16],
        left: &[u16],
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
        accumulate::<_, 8>(simd, src, above, left, dc, fast)
    } else {
        accumulate::<_, 4>(simd, src, above, left, dc, fast)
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

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn satd8x8_kernel<S: Simd, T: ReconSample>(
    simd: S,
    (src, sa): (&[T], usize),
    (pred, sb): (&[T], usize),
) -> u64 {
    let mut bits = u16x8::splat(simd, 0);
    let mut rows: [i16x8<S>; 8] = core::array::from_fn(|i| {
        let a = load8(simd, &src[i * sa..]);
        let b = load8(simd, &pred[i * sb..]);
        bits |= a | b;
        (a - b).cast_signed()
    });
    if let (Some(a), Some(b)) = (T::u16_slice(src), T::u16_slice(pred))
        && bits.simd_gt(1023).any_true()
    {
        return wide_satd::<S, i32x8<S>, 8>(simd, (a, sa), (b, sb));
    }
    hadamard_columns(&mut rows);
    satd_from_columns(simd, rows) as u64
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
fn wide_satd<S: Simd, V: SimdInt<S, Element = i32, Array = [i32; N]>, const N: usize>(
    simd: S,
    (src, sa): (&[u16], usize),
    (pred, sb): (&[u16], usize),
) -> u64 {
    let mut rows: [V; N] =
        if let (Some(a), Some(b)) = (src.get(..(N - 1) * sa + N), pred.get(..(N - 1) * sb + N)) {
            let load = |s: &[u16]| {
                if N == 8 {
                    return load_u16_as_i32(simd, s);
                }
                let a: u16x8<S> = u64x2::load_array(simd, pack_low_u16_8(&s[..N])).bitcast();
                let (lo, hi) = a.widen();
                lo.combine(hi).bitcast::<i32x8<S>>()
            };
            core::array::from_fn(|i| {
                let d = load(&a[i * sa..]) - load(&b[i * sb..]);
                V::from_slice(simd, &d.as_slice()[..N])
            })
        } else {
            short_tile_diffs::<S, V, N>(simd, (src, sa), (pred, sb))
        };
    hadamard_columns(&mut rows);
    let mut acc = V::splat(simd, 0);
    for &[lo, hi] in rows.as_chunks::<2>().0 {
        acc += hadamard_pair::<S, _, N>(lo, hi, SimdBase::interleave);
    }
    2 * u64::from(acc.reduce_sum() as u32)
}

#[inline]
fn short_tile_diffs<S: Simd, V: SimdBase<S, Element = i32, Array = [i32; N]>, const N: usize>(
    simd: S,
    (src, src_stride): (&[u16], usize),
    (pred, pred_stride): (&[u16], usize),
) -> [V; N] {
    let row = |s: &[u16], stride: usize, i: usize| -> i32x8<S> {
        let slice = s
            .get(i * stride..)
            .map_or(&[][..], |tail| &tail[..tail.len().min(N)]);
        let lanes: u16x8<S> = match slice.first_chunk::<8>() {
            Some(full) => u16x8::load_array_ref(simd, full),
            None => u64x2::load_array(simd, pack_low_u16_8(slice)).bitcast(),
        };
        let (lo, hi) = lanes.widen();
        lo.combine(hi).bitcast()
    };
    core::array::from_fn(|i| {
        let diff = row(src, src_stride, i) - row(pred, pred_stride, i);
        V::from_slice(simd, &diff.as_slice()[..N])
    })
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
