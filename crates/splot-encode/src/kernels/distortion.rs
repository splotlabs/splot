// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! SAD, SSE, and Hadamard SATD over strided sample blocks.
//!
//! The SIMD forms run one row at a time in 16 `u16` lanes, or 8 zero-padded
//! lanes for 4- and 8-wide rows. Every sum is exact integer arithmetic
//! that cannot overflow for `u16` inputs, so lane order does not change a
//! result: `|d| <= 65535` keeps a SAD lane of a 256x256 block below `2^28`
//! and its whole `u32` sum below `2^32` (`65536 * 65535`), `d * d` fits `u32`
//! before it widens into `u64` lanes, and an 8x8 Hadamard coefficient stays
//! below `64 * 65535`, so one tile's magnitudes also sum in `u32`.

use fearless_simd::{
    Bytes as _, Simd, SimdBase, SimdCombine as _, SimdFrom, SimdInt, SimdIntWiden as _,
    SimdWiden as _, i16x8, i32x4, i32x8, u16x8, u16x16, u32x8, u64x2, u64x4,
};

use splot_recon::ReconSample;

use super::motion::load8;
use super::{BlockDims, fresh_lanes, load_last_u16x16, load_u16_as_i32, pack_low_u16_8};

/// The first `dims.height()` rows of a strided block, each `dims.width()` wide.
#[cfg(test)]
fn rows(samples: &[u16], stride: usize, dims: BlockDims) -> impl Iterator<Item = &[u16]> {
    debug_assert!(stride >= dims.width());
    samples
        .chunks(stride.max(1))
        .take(dims.height())
        .filter_map(move |row| row.get(..dims.width()))
}

#[cfg(test)]
fn row_pairs<'a>(
    src: &'a [u16],
    src_stride: usize,
    pred: &'a [u16],
    pred_stride: usize,
    dims: BlockDims,
) -> impl Iterator<Item = (&'a [u16], &'a [u16])> {
    rows(src, src_stride, dims).zip(rows(pred, pred_stride, dims))
}

/// Calls `f` on the same row pairs as the scalar row walk, with one bounds check up
/// front: every row after the first is the tail of a `stride`-long exact chunk.
#[inline]
fn for_each_row_pair<'a>(
    src: &'a [u16],
    src_stride: usize,
    pred: &'a [u16],
    pred_stride: usize,
    dims: BlockDims,
    mut f: impl FnMut(&[u16], &[u16]),
) {
    let width = dims.width();
    let held = |len: usize, stride: usize| match len.checked_sub(width) {
        Some(spare) if stride >= width => spare / stride + 1,
        _ => 0,
    };
    let rows = held(src.len(), src_stride)
        .min(held(pred.len(), pred_stride))
        .min(dims.height());
    let Some(last) = rows.checked_sub(1) else {
        return;
    };
    let split = |samples: &'a [u16], stride: usize| {
        samples
            .get(..last * stride + width)
            .and_then(|block| block.split_at_checked(width))
    };
    let (Some((src_first, src_rest)), Some((pred_first, pred_rest))) =
        (split(src, src_stride), split(pred, pred_stride))
    else {
        return;
    };
    f(src_first, pred_first);
    let tail = |row: &[u16]| row.len().saturating_sub(width);
    let src_rest = src_rest.chunks_exact(src_stride.max(1));
    for (a, b) in src_rest.zip(pred_rest.chunks_exact(pred_stride.max(1))) {
        f(&a[tail(a)..], &b[tail(b)..]);
    }
}

#[cfg(test)]
pub(super) fn sad_scalar(
    src: &[u16],
    src_stride: usize,
    pred: &[u16],
    pred_stride: usize,
    dims: BlockDims,
) -> u32 {
    row_pairs(src, src_stride, pred, pred_stride, dims)
        .flat_map(|(a, b)| a.iter().zip(b))
        .map(|(&a, &b)| u32::from(a.abs_diff(b)))
        .sum()
}

#[cfg(test)]
pub(super) fn sse_row_scalar(a: &[u16], b: &[u16]) -> u64 {
    a.iter()
        .zip(b)
        .map(|(&a, &b)| u64::from(a.abs_diff(b)).pow(2))
        .sum()
}

