// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Block hashes combine row runs, then the row hashes down a column.

use fearless_simd::{Simd, SimdBase as _, SimdInt, u32x8};
use splot_recon::ReconSample;

use super::{last_group, load_as_u32, load_last_u32x8, store_last};

/// Keep the same hash comparison even on a skipped row of the fast index.
#[inline(always)]
pub(crate) fn mark_nonuniform<S: Simd, T: ReconSample>(
    simd: S,
    samples: &[T],
    hashes: &[u32],
    factor: u32,
    out: &mut [u16],
) {
    use fearless_simd::{SimdCombine as _, SimdMask as _, SimdWiden as _, u32x16};
    let n = hashes.len() / 16;
    for ((samples, h), dst) in samples
        .as_chunks::<16>()
        .0
        .iter()
        .zip(hashes.as_chunks::<16>().0)
        .zip(&mut *out)
    {
        let (a, b) = T::lanes(simd, samples).widen();
        *dst = u32x16::load_array_ref(simd, h)
            .simd_ne(a.combine(b) * factor)
            .to_bitmask() as u16;
    }
    let h = hashes.as_chunks::<16>().1;
    if !h.is_empty() {
        let samples = &samples[n * 16..][..h.len()];
        let (a, b) = super::load_last16(simd, samples).widen();
        let hash = u32x16::load_array_ref(simd, last_group(h, &mut [0; 16]));
        out[n] = (hash.simd_ne(a.combine(b) * factor).to_bitmask() >> (16 - h.len())) as u16;
    }
}

/// Packs one bit per nonzero hash in `hashes`, 16 lanes per `u16` word.
#[inline(always)]
pub(crate) fn mark_nonzero_hashes<S: Simd>(simd: S, hashes: &[u32], out: &mut [u16]) {
    use fearless_simd::{SimdMask as _, u32x16};
    let (chunks, tail) = hashes.as_chunks::<16>();
    for (h, dst) in chunks.iter().zip(&mut *out) {
        *dst = u32x16::load_array_ref(simd, h).simd_ne(0).to_bitmask() as u16;
    }
    if !tail.is_empty() {
        let hash = u32x16::load_array_ref(simd, last_group(tail, &mut [0; 16]));
        out[chunks.len()] = (hash.simd_ne(0).to_bitmask() as u16) >> (16 - tail.len());
    }
}

pub(crate) fn uniform4<T: ReconSample>(block: &[T], stride: usize, sample: u16) -> bool {
    use super::distortion::{load4x4, rows4x4};
    use fearless_simd::SimdMask as _;
    fearless_simd::dispatch!(fearless_simd::Level::baseline(), simd => {
        let values = load4x4(simd, rows4x4(block, stride));
        values.simd_eq(sample).all_true()
    })
}

/// The block side the hashes cover.
pub(crate) const HASH_SIDE: usize = 8;
const LANES: usize = 8;
const ROW_BASE: u32 = 0x9E37_79B1;
const COLUMN_BASE: u32 = 0x85EB_CA77;

/// `base^i` for `i` in `0..HASH_SIDE`, wrapping.
const fn powers(base: u32) -> [u32; HASH_SIDE] {
    let mut out = [1u32; HASH_SIDE];
    let mut i = 1;
    while i < HASH_SIDE {
        out[i] = out[i - 1].wrapping_mul(base);
        i += 1;
    }
    out
}

const ROW_POWERS: [u32; HASH_SIDE] = powers(ROW_BASE);
const COLUMN_POWERS: [u32; HASH_SIDE] = powers(COLUMN_BASE);

pub(crate) const UNIFORM_8X8: u32 = {
    let (mut row, mut col, mut i) = (0u32, 0u32, 0);
    while i < HASH_SIDE {
        row = row.wrapping_add(ROW_POWERS[i]);
        col = col.wrapping_add(COLUMN_POWERS[i]);
        i += 1;
    }
    row.wrapping_mul(col)
};

const ROW4: [u32; 3] = [ROW_BASE, 0x6C07_8965, 0x2545_F491];
const COL4: [u32; 3] = [COLUMN_BASE, 0xC2B2_AE3D, 0x27D4_EB2F];

