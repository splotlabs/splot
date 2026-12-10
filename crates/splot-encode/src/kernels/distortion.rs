// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! SAD, SSE, and Hadamard SATD over strided `u16` blocks.
//!
//! The SIMD forms run one row at a time in 16 `u16` lanes, or 8 zero-padded
//! lanes for 4- and 8-wide rows. Every sum is exact integer arithmetic
//! that cannot overflow for `u16` inputs, so lane order does not change a
//! result: `|d| <= 65535` keeps a SAD lane of a 256x256 block below `2^28`
//! and its whole `u32` sum below `2^32` (`65536 * 65535`), `d * d` fits `u32`
//! before it widens into `u64` lanes, and an 8x8 Hadamard coefficient stays
//! below `64 * 65535`, so one tile's magnitudes also sum in `u32`.

use fearless_simd::{
    Bytes as _, Level, Simd, SimdBase, SimdCombine as _, SimdFrom, SimdWiden as _, dispatch, i32x4,
    i32x8, u16x8, u16x16, u32x8, u64x2, u64x4,
};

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
    let (lo, hi) = (d * d).widen();
    *acc += lo + hi;
}

/// [`sse_row_scalar`] in 16 lanes; a final group adds only its fresh lanes.
pub(super) fn sse_row_simd(a: &[u16], b: &[u16]) -> u64 {
    dispatch!(Level::baseline(), simd => sse_row_kernel(simd, a, b))
}