/// Calls `f` with the `|a - b|` of each 16-sample group of a row pair as two
/// 8-lane halves, or of a row of at most 8 samples zero-padded to 8 lanes.
#[inline]
fn row_abs_diff<S: Simd>(simd: S, a: &[u16], b: &[u16], mut f: impl FnMut(u32x8<S>)) {
    if a.len() <= 8 && b.len() <= 8 {
        let load = |row: &[u16]| match row.first_chunk::<8>() {
            Some(full) => u16x8::load_array_ref(simd, full),
            None => u64x2::load_array(simd, pack_low_u16_8(row)).bitcast(),
        };
        let (a, b) = (load(a), load(b));
        let (lo, hi) = (a.max(b) - a.min(b)).widen();
        f(lo.combine(hi));
        return;
    }
    for (a, b) in a.as_chunks::<16>().0.iter().zip(b.as_chunks::<16>().0) {
        let (a, b) = (u16x16::simd_from(simd, *a), u16x16::simd_from(simd, *b));
        let (lo, hi) = (a.max(b) - a.min(b)).widen();
        f(lo);
        f(hi);
    }
}

/// Adds the squares of `d` to `acc`; a square of a `u16` difference fits `u32`.
#[inline]
pub(super) fn add_squares<S: Simd>(acc: &mut u64x4<S>, d: u32x8<S>) {
    *acc += (d * d).pairwise_widening_add();
}

/// [`sse_row_scalar`] in 16 lanes; a final group adds only its fresh lanes.
pub(super) fn sse_row_simd(a: &[u16], b: &[u16]) -> u64 {
    super::encode_simd!(simd => sse_row_kernel(simd, a, b))
}

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    /// Sums eight `u32` lanes into `u64`.
    #[inline]
    fn reduce_u32x8_avx2(_t: Avx2, v: core::arch::x86_64::__m256i) -> u64 {
        use core::arch::x86_64::*;
        let lo = _mm256_cvtepu32_epi64(_mm256_castsi256_si128(v));
        let hi = _mm256_cvtepu32_epi64(_mm256_extracti128_si256::<1>(v));
        let sum = _mm256_add_epi64(lo, hi);
        let top = _mm256_extracti128_si256::<1>(sum);
        let pair = _mm_add_epi64(_mm256_castsi256_si128(sum), top);
        let hi64 = _mm_unpackhi_epi64(pair, pair);
        _mm_cvtsi128_si64(_mm_add_epi64(pair, hi64)) as u64
    }
);

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    /// AVX2 `vpmaddwd` SSE fast path for 8/10-bit row slices; returns `None` if any sample exceeds 1023.
    #[inline]
    fn sse_row_avx2_10b(t: Avx2, a: &[u16], b: &[u16]) -> Option<u64> {
        use core::arch::x86_64::*;
        let len = a.len();
        let mut or_bits = _mm256_setzero_si256();
        let mut acc32 = _mm256_setzero_si256();
        let mut total = 0u64;
        let mut x = 0;
        let mut batch = 0usize;
        while x + 16 <= len {
            let va: __m256i = u16x16::from_slice(t, &a[x..x + 16]).into();
            let vb: __m256i = u16x16::from_slice(t, &b[x..x + 16]).into();
            or_bits = _mm256_or_si256(or_bits, _mm256_or_si256(va, vb));
            let d = _mm256_sub_epi16(va, vb);
            acc32 = _mm256_add_epi32(acc32, _mm256_madd_epi16(d, d));
            x += 16;
            batch += 1;
            if batch == 16 {
                total += reduce_u32x8_avx2(t, acc32);
                acc32 = _mm256_setzero_si256();
                batch = 0;
            }
        }
        let fresh = len % 16;
        if fresh != 0 {
            let (va, vb) = if len >= 16 {
                let at = len - 16;
                (
                    u16x16::from_slice(t, &a[at..len]),
                    u16x16::from_slice(t, &b[at..len]),
                )
            } else {
                (load_last_u16x16(t, a), load_last_u16x16(t, b))
            };
            let mask: __m256i = u16x16::load_array(t, fresh_lanes(fresh)).into();
            let va = _mm256_and_si256(va.into(), mask);
            let vb = _mm256_and_si256(vb.into(), mask);
            or_bits = _mm256_or_si256(or_bits, _mm256_or_si256(va, vb));
            let d = _mm256_sub_epi16(va, vb);
            acc32 = _mm256_add_epi32(acc32, _mm256_madd_epi16(d, d));
        }
        if _mm256_testz_si256(or_bits, _mm256_set1_epi16(!0x03ffu16 as i16)) == 0 {
            return None;
        }
        Some(total + reduce_u32x8_avx2(t, acc32))
    }
);

