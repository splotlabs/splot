// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Hashes of 8x8 sample blocks at every position: a polynomial hash of each
//! eight-sample row run, then of eight row hashes down a column.

use fearless_simd::{Level, Simd, SimdBase as _, dispatch, u32x8};

use super::{last_group, load_last_u32x8, load_u16_as_u32, store_last};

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

/// The hash of `row[x..x + 8]`, wrapping: `Σ row[x + i] · ROW_BASE^i`.
#[cfg(test)]
fn row_hash(row: &[u16], x: usize) -> u32 {
    row[x..x + HASH_SIDE]
        .iter()
        .zip(ROW_POWERS)
        .fold(0u32, |hash, (&sample, power)| {
            hash.wrapping_add(u32::from(sample).wrapping_mul(power))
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
pub(crate) fn row_hashes_scalar(row: &[u16], out: &mut [u32]) {
    for (x, out) in out
        .iter_mut()
        .enumerate()
        .take((row.len() + 1).saturating_sub(HASH_SIDE))
    {
        *out = row_hash(row, x);
    }
}

/// [`row_hashes_scalar`] over eight positions per step.
pub(crate) fn row_hashes_simd(row: &[u16], out: &mut [u32]) {
    dispatch!(Level::baseline(), simd => row_hashes_kernel(simd, row, out));
}

/// The samples the hashes of one group of positions read.
const WINDOW: usize = LANES + HASH_SIDE - 1;

#[inline]
fn row_hashes_kernel<S: Simd>(simd: S, row: &[u16], out: &mut [u32]) {
    let count = (row.len() + 1).saturating_sub(HASH_SIDE).min(out.len());
    let out = &mut out[..count];
    let mut x = 0;
    while x + LANES <= count {
        row_group(simd, &row[x..x + WINDOW]).store_slice(&mut out[x..x + LANES]);
        x += LANES;
    }
    if !count.is_multiple_of(LANES) {
        let mut pad = [0; WINDOW];
        let window = last_group(&row[..count + HASH_SIDE - 1], &mut pad);
        store_last(out, &row_group(simd, window).into());
    }
}

/// The row hashes of the eight positions whose runs `samples` holds.
#[expect(
    clippy::inline_always,
    reason = "the loop and the final group call it; out of line it loses the target features"
)]
#[inline(always)]
fn row_group<S: Simd>(simd: S, samples: &[u16]) -> u32x8<S> {
    let mut hash = u32x8::splat(simd, 0);
    for (i, power) in ROW_POWERS.into_iter().enumerate() {
        hash += load_u16_as_u32(simd, &samples[i..]) * power;
    }
    hash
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
    dispatch!(Level::baseline(), simd => column_hashes_kernel(simd, rows, out));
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
    use crate::kernels::{GUARDS, tail_lengths, test_samples};
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn row_hashes_preserve_the_output_suffix_at_group_boundaries() {
        let row: [u16; 32] = core::array::from_fn(|i| (i * 1703) as u16);
        for n in 0..=row.len() {
            for written in [0, 7, 8, 9, 15, 16, 17, 25, 30] {
                let (mut actual, mut expected) = ([42; 32], [42; 32]);
                row_hashes_scalar(&row[..n], &mut expected[..written]);
                row_hashes_simd(&row[..n], &mut actual[..written]);
                assert_eq!(actual, expected);
            }
        }
    }

    proptest! {
        /// Rows of odd lengths with repeats and full 10-bit values.
        #[test]
        fn row_hashes_simd_match_scalar(
            row in prop::collection::vec(prop_oneof![3 => 40u16..44, 1 => 0u16..1024], 0..60),
        ) {
            let (mut scalar, mut simd) = (vec![7; row.len()], vec![7; row.len()]);
            row_hashes_scalar(&row, &mut scalar);
            row_hashes_simd(&row, &mut simd);
            prop_assert_eq!(scalar, simd);
        }

        /// Eight row-hash runs of different lengths with wrapping values.
        #[test]
        fn column_hashes_simd_match_scalar(
            runs in prop::collection::vec(prop::collection::vec(any::<u32>(), 20..40), 8),
        ) {
            let rows: [&[u32]; HASH_SIDE] = core::array::from_fn(|j| runs[j].as_slice());
            let (mut scalar, mut simd) = (vec![3; 40], vec![3; 40]);
            column_hashes_scalar(rows, &mut scalar);
            column_hashes_simd(rows, &mut simd);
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
    fn hashes_match_scalar_at_every_tail_length() {
        for bits in [8, 10] {
            for count in tail_lengths(LANES) {
                let row = test_samples(count + HASH_SIDE - 1, bits, count as u32);
                let (mut scalar, mut simd) = (vec![42; count + GUARDS], vec![42; count + GUARDS]);
                row_hashes_scalar(&row, &mut scalar);
                row_hashes_simd(&row, &mut simd);
                assert_eq!(simd, scalar, "{bits}-bit, {count}");
                assert!(simd[count..].iter().all(|&guard| guard == 42));
                let runs: Vec<Vec<u32>> = (0..HASH_SIDE as u32)
                    .map(|j| {
                        let run = test_samples(count, 16, j + bits);
                        run.iter()
                            .map(|&x| u32::from(x).wrapping_mul(ROW_BASE))
                            .collect()
                    })
                    .collect();
                let rows: [&[u32]; HASH_SIDE] = core::array::from_fn(|j| runs[j].as_slice());
                let (mut scalar, mut simd) = (vec![9; count + GUARDS], vec![9; count + GUARDS]);
                column_hashes_scalar(rows, &mut scalar);
                column_hashes_simd(rows, &mut simd);
                assert_eq!(simd, scalar, "{bits}-bit, {count}");
                assert!(simd[count..].iter().all(|&guard| guard == 9));
            }
        }
    }
}
