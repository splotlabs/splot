// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Compound type costs from the two single-reference predictions `p0`, `p1`
//! of a block and its source `s`. With `d = s - p1` and `e = p0 - p1`, a
//! blend that gives `p0` the weight `m / 64` leaves the residual
//! `d - m·e / 64`, so its squared error is
//! `Σd² - 2·Σm·d·e / 64 + Σm²·e² / 4096`: every weight, wedge and difference
//! mask is scored from the per-sample terms `d·e` and `e²` without blending.

use fearless_simd::{
    Simd, SimdBase, SimdCombine as _, SimdInt as _, SimdIntWiden as _, SimdNarrow as _,
    SimdSplit as _, SimdWiden as _, i16x16, i32x8, i64x4, u8x32,
};
use splot_core::simd::SimdBackend;
use splot_recon::{ReconSample, SummedSample as _};

use super::distortion::{add_products, packs};
use super::{BlockDims, lanes32, last_group, store_last};

/// `38` of the § 7.13.3.28 difference weight.
const DIFF_BASE: u8 = 38;

/// Samples whose products fit the `i32` lanes of one sum.
const BATCH: usize = 1 << 14;

/// `[Σd², Σd·e, Σe², Σr²]` over the block of `dims` with the strided source
/// `s` and the row-major predictions `p0` and `p1`, with `d·e` and `e²` of
/// each sample into `de` and `ee`. `r` is the distance of the source from the
/// interval between the two predictions, so `Σr²` is at most the squared error
/// of any mask.
#[cfg(test)]
pub(crate) fn terms_scalar<T: ReconSample>(
    _: SimdBackend,
    (s, stride): (&[T], usize),
    (p0, p1): (&[T], &[T]),
    dims: BlockDims,
    de: &mut [i32],
    ee: &mut [i32],
) -> [i64; 4] {
    let mut sums = [0; 4];
    for i in 0..dims.width() * dims.height() {
        let s = s[i / dims.width() * stride + i % dims.width()];
        let [source, first, second] = [s, p0[i], p1[i]].map(|sample| i32::from(sample.to_u16()));
        let (d, e) = (source - second, first - second);
        (de[i], ee[i]) = (d * e, e * e);
        let nearest = source.clamp(first.min(second), first.max(second));
        let terms = [d * d, d * e, e * e, (source - nearest).pow(2)];
        for (sum, term) in sums.iter_mut().zip(terms) {
            *sum += i64::from(term);
        }
    }
    sums
}