#[inline]
fn sse_row_kernel<S: Simd>(simd: S, a: &[u16], b: &[u16]) -> u64 {
    let len = a.len().min(b.len());
    let (a, b) = (&a[..len], &b[..len]);
    #[cfg(target_arch = "x86_64")]
    if let Some(t) = simd.level().as_avx2()
        && let Some(sum) = sse_row_avx2_10b(t, a, b)
    {
        return sum;
    }
    let mut acc = u64x4::splat(simd, 0);
    let mut accumulate = |d: u32x8<S>| {
        #[cfg(target_arch = "x86_64")]
        if let Some(t) = simd.level().as_avx2() {
            use core::arch::x86_64::*;
            use fearless_simd::SimdInto;
            fearless_simd::kernel!(
                /// Each multiply widens the even lanes. Shift the odd lanes down for the second product.
                #[inline]
                fn square_pairs(_t: Avx2, d: __m256i) -> __m256i {
                    let odd = _mm256_srli_epi64::<32>(d);
                    _mm256_add_epi64(_mm256_mul_epu32(d, d), _mm256_mul_epu32(odd, odd))
                }
            );
            let sum: u64x4<S> = square_pairs(t, d.into()).simd_into(simd);
            acc += sum;
            return;
        }
        add_squares(&mut acc, d);
    };
    let mut x = 0;
    while x + 16 <= len {
        let va = u16x16::from_slice(simd, &a[x..x + 16]);
        let vb = u16x16::from_slice(simd, &b[x..x + 16]);
        let (lo, hi) = (va.max(vb) - va.min(vb)).widen();
        accumulate(lo);
        accumulate(hi);
        x += 16;
    }
    let fresh = len % 16;
    if fresh != 0 {
        let (va, vb) = if len >= 16 {
            let at = len - 16;
            (
                u16x16::from_slice(simd, &a[at..len]),
                u16x16::from_slice(simd, &b[at..len]),
            )
        } else {
            (load_last_u16x16(simd, a), load_last_u16x16(simd, b))
        };
        let mask = u16x16::load_array(simd, fresh_lanes(fresh));
        let (lo, hi) = ((va.max(vb) - va.min(vb)) & mask).widen();
        accumulate(lo);
        accumulate(hi);
    }
    acc.reduce_sum()
}

#[cfg(test)]
pub(super) fn sse_scalar(
    src: &[u16],
    src_stride: usize,
    pred: &[u16],
    pred_stride: usize,
    dims: BlockDims,
) -> u64 {
    row_pairs(src, src_stride, pred, pred_stride, dims)
        .flat_map(|(a, b)| a.iter().zip(b))
        .map(|(&a, &b)| {
            let d = u64::from(a.abs_diff(b));
            d * d
        })
        .sum()
}

macro_rules! register_block_reduction {
    ($method:ident, $entry:ident, $kernel:ident, $register:ident: $result:ty, $packed:ident, $rows:ident) => {
        pub(super) fn $entry(
            src: &[u16],
            src_stride: usize,
            pred: &[u16],
            pred_stride: usize,
            dims: BlockDims,
        ) -> $result {
            super::encode_simd!(token => {
                $kernel(token, src, src_stride, pred, pred_stride, dims)
            })
        }

        #[inline]
        fn $kernel<S: Simd>(
            token: S,
            src: &[u16],
            src_stride: usize,
            pred: &[u16],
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
fn block_4x4(samples: &[u16], stride: usize) -> Option<[&[u16; 4]; 4]> {
    if stride < 4 {
        return None;
    }
    let row = |offset: usize| samples.get(offset..)?.first_chunk::<4>();
    Some([
        row(0)?,
        row(stride)?,
        row(stride.checked_mul(2)?)?,
        row(stride.checked_mul(3)?)?,
    ])
}

type PackedBlocks<'a> = [[&'a [u16; 4]; 4]; 2];

#[inline]
fn blocks_4x4<'a>(
    src: &'a [u16],
    src_stride: usize,
    pred: &'a [u16],
    pred_stride: usize,
    dims: BlockDims,
) -> Option<PackedBlocks<'a>> {
    if dims.width() != 4 || dims.height() != 4 {
        return None;
    }
    Some([block_4x4(src, src_stride)?, block_4x4(pred, pred_stride)?])
}

#[inline]
fn diff_4x4<S: Simd>(simd: S, blocks: PackedBlocks<'_>) -> (u32x8<S>, u32x8<S>) {
    let [a, b] = blocks.map(|rows| rows.map(|&row| row));
    let a = u16x16::from_slice(simd, a.as_flattened());
    let b = u16x16::from_slice(simd, b.as_flattened());
    (a.max(b) - a.min(b)).widen()
}