#[inline]
fn sse_row_kernel<S: Simd>(simd: S, a: &[u16], b: &[u16]) -> u64 {
    let len = a.len().min(b.len());
    let (a, b) = (&a[..len], &b[..len]);
    let mut acc = u64x4::splat(simd, 0);
    let mut x = 0;
    while x + 16 <= len {
        let va = u16x16::from_slice(simd, &a[x..x + 16]);
        let vb = u16x16::from_slice(simd, &b[x..x + 16]);
        let (lo, hi) = (va.max(vb) - va.min(vb)).widen();
        add_squares(&mut acc, lo);
        add_squares(&mut acc, hi);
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
        add_squares(&mut acc, lo);
        add_squares(&mut acc, hi);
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
            dispatch!(Level::baseline(), token => {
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
                dispatch!(Level::baseline(), token => {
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
    dispatch!(Level::baseline(), simd => {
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
        dispatch!(Level::baseline(), token => {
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
fn sse_packed_4x4<S: Simd>(simd: S, blocks: PackedBlocks<'_>) -> u64 {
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
    dispatch!(Level::baseline(), simd => {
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
            let mut src_at = 0;
            let mut pred_at = 0;
            let mut out_at = 0;
            for _ in 0..rows {
                let a = load_u16_as_i32(simd, &src[src_at..src_at + 8]);
                let b = load_u16_as_i32(simd, &pred[pred_at..pred_at + 8]);
                (a - b).store_slice(&mut out[out_at..out_at + 8]);
                src_at += src_stride;
                pred_at += pred_stride;
                out_at += 8;
            }
        }
        _ => {
            let mut src_at = 0;
            let mut pred_at = 0;
            let mut out_at = 0;
            for _ in 0..rows {
                let (a_chunks, _) = src[src_at..src_at + width].as_chunks::<16>();
                let (b_chunks, _) = pred[pred_at..pred_at + width].as_chunks::<16>();
                let (dst_chunks, _) = out[out_at..out_at + width].as_chunks_mut::<16>();
                let groups = a_chunks.len().min(b_chunks.len()).min(dst_chunks.len());
                for i in 0..groups {
                    let a = &a_chunks[i];
                    let b = &b_chunks[i];
                    let dst = &mut dst_chunks[i];
                    let lo = load_u16_as_i32(simd, &a[..8]) - load_u16_as_i32(simd, &b[..8]);
                    let hi = load_u16_as_i32(simd, &a[8..]) - load_u16_as_i32(simd, &b[8..]);
                    lo.store_slice(&mut dst[..8]);
                    hi.store_slice(&mut dst[8..]);
                }
                src_at += src_stride;
                pred_at += pred_stride;
                out_at += width;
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
    dispatch!(Level::baseline(), simd => {
        satd_kernel(simd, src, src_stride, pred, pred_stride, dims)
    })
}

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
        total += if tile == 8 {
            row_hadamard_magnitudes(simd, column_hadamard_8(simd, a, b))
        } else {
            row_hadamard_magnitudes(simd, column_hadamard_4(simd, a, b))
        };
    }
    total
}

/// The magnitude sum of the row Hadamard of a tile's rows, two rows at once:
/// each stage pairs the even and odd lanes of the two vectors, so every
/// butterfly stays inside one row and needs no sign multiply. The stages
/// permute their outputs, which leaves the sum of magnitudes unchanged.
#[inline]
fn row_hadamard_magnitudes<S: Simd, V: SimdBase<S, Element = i32>, const N: usize>(
    simd: S,
    rows: [V; N],
) -> u64 {
    let mut acc = V::splat(simd, 0);
    for &[mut lo, mut hi] in rows.as_chunks::<2>().0 {
        for _ in 0..N.trailing_zeros() {
            let (even, odd) = (lo.unzip_low(hi), lo.unzip_high(hi));
            (lo, hi) = (even + odd, even - odd);
        }
        acc += lo.abs() + hi.abs();
    }
    u64::from(acc.reduce_sum() as u32)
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
fn hadamard_columns<S: Simd, V: SimdBase<S, Element = i32>, const N: usize>(v: &mut [V; N]) {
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
mod tests {
    use super::{sse_row_scalar, sse_row_simd};
    use crate::kernels::{tail_lengths, test_samples};
    use proptest::prelude::*;

    use super::super::{BlockDims, EncoderKernels, ScalarKernels, SimdKernels, kernels};

    fn side() -> impl Strategy<Value = usize> {
        (2u32..=8).prop_map(|log2| 1usize << log2)
    }

    /// Two strided blocks of `w x h` samples below `2^bits`.
    fn blocks() -> impl Strategy<Value = (BlockDims, usize, Vec<u16>, usize, Vec<u16>)> {
        (
            side(),
            side(),
            prop_oneof![0usize..9, 9usize..300],
            prop_oneof![0usize..9, 9usize..300],
            prop_oneof![Just(8u32), Just(10), Just(16)],
        )
            .prop_flat_map(|(w, h, pad_a, pad_b, bits)| {
                let max = ((1u32 << bits) - 1) as u16;
                let (sa, sb) = (w + pad_a, w + pad_b);
                (
                    Just(BlockDims::new(w, h).unwrap()),
                    Just(sa),
                    proptest::collection::vec(0..=max, (h - 1) * sa + w),
                    Just(sb),
                    proptest::collection::vec(0..=max, (h - 1) * sb + w),
                )
            })
    }

    proptest! {
        #[test]
        fn simd_matches_scalar((dims, sa, a, sb, b) in blocks()) {
            prop_assert_eq!(SimdKernels.sad(&a, sa, &b, sb, dims), ScalarKernels.sad(&a, sa, &b, sb, dims));
            prop_assert_eq!(SimdKernels.sse(&a, sa, &b, sb, dims), ScalarKernels.sse(&a, sa, &b, sb, dims));
            prop_assert_eq!(SimdKernels.satd(&a, sa, &b, sb, dims), ScalarKernels.satd(&a, sa, &b, sb, dims));
            let len = dims.width() * dims.height();
            let (mut simd, mut scalar) = (vec![0; len], vec![1; len]);
            SimdKernels.residual(&a, sa, &b, sb, dims, &mut simd);
            ScalarKernels.residual(&a, sa, &b, sb, dims, &mut scalar);
            prop_assert_eq!(simd, scalar);
        }

        /// SADs at consecutive horizontal candidates, with slices that hold
        /// every candidate or fewer.
        #[test]
        fn row_sad_simd_matches_scalar(
            (dims, sa, a, sb, b) in blocks(),
            extra in 0usize..40,
            count in 0usize..20,
            short in any::<prop::sample::Index>(),
        ) {
            let mut b = b;
            b.extend((0..extra + count).map(|i| (i * 37 % 1021) as u16));
            let b = if count % 3 == 0 { &b[..short.index(b.len() + 1)] } else { &b[..] };
            let (mut simd, mut scalar) = (vec![0; count], vec![1; count]);
            SimdKernels.sad_row(&a, sa, b, sb, dims, &mut simd);
            ScalarKernels.sad_row(&a, sa, b, sb, dims, &mut scalar);
            prop_assert_eq!(simd, scalar);
        }

        /// Rows of any length, both slices of different lengths.
        #[test]
        fn row_sse_simd_matches_scalar(
            a in proptest::collection::vec(any::<u16>(), 0..100),
            b in proptest::collection::vec(any::<u16>(), 0..100),
        ) {
            prop_assert_eq!(SimdKernels.sse_row(&a, &b), ScalarKernels.sse_row(&a, &b));
        }

        /// Short sample slices and a short `out` drop the same rows on both paths.
        #[test]
        fn simd_matches_scalar_on_short_slices(
            (dims, sa, a, sb, b) in blocks(),
            (keep_a, keep_b, keep_out) in any::<(prop::sample::Index, prop::sample::Index, prop::sample::Index)>(),
        ) {
            let a = &a[..keep_a.index(a.len() + 1)];
            let b = &b[..keep_b.index(b.len() + 1)];
            prop_assert_eq!(SimdKernels.sad(a, sa, b, sb, dims), ScalarKernels.sad(a, sa, b, sb, dims));
            prop_assert_eq!(SimdKernels.sse(a, sa, b, sb, dims), ScalarKernels.sse(a, sa, b, sb, dims));
            prop_assert_eq!(SimdKernels.satd(a, sa, b, sb, dims), ScalarKernels.satd(a, sa, b, sb, dims));
            let len = keep_out.index(dims.width() * dims.height() + 1);
            let (mut simd, mut scalar) = (vec![7; len], vec![7; len]);
            SimdKernels.residual(a, sa, b, sb, dims, &mut simd);
            ScalarKernels.residual(a, sa, b, sb, dims, &mut scalar);
            prop_assert_eq!(simd, scalar);
        }
    }

    #[test]
    fn four_by_four_handles_strides_and_short_rows_at_full_sample_range() {
        let dims = BlockDims::new(4, 4).unwrap();
        let mut src = [98; 31];
        let mut pred = [721; 37];
        for row in 0..4 {
            for x in 0..4 {
                src[row * 9 + x] = if (row + x) % 2 == 0 { u16::MAX } else { 0 };
                pred[row * 11 + x] = u16::MAX - src[row * 9 + x];
            }
        }
        for a in [&src[..], &src[..30]] {
            for b in [&pred[..], &pred[..36]] {
                assert_eq!(
                    SimdKernels.sad(a, 9, b, 11, dims),
                    ScalarKernels.sad(a, 9, b, 11, dims)
                );
                assert_eq!(
                    SimdKernels.sse(a, 9, b, 11, dims),
                    ScalarKernels.sse(a, 9, b, 11, dims)
                );
                for out_len in [0, 3, 4, 12, 15, 16, 21] {
                    let (mut simd, mut scalar) = (vec![-77; out_len], vec![-77; out_len]);
                    SimdKernels.residual(a, 9, b, 11, dims, &mut simd);
                    ScalarKernels.residual(a, 9, b, 11, dims, &mut scalar);
                    assert_eq!(simd, scalar, "out_len={out_len}");
                }
            }
        }
    }

    #[test]
    fn residual_matches_scalar_across_widths_and_extremes() {
        for (w, h) in [(4, 4), (4, 8), (8, 4), (8, 8), (16, 4), (32, 8), (64, 4)] {
            let dims = BlockDims::new(w, h).unwrap();
            let (sa, sb) = (w + 3, w + 5);
            let a = test_samples(h * sa, 16, (w * 17 + h) as u32);
            let b = test_samples(h * sb, 16, (w * 31 + h) as u32);
            for out_len in [w * h + 5, w * h, w * (h - 1) + w - 1] {
                let (mut simd, mut scalar) = (vec![123_456; out_len], vec![123_456; out_len]);
                SimdKernels.residual(&a, sa, &b, sb, dims, &mut simd);
                ScalarKernels.residual(&a, sa, &b, sb, dims, &mut scalar);
                assert_eq!(simd, scalar, "{w}x{h} out_len={out_len}");
            }
        }
    }

    #[test]
    fn constant_difference_values() {
        for (w, h) in [(4, 4), (8, 8), (16, 4), (128, 128), (256, 256)] {
            let dims = BlockDims::new(w, h).unwrap();
            let a = vec![300u16; w * h];
            let b = vec![297u16; w * h];
            let n = (w * h) as u64;
            for k in [
                &ScalarKernels as &dyn EncoderKernels,
                &SimdKernels,
                kernels(),
            ] {
                assert_eq!(u64::from(k.sad(&a, w, &b, w, dims)), 3 * n);
                assert_eq!(k.sse(&a, w, &b, w, dims), 9 * n);
                assert_eq!(
                    k.satd(&a, w, &b, w, dims),
                    3 * n,
                    "flat SATD equals SAD at {w}x{h}"
                );
            }
        }
    }

    #[test]
    fn satd_of_one_hadamard_basis_is_one_coefficient() {
        let dims = BlockDims::new(4, 4).unwrap();
        let a: Vec<u16> = (0..16)
            .map(|i| if (i % 4) % 2 == 0 { 110 } else { 90 })
            .collect();
        let b = vec![100u16; 16];
        assert_eq!(ScalarKernels.satd(&a, 4, &b, 4, dims), 160);
        assert_eq!(SimdKernels.satd(&a, 4, &b, 4, dims), 160);
    }

    #[test]
    fn rejects_unsupported_sizes() {
        assert!(BlockDims::new(2, 4).is_err());
        assert!(BlockDims::new(12, 4).is_err());
        assert!(BlockDims::new(4, 512).is_err());
    }

    #[test]
    fn row_sse_matches_scalar_at_every_tail_length() {
        for bits in [8, 10, 16] {
            for len in tail_lengths(16) {
                let (a, b) = (test_samples(len, bits, 1), test_samples(len + 3, bits, 2));
                assert_eq!(
                    sse_row_simd(&a, &b),
                    sse_row_scalar(&a, &b),
                    "{bits}-bit, {len}"
                );
                assert_eq!(
                    sse_row_simd(&b, &a),
                    sse_row_scalar(&b, &a),
                    "{bits}-bit, {len}"
                );
            }
        }
    }
}