pub(crate) const fn uniform_factor_4x4() -> u32 {
    const fn sum([a, b, c]: [u32; 3]) -> u32 {
        1u32.wrapping_add(a).wrapping_add(b).wrapping_add(c)
    }
    sum(ROW4).wrapping_mul(sum(COL4))
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn hashes4<S: Simd, T: Copy>(
    rows: [&[T]; 4],
    powers: [u32; 3],
    out: &mut [u32],
    load: impl Fn(&[T; LANES]) -> u32x8<S>,
    last: impl Fn(&[T]) -> u32x8<S>,
) {
    let count = rows
        .iter()
        .map(|r| r.len())
        .min()
        .unwrap_or(0)
        .min(out.len());
    let out = &mut out[..count];
    let [a, b, c] = powers;
    let combine = {
        #[inline(always)]
        |[p, q, r, s]: [u32x8<S>; 4]| p + q * a + r * b + s * c
    };
    for (i, dst) in out.as_chunks_mut::<LANES>().0.iter_mut().enumerate() {
        let lanes = splot_core::simd::lanes_from_fn(
            #[inline(always)]
            |k| load(&rows[k].as_chunks().0[i]),
        );
        combine(lanes).store_array(dst);
    }
    if !count.is_multiple_of(LANES) {
        let lanes = splot_core::simd::lanes_from_fn(
            #[inline(always)]
            |k| last(&rows[k][..count]),
        );
        store_last(out, &combine(lanes).into());
    }
}

#[inline]
pub(crate) fn hash_row_4<S: Simd, T: ReconSample>(simd: S, row: &[T], out: &mut [u32]) {
    if row.len() >= 4 {
        let runs = [row, &row[1..], &row[2..], &row[3..]];
        splot_core::in_scope!(
            simd,
            hashes4(
                runs,
                ROW4,
                out,
                #[inline(always)]
                |g| load_as_u32(simd, g),
                #[inline(always)]
                |g| super::load_last_as_u32(simd, g),
            )
        );
    }
}

#[inline]
pub(crate) fn hash_col_4<S: Simd>(simd: S, rows: [&[u32]; 4], out: &mut [u32]) {
    splot_core::in_scope!(
        simd,
        hashes4(
            rows,
            COL4,
            out,
            #[inline(always)]
            |g| u32x8::load_array_ref(simd, g),
            #[inline(always)]
            |g| load_last_u32x8(simd, g),
        )
    );
}

/// IntraBC chains use XOR after each multiply. The gradient variant skips
/// the first horizontal difference and the top row's vertical difference.
pub(crate) fn copy_hashes<T: ReconSample, const SIDE: usize, const GRAD: bool>(
    backend: Option<splot_core::simd::SimdBackend>,
    luma: &[T],
    stride: usize,
    (width, height): (usize, usize),
    shift: u32,
) -> Vec<u32> {
    #[cfg(target_arch = "x86_64")]
    if GRAD
        && SIDE == 8
        && let Some(t) = backend.and_then(splot_core::simd::SimdBackend::avx512_token)
    {
        use fearless_simd::{SimdCombine as _, SimdWiden as _};
        return t.vectorize(
            #[inline(always)]
            || {
                copy_rows::<_, _, _, 16, SIDE, GRAD>(
                    t,
                    luma,
                    stride,
                    (width, height),
                    shift,
                    #[inline(always)]
                    |row| {
                        let lanes = if let Some(full) = row.first_chunk() {
                            T::lanes(t, full)
                        } else {
                            super::load_last16(t, row)
                        };
                        let (lo, hi) = lanes.widen();
                        lo.combine(hi)
                    },
                )
            },
        );
    }
    super::encode_simd!(backend, simd => copy_rows::<_, _, _, LANES, SIDE, GRAD>(
        simd, luma, stride, (width, height), shift, #[inline(always)] |row| {
            if row.len() < LANES { super::load_last_as_u32(simd, row) }
            else { load_as_u32(simd, row) }
        }
    ))
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn copy_rows<
    S: Simd,
    T: ReconSample,
    V: SimdInt<S, Element = u32, Unsigned = V, Array = [u32; N]>,
    const N: usize,
    const SIDE: usize,
    const GRAD: bool,
>(
    simd: S,
    luma: &[T],
    stride: usize,
    (width, height): (usize, usize),
    shift: u32,
    load: impl Fn(&[T]) -> V,
) -> Vec<u32> {
    let cols = (width + 1).saturating_sub(SIDE);
    let rows = (height + 1).saturating_sub(SIDE);
    let mut hashes = vec![0; cols * rows];
    if hashes.is_empty() {
        return hashes;
    }
    let zero = V::splat(simd, 0);
    let mut dx = vec![[zero; SIDE]; cols.div_ceil(N)];
    let mut dy = if GRAD {
        vec![[zero; SIDE]; dx.len()]
    } else {
        Vec::new()
    };
    let mut last = if N == 16 {
        vec![[zero; SIDE]; dx.len()]
    } else {
        Vec::new()
    };
    let mut prev = None;
    for y in 0..height {
        let cur = luma.get(y * stride..y * stride + width);
        for (i, hx) in dx.iter_mut().enumerate() {
            let x = (i * N).min(cols.saturating_sub(N));
            let read = {
                #[inline(always)]
                |row: &[T], k| load(&row[x + k..x + k + cols.min(N)])
            };
            let mut row_hash = zero;
            let mut up_hash = zero;
            if let Some(row) = cur {
                let mut left = zero;
                for k in 0..SIDE {
                    let sample = read(row, k);
                    if GRAD {
                        let quantize = {
                            #[inline(always)]
                            |neighbor: V| {
                                let diff = (sample - neighbor).cast_signed();
                                let toward_zero = (diff >> 31) & ((1i32 << shift) - 1);
                                ((diff + toward_zero) >> shift).cast_unsigned()
                            }
                        };
                        if k > 0 {
                            row_hash = (row_hash * ROW_BASE) ^ quantize(left);
                        }
                        if let Some(up) = prev {
                            let top = if N == 16 { last[i][k] } else { read(up, k) };
                            up_hash = (up_hash * ROW_BASE) ^ quantize(top);
                        }
                        if N == 16 {
                            last[i][k] = sample;
                        }
                        left = sample;
                    } else {
                        row_hash = (row_hash * ROW_BASE) ^ (sample >> shift);
                    }
                }
            }
            hx[y % SIDE] = row_hash;
            if GRAD {
                dy[i][y % SIDE] = up_hash;
            }
            if y + 1 >= SIDE {
                let top = y + 1 - SIDE;
                let mut hash = hx[top % SIDE];
                for j in 1..SIDE {
                    let r = (top + j) % SIDE;
                    hash = (hash * COLUMN_BASE) ^ hx[r];
                    if GRAD {
                        hash = (hash * 0xC2B2_AE35) ^ dy[i][r];
                    }
                }
                let out = &mut hashes[top * cols..][..cols];
                if cols < N {
                    store_last(out, hash.as_array());
                } else {
                    hash.store_slice(&mut out[x..x + N]);
                }
            }
        }
        prev = cur;
    }
    hashes
}

/// The hash of `row[x..x + 8]`, wrapping: `Σ row[x + i] · ROW_BASE^i`.
#[cfg(test)]
fn row_hash<T: ReconSample>(row: &[T], x: usize) -> u32 {
    let run = row[x..x + HASH_SIDE].iter().rev();
    run.fold(0, |hash, &sample| {
        ROW_BASE
            .wrapping_mul(hash)
            .wrapping_add(sample.to_u16().into())
    })
}

/// The block hash at `x` of the eight row-hash runs `rows`.
#[cfg(test)]
fn column_hash(rows: &[&[u32]; HASH_SIDE], x: usize) -> u32 {
    rows.iter()
        .zip(COLUMN_POWERS)
        .fold(0u32, |hash, (row, power)| {
            hash.wrapping_add(row[x].wrapping_mul(power))
        })
}

/// Writes to `out[x]` the [`row_hash`] of `row` at every `x` that fits both.
#[cfg(test)]
pub(crate) fn row_hashes_scalar<T: ReconSample>(row: &[T], out: &mut [u32]) {
    for (x, out) in out
        .iter_mut()
        .enumerate()
        .take((row.len() + 1).saturating_sub(HASH_SIDE))
    {
        *out = row_hash(row, x);
    }
}

/// [`row_hashes_scalar`] over eight positions per step.
pub(crate) fn row_hashes_simd<T: ReconSample>(row: &[T], out: &mut [u32]) {
    super::encode_simd!(simd => hash_row_8(simd, row, out));
}

#[inline]
pub(crate) fn hash_row_8<S: Simd, T: ReconSample>(simd: S, row: &[T], out: &mut [u32]) {
    splot_core::in_scope!(simd, {
        let count = (row.len() + 1).saturating_sub(HASH_SIDE).min(out.len());
        let out = &mut out[..count];
        if let Some(last) = out.last_chunk_mut() {
            if !count.is_multiple_of(LANES) {
                row_groups(simd, &row[count - LANES..], core::slice::from_mut(last));
            }
            row_groups(simd, row, out.as_chunks_mut().0);
        } else if count > 0 {
            let mut hashes = [[0; LANES]];
            let mut pad = [T::default(); LANES + HASH_SIDE - 1];
            let samples = last_group(&row[..count + HASH_SIDE - 1], &mut pad);
            row_groups(simd, samples, &mut hashes);
            store_last(out, &hashes[0]);
        }
    });
}

/// The row hashes of whole groups of positions. The hash of two samples gives
/// that of four, and that of eight: a group needs the pairs and quads of the
/// group to its right, so the last group is first.
#[expect(
    clippy::inline_always,
    reason = "the full and the final groups call it; out of line it loses the target features"
)]
#[inline(always)]
fn row_groups<S: Simd, T: ReconSample>(simd: S, row: &[T], out: &mut [[u32; LANES]]) {
    let step = {
        #[inline(always)]
        |first: u32x8<S>, second: u32x8<S>, right: [u32x8<S>; 2]| {
            let pairs = first + second * ROW_POWERS[1];
            let quads = pairs + pairs.slide::<2>(right[0]) * ROW_POWERS[2];
            let hashes = quads + quads.slide::<4>(right[1]) * ROW_POWERS[4];
            ([pairs, quads], hashes)
        }
    };
    let zero = u32x8::splat(simd, 0);
    let end = load_as_u32(simd, &row[out.len() * LANES - 1..]);
    let (mut right, _) = step(end.slide::<1>(zero), end.slide::<2>(zero), [zero; 2]);
    for (x, out) in out.iter_mut().enumerate().rev() {
        let samples = &row[x * LANES..][..=LANES];
        let hashes;
        (right, hashes) = step(
            load_as_u32(simd, samples),
            load_as_u32(simd, &samples[1..]),
            right,
        );
        hashes.store_array(out);
    }
}