#[inline]
fn sad_packed_4x4<S: Simd>(simd: S, blocks: PackedBlocks<'_>) -> u32 {
    let (lo, hi) = diff_4x4(simd, blocks);
    (lo + hi).reduce_sum()
}

#[inline]
fn sad_rows<S: Simd>(
    simd: S,
    src: &[u16],
    src_stride: usize,
    pred: &[u16],
    pred_stride: usize,
    dims: BlockDims,
) -> u32 {
    let (width, height) = (dims.width(), dims.height());
    if let Some(sum) = splot_recon::encode_v4::distortion::sad_u16_v4(
        crate::kernel_selection(),
        src,
        src_stride,
        pred,
        pred_stride,
        width,
        height,
    ) {
        return sum;
    }
    if src_stride >= width
        && pred_stride >= width
        && let (Some(src), Some(pred)) = (
            src.get(..(height - 1) * src_stride + width),
            pred.get(..(height - 1) * pred_stride + width),
        )
    {
        #[cfg(target_arch = "aarch64")]
        if width.is_multiple_of(8)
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
            let mut acc = u32x8::splat(simd, 0);
            for y in 0..height {
                let a = u16x8::from_slice(simd, &src[y * src_stride..y * src_stride + 8]);
                let b = u16x8::from_slice(simd, &pred[y * pred_stride..y * pred_stride + 8]);
                let (lo, hi) = (a.max(b) - a.min(b)).widen();
                acc += lo.combine(hi);
            }
            return acc.reduce_sum();
        }
        if width.is_multiple_of(16) {
            let mut acc = u32x8::splat(simd, 0);
            for y in 0..height {
                let a = &src[y * src_stride..y * src_stride + width];
                let b = &pred[y * pred_stride..y * pred_stride + width];
                for (ca, cb) in a.as_chunks::<16>().0.iter().zip(b.as_chunks::<16>().0) {
                    let va = u16x16::simd_from(simd, *ca);
                    let vb = u16x16::simd_from(simd, *cb);
                    let (lo, hi) = (va.max(vb) - va.min(vb)).widen();
                    acc += lo + hi;
                }
            }
            return acc.reduce_sum();
        }
    }
    let mut acc = u32x8::splat(simd, 0);
    for_each_row_pair(src, src_stride, pred, pred_stride, dims, |a, b| {
        row_abs_diff(simd, a, b, |d| acc += d);
    });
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
            crate::kernel_selection(),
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

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    /// AVX2 `vpmaddwd` SSE fast path for strided 8/10-bit blocks; returns `None` if any sample exceeds 1023.
    #[inline]
    fn sse_rows_avx2_10b(
        t: Avx2,
        src: &[u16],
        src_stride: usize,
        pred: &[u16],
        pred_stride: usize,
        width: usize,
        height: usize,
    ) -> Option<u64> {
        use core::arch::x86_64::*;
        let mut or_bits = _mm256_setzero_si256();
        let mut total = 0u64;
        if width.is_multiple_of(16) {
            let mut acc32 = _mm256_setzero_si256();
            let mut batch = 0usize;
            for y in 0..height {
                let a = &src[y * src_stride..y * src_stride + width];
                let b = &pred[y * pred_stride..y * pred_stride + width];
                let mut x = 0;
                while x + 16 <= width {
                    let va: __m256i = u16x16::from_slice(t, &a[x..x + 16]).into();
                    let vb: __m256i = u16x16::from_slice(t, &b[x..x + 16]).into();
                    or_bits = _mm256_or_si256(or_bits, _mm256_or_si256(va, vb));
                    let d = _mm256_sub_epi16(va, vb);
                    acc32 = _mm256_add_epi32(acc32, _mm256_madd_epi16(d, d));
                    x += 16;
                    batch += 1;
                    if batch == 16 {
                        total += reduce_u32x8_avx2(t, acc32);
                        acc32 = _mm256_setzero_si256();
                        batch = 0;
                    }
                }
            }
            if _mm256_testz_si256(or_bits, _mm256_set1_epi16(!0x03ffu16 as i16)) == 0 {
                return None;
            }
            return Some(total + reduce_u32x8_avx2(t, acc32));
        }
        if width == 8 {
            let mut acc32 = _mm256_setzero_si256();
            let mut y = 0;
            let mut batch = 0usize;
            while y + 2 <= height {
                let a0: __m128i =
                    u16x8::from_slice(t, &src[y * src_stride..y * src_stride + 8]).into();
                let a1: __m128i =
                    u16x8::from_slice(t, &src[(y + 1) * src_stride..(y + 1) * src_stride + 8])
                        .into();
                let b0: __m128i =
                    u16x8::from_slice(t, &pred[y * pred_stride..y * pred_stride + 8]).into();
                let b1: __m128i =
                    u16x8::from_slice(t, &pred[(y + 1) * pred_stride..(y + 1) * pred_stride + 8])
                        .into();
                let va = _mm256_set_m128i(a1, a0);
                let vb = _mm256_set_m128i(b1, b0);
                or_bits = _mm256_or_si256(or_bits, _mm256_or_si256(va, vb));
                let d = _mm256_sub_epi16(va, vb);
                acc32 = _mm256_add_epi32(acc32, _mm256_madd_epi16(d, d));
                y += 2;
                batch += 1;
                if batch == 16 {
                    total += reduce_u32x8_avx2(t, acc32);
                    acc32 = _mm256_setzero_si256();
                    batch = 0;
                }
            }
            if y < height {
                let a0: __m128i =
                    u16x8::from_slice(t, &src[y * src_stride..y * src_stride + 8]).into();
                let b0: __m128i =
                    u16x8::from_slice(t, &pred[y * pred_stride..y * pred_stride + 8]).into();
                let va = _mm256_zextsi128_si256(a0);
                let vb = _mm256_zextsi128_si256(b0);
                or_bits = _mm256_or_si256(or_bits, _mm256_or_si256(va, vb));
                let d = _mm256_sub_epi16(va, vb);
                acc32 = _mm256_add_epi32(acc32, _mm256_madd_epi16(d, d));
            }
            if _mm256_testz_si256(or_bits, _mm256_set1_epi16(!0x03ffu16 as i16)) == 0 {
                return None;
            }
            return Some(total + reduce_u32x8_avx2(t, acc32));
        }
        None
    }
);

