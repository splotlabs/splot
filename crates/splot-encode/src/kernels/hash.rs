// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Block hashes combine row runs, then the row hashes down a column.

use fearless_simd::{Simd, SimdBase as _, u32x8};
use splot_recon::ReconSample;

use super::{last_group, load_as_u32, load_last_u32x8, store_last};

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
    super::encode_simd!(simd => row_hashes_kernel(simd, row, out));
}

#[inline]
fn row_hashes_kernel<S: Simd, T: ReconSample>(simd: S, row: &[T], out: &mut [u32]) {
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
    super::encode_simd!(simd => column_hashes_kernel(simd, rows, out));
}

#[inline]
fn column_hashes_kernel<S: Simd>(simd: S, rows: [&[u32]; HASH_SIDE], out: &mut [u32]) {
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
}