/// [`terms_scalar`] in 16 lanes.
pub(crate) fn terms_simd<T: ReconSample>(
    backend: SimdBackend,
    (s, stride): (&[T], usize),
    (p0, p1): (&[T], &[T]),
    dims: BlockDims,
    de: &mut [i32],
    ee: &mut [i32],
) -> [i64; 4] {
    super::encode_simd!(Some(backend), simd => {
        let width = dims.width();
        let height = dims.height().min(BATCH / width);
        let batch = BlockDims { height, ..dims };
        let mut totals = [0; 4];
        for row in (0..dims.height()).step_by(height) {
            let at = row * width;
            let source = (&s[row * stride..], stride);
            let scores = terms_kernel(
                simd,
                source,
                (&p0[at..], &p1[at..]),
                batch,
                &mut de[at..],
                &mut ee[at..],
            );
            for (total, score) in totals.iter_mut().zip(scores) {
                *total += score;
            }
        }
        totals
    })
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn terms_kernel<S: Simd, T: ReconSample>(
    simd: S,
    s: (&[T], usize),
    (p0, p1): (&[T], &[T]),
    dims: BlockDims,
    de: &mut [i32],
    ee: &mut [i32],
) -> [i64; 4] {
    let len = dims.width() * dims.height();
    let outs = de[..len].as_chunks_mut().0.iter_mut();
    let outs = outs.zip(ee[..len].as_chunks_mut().0);
    let mut rest = p1[..len].as_chunks().0.iter().zip(outs);
    let mut sums = [i32x8::splat(simd, 0); 4];
    packs(
        simd,
        s,
        (p0, dims.width()),
        dims,
        #[inline(always)]
        |pairs| {
            for (&[s, p0], (p1, (de_out, ee_out))) in pairs.iter().zip(&mut rest) {
                let p1 = T::lanes(simd, p1);
                let (d, e) = ((s - p1).cast_signed(), (p0 - p1).cast_signed());
                let r = (s - s.max(p0.min(p1)).min(p0.max(p1))).cast_signed();
                let (de, ee) = (d.widening_mul(e), e.widening_mul(e));
                sums[0] = add_products(sums[0], d, d);
                sums[1] += de.0 + de.1;
                sums[2] += ee.0 + ee.1;
                sums[3] = add_products(sums[3], r, r);
                de.0.combine(de.1).store_array(de_out);
                ee.0.combine(ee.1).store_array(ee_out);
            }
        },
    );
    splot_core::simd::lanes_from_fn(
        #[inline(always)]
        |i| {
            let (lo, hi) = sums[i].widen();
            (lo + hi).reduce_sum()
        },
    )
}

/// `[Σm·de, Σm·ee, Σm²·ee]` of the mask `mask` over the terms of
/// [`terms_scalar`].
#[cfg(test)]
pub(crate) fn mask_moments_scalar(_: SimdBackend, mask: &[u8], de: &[i32], ee: &[i32]) -> [i64; 3] {
    mask.iter()
        .zip(de)
        .zip(ee)
        .fold([0; 3], |[a, b, c], ((&m, &de), &ee)| {
            let m = i64::from(m);
            let (de, ee) = (i64::from(de), i64::from(ee));
            [a + m * de, b + m * ee, c + m * m * ee]
        })
}

/// [`mask_moments_scalar`] of masks up to 64 over terms from `-2^30` to
/// `2^30 - 1`. The length is a multiple of 16.
pub(crate) fn mask_moments_simd(
    backend: SimdBackend,
    mask: &[u8],
    de: &[i32],
    ee: &[i32],
) -> [i64; 3] {
    assert!(mask.len().is_multiple_of(16));
    let mask = mask.as_chunks().0;
    let (de, ee) = (de.as_chunks().0, ee.as_chunks().0);
    let (de, ee) = (&de[..mask.len()], &ee[..mask.len()]);
    super::encode_simd!(Some(backend), simd => {
        let load = {
            #[inline(always)]
            |terms: &[i32; 16]| {
                let halves: &[[i32; 8]] = terms.as_chunks().0;
                Halves::new(i32x8::load_array_ref(simd, &halves[0]), i32x8::load_array_ref(simd, &halves[1]))
            }
        };
        moments(simd, mask, #[inline(always)] |i| [load(&de[i]), load(&ee[i])])
    })
}

/// Sixteen terms in two parts: their low 15 bits and the rest.
#[derive(Clone, Copy)]
struct Halves<S: Simd> {
    low: i16x16<S>,
    high: i16x16<S>,
}

impl<S: Simd> Halves<S> {
    #[expect(clippy::inline_always, reason = "retain SIMD target features")]
    #[inline(always)]
    fn new(a: i32x8<S>, b: i32x8<S>) -> Self {
        Self {
            low: (a & 0x7fff).narrow(b & 0x7fff),
            high: (a >> 15).narrow(b >> 15),
        }
    }
}

/// `[Σm·de, Σm·ee, Σm²·ee]` over the vectors `[de, ee]` that `terms` gives for
/// each group of `mask`. A weight up to 64 and its square fit `i16`, and the
/// sums of the products of eight groups with their squares fit `i32`.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn moments<S: Simd>(
    simd: S,
    mask: &[[u8; 16]],
    terms: impl Fn(usize) -> [Halves<S>; 2],
) -> [i64; 3] {
    let mut total = [i64x4::splat(simd, 0); 3];
    for (batch, groups) in mask.chunks(8).enumerate() {
        let zero = i32x8::splat(simd, 0);
        let mut sums = [[zero; 2]; 3];
        for (i, m) in groups.iter().enumerate() {
            let m = u8::lanes(simd, m).cast_signed();
            let [de, ee] = terms(8 * batch + i);
            for (sum, (m, term)) in sums.iter_mut().zip([(m, de), (m, ee), (m * m, ee)]) {
                sum[0] = add_products(sum[0], m, term.low);
                sum[1] = add_products(sum[1], m, term.high);
            }
        }
        for (total, [low, high]) in total.iter_mut().zip(sums) {
            *total += low.pairwise_widening_add() + (high.pairwise_widening_add() << 15);
        }
    }
    total.map(SimdBase::reduce_sum)
}

/// Cells of a block in which [`wedge_moments_simd`] ranks the masks: eight in
/// each direction.
pub(crate) const CELLS: usize = 64;

/// The sum of the `width`x`height` samples of `terms` in each cell, at most
/// 64 samples: compound terms fit in `i32`.
#[cfg(test)]
fn cell_sums((width, height): (usize, usize), terms: &[i32]) -> [i32; CELLS] {
    let mut sums = [0; CELLS];
    let bands = terms.chunks_exact(width * (height / 8));
    for (cells, band) in sums.chunks_exact_mut(8).zip(bands) {
        for row in band.chunks_exact(width) {
            for (cell, samples) in cells.iter_mut().zip(row.chunks_exact(width / 8)) {
                *cell += samples.iter().sum::<i32>();
            }
        }
    }
    sums
}

/// [`mask_moments_scalar`] of each mask in `cells` over the [`cell_sums`] of the
/// terms of a block.
#[cfg(test)]
pub(crate) fn wedge_moments_scalar(
    backend: SimdBackend,
    cells: &[[u8; CELLS]],
    size: (usize, usize),
    (de, ee): (&[i32], &[i32]),
    out: &mut [[i64; 3]],
) {
    let (de, ee) = (cell_sums(size, de), cell_sums(size, ee));
    for (out, cells) in out.iter_mut().zip(cells) {
        *out = mask_moments_scalar(backend, cells, &de, &ee);
    }
}

/// [`wedge_moments_scalar`] of a block with sides from 8 to 64.
pub(crate) fn wedge_moments_simd(
    backend: SimdBackend,
    cells: &[[u8; CELLS]],
    size: (usize, usize),
    (de, ee): (&[i32], &[i32]),
    out: &mut [[i64; 3]],
) {
    super::encode_simd!(Some(backend), simd => {
        let (de, ee) = (cell_rows(simd, size, de), cell_rows(simd, size, ee));
        for (out, cells) in out.iter_mut().zip(cells) {
            *out = moments(simd, cells.as_chunks().0, #[inline(always)] |i| [de[i % 4], ee[i % 4]]);
        }
    });
}

/// [`cell_sums`] of a block, two rows of cells in each vector pair.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn cell_rows<S: Simd>(simd: S, size: (usize, usize), terms: &[i32]) -> [Halves<S>; 4] {
    let rows = cell_totals(
        simd,
        size,
        terms,
        #[inline(always)]
        |g| i32x8::load_array_ref(simd, g),
    );
    splot_core::simd::lanes_from_fn(
        #[inline(always)]
        |i| Halves::new(rows[2 * i], rows[2 * i + 1]),
    )
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(crate) fn mask_cells<S: Simd>(simd: S, size: (usize, usize), mask: &[u8]) -> [u8; CELLS] {
    let area = (size.0 * size.1 / CELLS) as u32;
    let sums = cell_totals(
        simd,
        size,
        mask,
        #[inline(always)]
        |g| super::load_as_u32(simd, g).cast_signed(),
    );
    let mut cells = [0; CELLS];
    for (out, sum) in cells.chunks_exact_mut(8).zip(sums) {
        let rounded = (sum.cast_unsigned() + area / 2) >> area.trailing_zeros();
        let (lo, hi) = rounded.split();
        super::store8(lo.relaxed_narrow(hi), out);
    }
    cells
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn cell_totals<S: Simd, T>(
    simd: S,
    (width, height): (usize, usize),
    terms: &[T],
    load: impl Fn(&[T; 8]) -> i32x8<S>,
) -> [i32x8<S>; 8] {
    let zero = i32x8::splat(simd, 0);
    let mut rows = [zero; 8];
    for (out, band) in rows
        .iter_mut()
        .zip(terms.chunks_exact(width * (height / 8)))
    {
        let mut count = (width / 8).min(8);
        let mut sums = [zero; 8];
        for (i, sum) in sums[..count].iter_mut().enumerate() {
            for row in band.chunks_exact(width) {
                *sum += load(&row.as_chunks().0[i]);
            }
        }
        while count > 1 {
            count /= 2;
            for i in 0..count {
                let (even, odd) = sums[2 * i].deinterleave(sums[2 * i + 1]);
                sums[i] = even + odd;
            }
        }
        *out = sums[0];
    }
    rows
}

/// The § 7.13.3.28 difference weight of `p0` over `p1` at sample precision:
/// `min(38 + (|p0 - p1| >> shift) / 16, 64)`, where `shift` is the bit
/// depth above 8.
#[cfg(test)]
pub(crate) fn diff_mask_scalar<T: ReconSample>(
    _: SimdBackend,
    p0: &[T],
    p1: &[T],
    shift: u32,
    out: &mut [u8],
) {
    let (p0, p1) = (&p0[..out.len()], &p1[..out.len()]);
    for ((o, &a), &b) in out.iter_mut().zip(p0).zip(p1) {
        let diff = a.to_u16().abs_diff(b.to_u16()) >> shift;
        *o = (38 + diff / 16).min(64) as u8;
    }
}

/// [`diff_mask_scalar`] over 32 samples at a time. A sample of `8 + shift`
/// bits adds at most 15, so no weight reaches the limit.
pub(crate) fn diff_mask_simd<T: ReconSample>(
    backend: SimdBackend,
    p0: &[T],
    p1: &[T],
    shift: u32,
    out: &mut [u8],
) {
    let (p0, p1) = (&p0[..out.len()], &p1[..out.len()]);
    if let (Some(p0), Some(p1)) = (T::u16_slice(p0), T::u16_slice(p1))
        && splot_recon::encode_v4::misc::compound_diff_mask_v4(Some(backend), p0, p1, shift, out)
    {
        return;
    }
    super::encode_simd!(Some(backend), simd => diff_mask_kernel(simd, p0, p1, shift, out));
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn diff_mask_kernel<S: Simd, T: ReconSample>(
    simd: S,
    p0: &[T],
    p1: &[T],
    shift: u32,
    out: &mut [u8],
) {
    let weights = {
        #[inline(always)]
        |a: &[T; 32], b: &[T; 32]| {
            let steps = if let (Some(a), Some(b)) = (T::u8_slice(a), T::u8_slice(b)) {
                let (a, b) = (u8x32::from_slice(simd, a), u8x32::from_slice(simd, b));
                (a.saturating_sub(b) | b.saturating_sub(a)) >> (4 + shift)
            } else {
                let diff = (lanes32(simd, a) - lanes32(simd, b)).cast_signed();
                let (lo, hi) = (diff.unsigned_abs() >> (4 + shift)).split();
                lo.relaxed_narrow(hi)
            };
            steps + DIFF_BASE
        }
    };
    let groups = p0.as_chunks().0.iter().zip(p1.as_chunks().0);
    for ((a, b), out) in groups.zip(out.as_chunks_mut().0) {
        weights(a, b).store_array(out);
    }
    if !out.len().is_multiple_of(32) {
        let [pad0, pad1] = &mut [[T::default(); 32]; 2];
        let last = weights(last_group(p0, pad0), last_group(p1, pad1));
        store_last(out, &last.into());
    }
}

#[cfg(test)]
mod tests {
    use crate::kernels::{GUARDS, tail_lengths, test_rows, test_samples};
    use proptest::prelude::*;

    use super::*;

    fn check_terms<T: ReconSample>((w, h): (usize, usize)) {
        let backend = crate::test_simd_backend();
        let (dims, len, stride) = (BlockDims::new(w, h).unwrap(), w * h, w + 3);
        for [s, p0, p1] in test_rows::<T, 3>(stride * h) {
            let mut terms = [(); 2].map(|()| [(); 2].map(|()| vec![-9; len + GUARDS]));
            let [[de, ee], [scalar_de, scalar_ee]] = &mut terms;
            let (s, preds) = ((&s[..], stride), (&p0[..len], &p1[..len]));
            let sums = terms_simd(backend, s, preds, dims, de, ee);
            let scalar = terms_scalar(backend, s, preds, dims, scalar_de, scalar_ee);
            assert_eq!(sums, scalar, "{dims:?} {}", T::TYPE_NAME);
            assert!(terms[0] == terms[1], "{dims:?} {}", T::TYPE_NAME);
        }
    }

    /// Up to a 256x256 block, whose sums of extreme samples exceed `i32`.
    #[test]
    fn terms_match_scalar() {
        for size in [
            (4, 4),
            (4, 16),
            (8, 8),
            (16, 4),
            (32, 8),
            (64, 64),
            (256, 256),
        ] {
            check_terms::<u8>(size);
            check_terms::<u16>(size);
        }
    }

    fn check_diff_mask<T: ReconSample>(p0: &[T], p1: &[T], shift: u32) -> Vec<u8> {
        let backend = crate::test_simd_backend();
        let mut masks = [(); 2].map(|()| vec![0xff; p0.len() + GUARDS]);
        diff_mask_simd(backend, p0, p1, shift, &mut masks[0][..p0.len()]);
        diff_mask_scalar(backend, p0, p1, shift, &mut masks[1][..p0.len()]);
        let [simd, scalar] = masks;
        assert_eq!(simd, scalar, "{} {}", p0.len(), T::TYPE_NAME);
        simd
    }

    #[test]
    fn diff_masks_match_scalar() {
        for len in tail_lengths(32).chain([256, 4096]) {
            for [p0, p1] in test_rows::<u16, 2>(len) {
                check_diff_mask(&p0, &p1, 2);
            }
            for [p0, p1] in test_rows::<u8, 2>(len) {
                let [wide0, wide1] =
                    [&p0, &p1].map(|p| p.iter().map(|&x| x.into()).collect::<Vec<u16>>());
                let mask = check_diff_mask(&p0, &p1, 0);
                assert_eq!(mask, check_diff_mask(&wide0, &wide1, 0));
            }
        }
    }

    proptest! {
        /// The squared error of an explicit `m / 64` blend equals the moment
        /// form of the module docs, scaled by 4096, and is at least the floor.
        #[test]
        fn moments_score_the_blend(
            s in prop::collection::vec(0u16..256, 32),
            p0 in prop::collection::vec(30u16..256, 32),
            p1 in prop::collection::vec(0u16..200, 32),
            mask in prop::collection::vec(0u8..=64, 32),
        ) {
            let backend = crate::test_simd_backend();
            let len = s.len();
            let (mut de, mut ee) = (vec![0; len], vec![0; len]);
            let dims = BlockDims::new(8, 4).unwrap();
            let [dd, _, _, floor] = terms_simd(backend, (&s, 8), (&p0, &p1), dims, &mut de, &mut ee);
            let [mde, _, mmee] = mask_moments_simd(backend, &mask, &de, &ee);
            let explicit: i64 = (0..len)
                .map(|i| {
                    let (m, a, b) = (i64::from(mask[i]), i64::from(p0[i]), i64::from(p1[i]));
                    let r = 64 * i64::from(s[i]) - (m * a + (64 - m) * b);
                    r * r
                })
                .sum();
            prop_assert_eq!(explicit, 4096 * dd - 128 * mde + mmee);
            prop_assert!(4096 * floor <= explicit);
        }
    }

    /// Random and extreme terms, and more samples than one batch of sums holds.
    #[test]
    fn moments_match_scalar() {
        let backend = crate::test_simd_backend();
        let limit = 1 << 30;
        let terms = |len: usize, seed: u32| -> Vec<i32> {
            let low = test_samples(len, 16, seed);
            let high = test_samples(len, 15, seed + 1);
            let pairs = low.into_iter().zip(high);
            pairs
                .map(|(low, high)| (i32::from(low) | i32::from(high) << 16) - limit)
                .collect()
        };
        for len in [0, 16, 32, 112, 128, 144, 4096] {
            let random: Vec<u8> = test_samples(len, 6, 8)
                .iter()
                .map(|&m| m as u8 + 1)
                .collect();
            for (mask, de, ee) in [
                (random, terms(len, 9), terms(len, 11)),
                (vec![64; len], vec![limit - 1; len], vec![limit - 1; len]),
                (vec![64; len], vec![0x7fff; len], vec![-limit; len]),
            ] {
                let moments = mask_moments_simd(backend, &mask, &de, &ee);
                assert_eq!(
                    moments,
                    mask_moments_scalar(backend, &mask, &de, &ee),
                    "{len}"
                );
            }
        }
    }

    /// Every block size with wedges, with random terms and the largest ones.
    #[test]
    fn wedge_moments_match_scalar() {
        let backend = crate::test_simd_backend();
        let cells: Vec<u8> = (0..9 * CELLS).map(|i| (i * 7 % 65) as u8).collect();
        let cells = cells.as_chunks().0;
        for size in [8, 16, 32, 64]
            .into_iter()
            .flat_map(|w| [8, 16, 32, 64].map(|h| (w, h)))
        {
            let len = size.0 * size.1;
            let random = |seed| -> Vec<i32> {
                let terms = test_samples(len, 16, seed).into_iter();
                terms.map(|x| (i32::from(x) - 32_768) * 31).collect()
            };
            let mask: Vec<_> = (0..len).map(|i| (i * 37 % 65) as u8).collect();
            let sums = cell_sums(
                size,
                &mask.iter().map(|&m| i32::from(m)).collect::<Vec<_>>(),
            );
            let area = (len / CELLS) as i32;
            let means = sums.map(|s| ((s + area / 2) / area) as u8);
            assert_eq!(encode_simd!(s => mask_cells(s, size, &mask)), means);
            let largest = 1023 * 1023;
            for (de, ee) in [
                (random(3), random(4)),
                (vec![-largest; len], vec![largest; len]),
            ] {
                let mut out = [[[0; 3]; 9]; 2];
                wedge_moments_simd(backend, cells, size, (&de, &ee), &mut out[0]);
                wedge_moments_scalar(backend, cells, size, (&de, &ee), &mut out[1]);
                assert_eq!(out[0], out[1], "{size:?}");
            }
        }
    }
}