#[inline]
fn sse_packed_4x4<S: Simd>(simd: S, blocks: PackedBlocks<'_>) -> u64 {
    #[cfg(target_arch = "x86_64")]
    if let Some(t) = simd.level().as_avx2() {
        use core::arch::x86_64::*;
        fearless_simd::kernel!(
            /// Single-YMM `vpmaddwd` SSE for 4x4 8/10-bit blocks.
            #[inline]
            fn sse_4x4_avx2(t: Avx2, a: &[u16], b: &[u16]) -> Option<u64> {
                let va: __m256i = u16x16::from_slice(t, a).into();
                let vb: __m256i = u16x16::from_slice(t, b).into();
                if _mm256_testz_si256(
                    _mm256_or_si256(va, vb),
                    _mm256_set1_epi16(!0x03ffu16 as i16),
                ) == 0
                {
                    return None;
                }
                let d = _mm256_sub_epi16(va, vb);
                Some(reduce_u32x8_avx2(t, _mm256_madd_epi16(d, d)))
            }
        );
        let [a, b] = blocks.map(|rows| rows.map(|&row| row));
        if let Some(sum) = sse_4x4_avx2(t, a.as_flattened(), b.as_flattened()) {
            return sum;
        }
    }
    let (lo, hi) = diff_4x4(simd, blocks);
    let mut sum = u64x4::splat(simd, 0);
    add_squares(&mut sum, lo);
    add_squares(&mut sum, hi);
    sum.reduce_sum()
}