/// Writes to `out[x]` the [`column_hash`] of the eight row-hash runs `rows`
/// for every `x` all of them and `out` hold.
#[cfg(test)]
pub(crate) fn column_hashes_scalar(rows: [&[u32]; HASH_SIDE], out: &mut [u32]) {
    let count = rows.iter().map(|row| row.len()).min().unwrap_or(0);
    for (x, out) in out.iter_mut().enumerate().take(count) {
        *out = column_hash(&rows, x);
    }
}

/// [`column_hashes_scalar`] over eight positions per step.
pub(crate) fn column_hashes_simd(rows: [&[u32]; HASH_SIDE], out: &mut [u32]) {
    super::encode_simd!(simd => hash_col_8(simd, rows, out));
}

#[inline]
pub(crate) fn hash_col_8<S: Simd>(simd: S, rows: [&[u32]; HASH_SIDE], out: &mut [u32]) {
    splot_core::in_scope!(simd, {
        let count = rows
            .iter()
            .map(|row| row.len())
            .min()
            .unwrap_or(0)
            .min(out.len());
        let out = &mut out[..count];
        let mut x = 0;
        while x + LANES <= count {
            column_group_at(simd, &rows, x).store_slice(&mut out[x..x + LANES]);
            x += LANES;
        }
        if !count.is_multiple_of(LANES) {
            let hashes = if count >= LANES {
                column_group_at(simd, &rows, count - LANES)
            } else {
                let mut hash = u32x8::splat(simd, 0);
                for (row, power) in rows.iter().zip(COLUMN_POWERS) {
                    hash += load_last_u32x8(simd, &row[..count]) * power;
                }
                hash
            };
            store_last(out, &hashes.into());
        }
    });
}