#[inline]
fn sse_rows<S: Simd>(
    simd: S,
    src: &[u16],
    src_stride: usize,
    pred: &[u16],
    pred_stride: usize,
    dims: BlockDims,
) -> u64 {
    #[cfg(target_arch = "x86_64")]
    if let Some(t) = simd.level().as_avx2() {
        let (width, height) = (dims.width(), dims.height());
        if (width == 8 || width.is_multiple_of(16))
            && src_stride >= width
            && pred_stride >= width
            && let (Some(s), Some(p)) = (
                src.get(..(height - 1) * src_stride + width),
                pred.get(..(height - 1) * pred_stride + width),
            )
            && let Some(sum) = sse_rows_avx2_10b(t, s, src_stride, p, pred_stride, width, height)
        {
            return sum;
        }
    }
    let mut acc = u64x4::splat(simd, 0);
    for_each_row_pair(src, src_stride, pred, pred_stride, dims, |a, b| {
        row_abs_diff(simd, a, b, |d| add_squares(&mut acc, d));
    });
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
        crate::kernel_selection(),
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
            crate::kernel_selection(),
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

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    /// Runs 8x8 Hadamard on two tiles packed into one YMM and returns pairwise `u32` magnitude sums.
    #[inline]
    fn hadamard_pair_avx2(
        _t: Avx2,
        v: [core::arch::x86_64::__m256i; 8],
    ) -> core::arch::x86_64::__m256i {
        use core::arch::x86_64::*;
        let mut v = v;
        let mask16 = _mm256_set1_epi32(0xffff);
        for k in (0..8).step_by(2) {
            let (x, y) = (v[k], v[k + 1]);
            v[k] = _mm256_add_epi16(x, y);
            v[k + 1] = _mm256_sub_epi16(x, y);
        }
        for base in (0..8).step_by(4) {
            for k in base..base + 2 {
                let (x, y) = (v[k], v[k + 2]);
                v[k] = _mm256_add_epi16(x, y);
                v[k + 2] = _mm256_sub_epi16(x, y);
            }
        }
        for k in 0..4 {
            let (x, y) = (v[k], v[k + 4]);
            v[k] = _mm256_add_epi16(x, y);
            v[k + 4] = _mm256_sub_epi16(x, y);
        }
        let t0 = _mm256_unpacklo_epi16(v[0], v[1]);
        let t1 = _mm256_unpackhi_epi16(v[0], v[1]);
        let t2 = _mm256_unpacklo_epi16(v[2], v[3]);
        let t3 = _mm256_unpackhi_epi16(v[2], v[3]);
        let t4 = _mm256_unpacklo_epi16(v[4], v[5]);
        let t5 = _mm256_unpackhi_epi16(v[4], v[5]);
        let t6 = _mm256_unpacklo_epi16(v[6], v[7]);
        let t7 = _mm256_unpackhi_epi16(v[6], v[7]);

        let s0 = _mm256_unpacklo_epi32(t0, t2);
        let s1 = _mm256_unpackhi_epi32(t0, t2);
        let s2 = _mm256_unpacklo_epi32(t1, t3);
        let s3 = _mm256_unpackhi_epi32(t1, t3);
        let s4 = _mm256_unpacklo_epi32(t4, t6);
        let s5 = _mm256_unpackhi_epi32(t4, t6);
        let s6 = _mm256_unpacklo_epi32(t5, t7);
        let s7 = _mm256_unpackhi_epi32(t5, t7);

        v[0] = _mm256_unpacklo_epi64(s0, s4);
        v[1] = _mm256_unpackhi_epi64(s0, s4);
        v[2] = _mm256_unpacklo_epi64(s1, s5);
        v[3] = _mm256_unpackhi_epi64(s1, s5);
        v[4] = _mm256_unpacklo_epi64(s2, s6);
        v[5] = _mm256_unpackhi_epi64(s2, s6);
        v[6] = _mm256_unpacklo_epi64(s3, s7);
        v[7] = _mm256_unpackhi_epi64(s3, s7);

        for k in (0..8).step_by(2) {
            let (x, y) = (v[k], v[k + 1]);
            v[k] = _mm256_add_epi16(x, y);
            v[k + 1] = _mm256_sub_epi16(x, y);
        }
        for base in (0..8).step_by(4) {
            for k in base..base + 2 {
                let (x, y) = (v[k], v[k + 2]);
                v[k] = _mm256_add_epi16(x, y);
                v[k + 2] = _mm256_sub_epi16(x, y);
            }
        }
        let m0 = _mm256_max_epi16(_mm256_abs_epi16(v[0]), _mm256_abs_epi16(v[4]));
        let m1 = _mm256_max_epi16(_mm256_abs_epi16(v[1]), _mm256_abs_epi16(v[5]));
        let m2 = _mm256_max_epi16(_mm256_abs_epi16(v[2]), _mm256_abs_epi16(v[6]));
        let m3 = _mm256_max_epi16(_mm256_abs_epi16(v[3]), _mm256_abs_epi16(v[7]));
        let s01 = _mm256_add_epi16(m0, m1);
        let s23 = _mm256_add_epi16(m2, m3);
        let sum01 = _mm256_add_epi32(_mm256_and_si256(s01, mask16), _mm256_srli_epi32::<16>(s01));
        let sum23 = _mm256_add_epi32(_mm256_and_si256(s23, mask16), _mm256_srli_epi32::<16>(s23));
        _mm256_add_epi32(sum01, sum23)
    }
);

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    /// 256-bit 2-tile 8x8 Hadamard SATD for 8/10-bit samples; returns `None` if any sample exceeds 1023.
    #[inline]
    fn satd_8x8_block_avx2_10b(
        t: Avx2,
        src: &[u16],
        src_stride: usize,
        pred: &[u16],
        pred_stride: usize,
        width: usize,
        height: usize,
    ) -> Option<u64> {
        use core::arch::x86_64::*;
        let mut or_bits = _mm256_setzero_si256();
        let mut acc32 = _mm256_setzero_si256();
        let zero = _mm256_setzero_si256();

        if width.is_multiple_of(16) {
            for y in (0..height).step_by(8) {
                for x in (0..width).step_by(16) {
                    let mut v = [zero; 8];
                    for (i, slot) in v.iter_mut().enumerate() {
                        let a: __m256i = u16x16::from_slice(
                            t,
                            &src[(y + i) * src_stride + x..(y + i) * src_stride + x + 16],
                        )
                        .into();
                        let b: __m256i = u16x16::from_slice(
                            t,
                            &pred[(y + i) * pred_stride + x..(y + i) * pred_stride + x + 16],
                        )
                        .into();
                        or_bits = _mm256_or_si256(or_bits, _mm256_or_si256(a, b));
                        *slot = _mm256_sub_epi16(a, b);
                    }
                    acc32 = _mm256_add_epi32(acc32, hadamard_pair_avx2(t, v));
                }
            }
        } else if width == 8 && height.is_multiple_of(16) {
            for y in (0..height).step_by(16) {
                let mut v = [zero; 8];
                for (i, slot) in v.iter_mut().enumerate() {
                    let a0: __m128i =
                        u16x8::from_slice(t, &src[(y + i) * src_stride..(y + i) * src_stride + 8])
                            .into();
                    let a1: __m128i = u16x8::from_slice(
                        t,
                        &src[(y + 8 + i) * src_stride..(y + 8 + i) * src_stride + 8],
                    )
                    .into();
                    let b0: __m128i = u16x8::from_slice(
                        t,
                        &pred[(y + i) * pred_stride..(y + i) * pred_stride + 8],
                    )
                    .into();
                    let b1: __m128i = u16x8::from_slice(
                        t,
                        &pred[(y + 8 + i) * pred_stride..(y + 8 + i) * pred_stride + 8],
                    )
                    .into();
                    let a = _mm256_set_m128i(a1, a0);
                    let b = _mm256_set_m128i(b1, b0);
                    or_bits = _mm256_or_si256(or_bits, _mm256_or_si256(a, b));
                    *slot = _mm256_sub_epi16(a, b);
                }
                acc32 = _mm256_add_epi32(acc32, hadamard_pair_avx2(t, v));
            }
        } else {
            return None;
        }
        if _mm256_testz_si256(or_bits, _mm256_set1_epi16(!0x03ffu16 as i16)) == 0 {
            return None;
        }
        Some(2 * reduce_u32x8_avx2(t, acc32))
    }
);

#[inline]
fn satd_kernel<S: Simd>(
    simd: S,
    src: &[u16],
    src_stride: usize,
    pred: &[u16],
    pred_stride: usize,
    dims: BlockDims,
) -> u64 {
    let tile = satd_tile(dims);
    #[cfg(target_arch = "x86_64")]
    if tile == 8
        && let Some(t) = simd.level().as_avx2()
    {
        let (width, height) = (dims.width(), dims.height());
        if (width.is_multiple_of(16) || (width == 8 && height.is_multiple_of(16)))
            && src_stride >= width
            && pred_stride >= width
            && let (Some(s), Some(p)) = (
                src.get(..(height - 1) * src_stride + width),
                pred.get(..(height - 1) * pred_stride + width),
            )
            && let Some(sum) =
                satd_8x8_block_avx2_10b(t, s, src_stride, p, pred_stride, width, height)
        {
            return sum;
        }
    }
    let mut total = 0u64;
    for (y, x) in tile_origins(dims, tile) {
        let a = (
            src.get(y * src_stride + x..).unwrap_or_default(),
            src_stride,
        );
        let b = (
            pred.get(y * pred_stride + x..).unwrap_or_default(),
            pred_stride,
        );
        total += if tile == 4 {
            row_hadamard_magnitudes(simd, column_hadamard_4(simd, a, b))
        } else if let (Some(src), Some(pred)) = (
            a.0.get(..7 * src_stride + 8),
            b.0.get(..7 * pred_stride + 8),
        ) {
            satd8x8_kernel(simd, (src, src_stride), (pred, pred_stride))
        } else {
            row_hadamard_magnitudes(simd, column_hadamard_8(simd, a, b))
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

#[inline]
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
        && (bits & u16x8::splat(simd, !0x03FFu16)).reduce_max() != 0
    {
        return row_hadamard_magnitudes(simd, column_hadamard_8(simd, (a, sa), (b, sb)));
    }
    hadamard_columns(&mut rows);
    let mut acc = u32x8::splat(simd, 0);
    for &[mut lo, mut hi] in rows.as_chunks::<2>().0 {
        for _ in 1..3 {
            let (even, odd) = (lo.unzip_low(hi), lo.unzip_high(hi));
            (lo, hi) = (even + odd, even - odd);
        }
        let (lo, hi) = (
            lo.abs().bitcast::<u16x8<S>>(),
            hi.abs().bitcast::<u16x8<S>>(),
        );
        let (mlo, mhi) = lo.unzip_low(hi).max(lo.unzip_high(hi)).widen();
        acc += mlo.combine(mhi);
    }
    2 * u64::from(acc.reduce_sum())
}

/// Sum the magnitudes of the row Hadamard transforms two rows at a time.
/// Each stage pairs even and odd lanes within a row. The last butterfly
/// contributes `|x + y| + |x - y| = 2 * max(|x|, |y|)`, so we can double
/// the sum once per tile.
#[inline]
fn row_hadamard_magnitudes<S: Simd, V: SimdBase<S, Element = i32>, const N: usize>(
    simd: S,
    rows: [V; N],
) -> u64 {
    let mut acc = V::splat(simd, 0);
    for &[mut lo, mut hi] in rows.as_chunks::<2>().0 {
        for _ in 1..N.trailing_zeros() {
            let (even, odd) = (lo.unzip_low(hi), lo.unzip_high(hi));
            (lo, hi) = (even + odd, even - odd);
        }
        let (lo, hi) = (lo.abs(), hi.abs());
        acc += lo.unzip_low(hi).max(lo.unzip_high(hi));
    }
    2 * u64::from(acc.reduce_sum() as u32)
}

#[inline]
fn column_hadamard_8<S: Simd>(
    simd: S,
    (src, src_stride): (&[u16], usize),
    (pred, pred_stride): (&[u16], usize),
) -> [i32x8<S>; 8] {
    let mut v = if let (Some(a), Some(b)) = (
        src.get(..7 * src_stride + 8),
        pred.get(..7 * pred_stride + 8),
    ) {
        core::array::from_fn(|i| {
            load_u16_as_i32(simd, &a[i * src_stride..])
                - load_u16_as_i32(simd, &b[i * pred_stride..])
        })
    } else {
        short_tile_diffs::<S, i32x8<S>, 8>(simd, (src, src_stride), (pred, pred_stride))
    };
    hadamard_columns(&mut v);
    v
}

#[inline]
fn column_hadamard_4<S: Simd>(
    simd: S,
    (src, src_stride): (&[u16], usize),
    (pred, pred_stride): (&[u16], usize),
) -> [i32x4<S>; 4] {
    let mut v = if let (Some(a), Some(b)) = (
        src.get(..3 * src_stride + 4),
        pred.get(..3 * pred_stride + 4),
    ) {
        let pair = |slice: &[u16], stride: usize, row: usize| {
            let mut packed = [0u16; 8];
            packed[..4].copy_from_slice(&slice[row * stride..row * stride + 4]);
            packed[4..].copy_from_slice(&slice[(row + 1) * stride..(row + 1) * stride + 4]);
            let (lo, hi) = u16x8::load_array_ref(simd, &packed).widen();
            (lo.bitcast::<i32x4<S>>(), hi.bitcast::<i32x4<S>>())
        };
        let (a0, a1) = pair(a, src_stride, 0);
        let (a2, a3) = pair(a, src_stride, 2);
        let (b0, b1) = pair(b, pred_stride, 0);
        let (b2, b3) = pair(b, pred_stride, 2);
        [a0 - b0, a1 - b1, a2 - b2, a3 - b3]
    } else {
        short_tile_diffs::<S, i32x4<S>, 4>(simd, (src, src_stride), (pred, pred_stride))
    };
    hadamard_columns(&mut v);
    v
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

#[inline]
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