/// The block hashes of one full group of positions starting at `x`.
#[expect(
    clippy::inline_always,
    reason = "the loop and the final group call it; out of line it loses the target features"
)]
#[inline(always)]
fn column_group_at<S: Simd>(simd: S, rows: &[&[u32]; HASH_SIDE], x: usize) -> u32x8<S> {
    let mut hash = u32x8::splat(simd, 0);
    for (row, power) in rows.iter().zip(COLUMN_POWERS) {
        hash += u32x8::from_slice(simd, &row[x..x + LANES]) * power;
    }
    hash
}

#[cfg(test)]
mod tests {
    use crate::kernels::{GUARDS, tail_lengths, test_rows, test_samples};
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn copy_hashes_match_the_block_recurrences() {
        fn check<T: ReconSample, const N: usize>(width: usize, shift: u32) {
            let stride = width + 3;
            let height = 2 * N + 1;
            let peak = T::MAX_VALUE.min(1023);
            let image: Vec<T> = (0..stride * height)
                .map(|i| T::try_from_u16((i * i * 113 + i * 31) as u16 & peak).unwrap())
                .collect();
            let at = |x: usize, y: usize| i32::from(image[y * stride + x].to_u16());
            let mut coarse = Vec::new();
            let mut gradient = Vec::new();
            for y in 0..=height - N {
                for x in 0..=width - N {
                    let (mut block, mut edges) = (0u32, 0u32);
                    for j in y..y + N {
                        let (mut quant, mut dx, mut dy) = (0u32, 0u32, 0u32);
                        for i in x..x + N {
                            let sample = at(i, j);
                            quant = quant.wrapping_mul(ROW_BASE) ^ (sample as u32 >> shift);
                            let delta =
                                |neighbor: i32| ((sample - neighbor) / (1i32 << shift)) as u32;
                            if i > x {
                                dx = dx.wrapping_mul(ROW_BASE) ^ delta(at(i - 1, j));
                            }
                            if j > y {
                                dy = dy.wrapping_mul(ROW_BASE) ^ delta(at(i, j - 1));
                            }
                        }
                        block = block.wrapping_mul(COLUMN_BASE) ^ quant;
                        edges = edges.wrapping_mul(COLUMN_BASE) ^ dx;
                        if j > y {
                            edges = edges.wrapping_mul(0xC2B2_AE35) ^ dy;
                        }
                    }
                    coarse.push(block);
                    gradient.push(edges);
                }
            }
            let size = (width, height);
            assert_eq!(
                copy_hashes::<_, N, false>(crate::simd_backend(), &image, stride, size, shift),
                coarse
            );
            assert_eq!(
                copy_hashes::<_, N, true>(crate::simd_backend(), &image, stride, size, shift),
                gradient
            );
        }
        for width in 4..=26 {
            for shift in [0, 3, 5] {
                check::<u8, 4>(width, shift);
                check::<u16, 4>(width, shift);
                if width >= 8 {
                    check::<u8, 8>(width, shift);
                    check::<u16, 8>(width, shift);
                }
            }
        }
    }

    fn hash4([a, b, c, d]: [u32; 4], weights: [u32; 3]) -> u32 {
        a.wrapping_add(b.wrapping_mul(weights[0]))
            .wrapping_add(c.wrapping_mul(weights[1]))
            .wrapping_add(d.wrapping_mul(weights[2]))
    }

    fn check_row_hashes<T: ReconSample>(row: &[T], written: usize) -> Vec<u32> {
        let mut hashes = [(); 2].map(|()| vec![42; written + GUARDS]);
        for (out, window) in hashes[1][..written].iter_mut().zip(row.windows(4)) {
            let samples = core::array::from_fn(|i| u32::from(window[i].to_u16()));
            *out = hash4(samples, [0x9E37_79B1, 0x6C07_8965, 0x2545_F491]);
        }
        encode_simd!(s => hash_row_4(s, row, &mut hashes[0][..written]));
        assert_eq!(hashes[0], hashes[1]);
        for h in &mut hashes {
            h.fill(42);
        }
        row_hashes_simd(row, &mut hashes[0][..written]);
        row_hashes_scalar(row, &mut hashes[1][..written]);
        let [simd, scalar] = hashes;
        assert_eq!(simd, scalar, "{} {written} {}", row.len(), T::TYPE_NAME);
        simd
    }

    /// Rows and outputs of every length, either one the longer.
    #[test]
    fn row_hashes_match_scalar() {
        for len in 0..=4 * LANES {
            for written in 0..=len + 1 {
                for [row] in test_rows::<u16, 1>(len) {
                    check_row_hashes(&row, written);
                }
                for [row] in test_rows::<u8, 1>(len) {
                    let wide: Vec<u16> = row.iter().map(|&x| x.into()).collect();
                    let hashes = check_row_hashes(&row, written);
                    assert_eq!(hashes, check_row_hashes(&wide, written));
                }
            }
        }
    }

    proptest! {
        /// Eight row-hash runs of different lengths with wrapping values.
        #[test]
        fn column_hashes_simd_match_scalar(
            runs in prop::collection::vec(prop::collection::vec(any::<u32>(), 20..40), 8),
            len in 0usize..=40,
        ) {
            let rows: [&[u32]; HASH_SIDE] = core::array::from_fn(|j| runs[j].as_slice());
            let (mut scalar, mut simd) = (vec![3; 40], vec![3; 40]);
            column_hashes_scalar(rows, &mut scalar);
            column_hashes_simd(rows, &mut simd);
            prop_assert_eq!(&scalar, &simd);
            let short = [rows[0], rows[1], rows[2], rows[3]];
            for x in 0..len.min(short.iter().map(|r| r.len()).min().unwrap()) {
                scalar[x] = hash4(short.map(|r| r[x]), [0x85EB_CA77, 0xC2B2_AE3D, 0x27D4_EB2F]);
            }
            encode_simd!(s => hash_col_4(s, short, &mut simd[..len]));
            prop_assert_eq!(scalar, simd);
        }
    }

    #[test]
    fn equal_blocks_hash_alike_and_a_changed_sample_does_not() {
        let rows = |changed: bool| -> Vec<u16> {
            (0..16 * 16)
                .map(|i| ((i % 16) * 37 % 11) as u16 + u16::from(changed && i == 3 * 16 + 4))
                .collect()
        };
        let plane = rows(false);
        let hash_at = |plane: &[u16], x: usize, y: usize| {
            let rows: Vec<Vec<u32>> = (y..y + 8)
                .map(|row| {
                    let mut out = vec![0; 16];
                    row_hashes_simd(&plane[row * 16..row * 16 + 16], &mut out);
                    out
                })
                .collect();
            let refs: [&[u32]; HASH_SIDE] = core::array::from_fn(|j| rows[j].as_slice());
            let mut out = vec![0; 9];
            column_hashes_simd(refs, &mut out);
            out[x]
        };
        assert_eq!(hash_at(&plane, 1, 0), hash_at(&plane, 1, 5));
        let changed = rows(true);
        assert_ne!(hash_at(&plane, 1, 0), hash_at(&changed, 1, 0));
    }

    #[test]
    fn column_hashes_match_scalar_at_every_tail_length() {
        for count in tail_lengths(LANES) {
            let runs: [Vec<u32>; HASH_SIDE] = core::array::from_fn(|j| {
                let run = test_samples(count, 16, j as u32).into_iter();
                run.map(|x| u32::from(x).wrapping_mul(ROW_BASE)).collect()
            });
            let rows = runs.each_ref().map(Vec::as_slice);
            let (mut scalar, mut simd) = (vec![9; count + GUARDS], vec![9; count + GUARDS]);
            column_hashes_scalar(rows, &mut scalar);
            column_hashes_simd(rows, &mut simd);
            assert_eq!(simd, scalar, "{count}");
        }
    }

    #[test]
    fn mark_nonzero_hashes_matches_scalar() {
        let scalar = |hashes: &[u32], out: &mut [u16]| {
            for (dst, chunk) in out.iter_mut().zip(hashes.chunks(16)) {
                let mut bits = 0u16;
                for (bit, &h) in chunk.iter().enumerate() {
                    bits |= u16::from(h != 0) << bit;
                }
                *dst = bits;
            }
        };
        let backend = Some(crate::test_simd_backend());
        for len in 0..=65usize {
            let words = len.div_ceil(16);
            for mode in 0..4u32 {
                let hashes: Vec<u32> = (0..len)
                    .map(|i| match mode {
                        0 => 0,
                        1 => u32::MAX,
                        2 => u32::from(i + 1 == len),
                        _ => {
                            if (i * 7 + 3) % 3 == 0 {
                                0
                            } else {
                                (i as u32 + 1).wrapping_mul(0x8000_0001)
                            }
                        }
                    })
                    .collect();
                let (mut got, mut expected) = (
                    vec![0xA5A5u16; words + GUARDS],
                    vec![0xA5A5u16; words + GUARDS],
                );
                scalar(&hashes, &mut expected[..words]);
                super::super::encode_simd!(backend, simd => {
                    mark_nonzero_hashes(simd, &hashes, &mut got[..words]);
                });
                assert_eq!(got, expected, "len={len} mode={mode}");
            }
        }
    }
}
