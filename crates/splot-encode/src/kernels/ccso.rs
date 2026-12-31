// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! CCSO statistics: each sample takes the § 7.19.1 class of its deblocked luma
//! centre and taps with `ccso_edge_clf = 0` and a power-of-two band count
//! (eight for the edge classes, 64 for band offsets only), and the class
//! accumulates `source - filtered` and a sample count. Coarser band and edge
//! classes are sums of these classes.
//!
//! The SIMD form classifies 16 samples at a time in `i16` lanes and adds them
//! to their classes one by one. Neighbours often share a class, so they add to
//! different sums of it: an addition would wait for the one before.

use fearless_simd::{
    Bytes as _, Select as _, Simd, SimdBase, SimdInt as _, SimdWiden as _, i16x16, u8x16, u16x16,
};
use splot_recon::ReconSample;

use super::load_last16;

/// A chroma tap reads every other luma sample with both ends clamped to the tile.
pub(crate) fn chroma_tap<T: ReconSample>(
    backend: Option<splot_core::simd::SimdBackend>,
    row: &[T],
    dst: &mut [T],
    limits: &[(isize, isize)],
    unit: usize,
    dx: isize,
) {
    super::encode_simd!(backend, simd => {
        if let (Some(row), Some(out)) = (T::u8_slice(row), T::u8_slice_mut(dst)) {
            gather_even::<_, u8x16<_>, _>(simd, row, out, limits, unit, dx, #[inline(always)] |a, b| {
                if cfg!(target_endian = "little") {
                    simd.narrow_u16x8(a.bitcast(), b.bitcast())
                } else {
                    a.unzip_low(b)
                }
            });
        } else if let (Some(row), Some(out)) = (T::u16_slice(row), T::u16_slice_mut(dst)) {
            gather_even::<_, u16x16<_>, _>(simd, row, out, limits, unit, dx, SimdBase::unzip_low);
        }
    });
}

/// Read pairs wholly inside the tile. A final unpaired sample equals the right edge.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn gather_even<S: Simd, V: SimdBase<S, Element = T, Array = [T; 16]>, T: Copy + Default>(
    simd: S,
    row: &[T],
    dst: &mut [T],
    limits: &[(isize, isize)],
    unit: usize,
    dx: isize,
    even: impl Fn(V, V) -> V,
) {
    let pack = |src: &[T]| {
        even(
            V::from_slice(simd, &src[..16]),
            V::from_slice(simd, &src[16..32]),
        )
    };
    for (col, (out, &(min, max))) in dst.chunks_mut(unit).zip(limits).enumerate() {
        let start = (col * unit * 2) as isize + dx;
        let (begin, span) = if start >= min && start + 2 * out.len() as isize <= max + 1 {
            (start as usize, out)
        } else {
            let cut = |x: isize| x.clamp(0, out.len() as isize) as usize;
            let left = cut((min + 1 - start) >> 1);
            let end = cut((max + 1 - start) >> 1);
            out[..left].fill(row[min as usize]);
            out[end..].fill(row[max as usize]);
            if left == end {
                continue;
            }
            ((start + 2 * left as isize) as usize, &mut out[left..end])
        };
        let n = span.len();
        let src = &row[begin..begin + 2 * n];
        let (full, tail) = span.as_chunks_mut::<16>();
        for (out, pair) in full.iter_mut().zip(src.chunks_exact(32)) {
            pack(pair).store_array(out);
        }
        if !tail.is_empty() {
            if n >= 16 {
                pack(&src[2 * (n - 16)..]).store_slice(&mut span[n - 16..]);
            } else {
                let mut padded = [T::default(); 32];
                super::copy_short(&mut padded[..src.len()], src);
                super::copy_short(span, &pack(&padded).to_array()[..n]);
            }
        }
    }
}

/// Edge classes of one tap (`CCSO_INPUT_INTERVAL`).
pub(crate) const EDGE_CLASSES: usize = 3;
/// Bands of the statistics: `ccso_max_band_log2 = 3`.
pub(crate) const BANDS: usize = 8;
/// Classes of a table: `(cls0 * EDGE_CLASSES + cls1) * BANDS + band`.
pub(crate) const CLASSES: usize = EDGE_CLASSES * EDGE_CLASSES * BANDS;
/// Bands of the band-offset statistics: `ccso_max_band_log2 = 6`
/// (`CCSO_BAND_NUM`).
pub(crate) const BO_BANDS: usize = 64;
/// Classes of a band-offset table, laid out as [`CLASSES`].
#[cfg(test)]
pub(crate) const BO_CLASSES: usize = EDGE_CLASSES * EDGE_CLASSES * BO_BANDS;

const LANES: usize = 16;
/// Sums of each class, which consecutive samples take in turn.
const WAYS: usize = 4;

/// Per-class sums of `source - filtered` and sample counts over `N` classes:
/// `N / (EDGE_CLASSES * EDGE_CLASSES)` bands, a power of two.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CcsoStats<const N: usize = CLASSES> {
    pub(crate) sum: [i64; N],
    pub(crate) count: [u32; N],
}

/// Accumulates [`CcsoStats`] of at most `2^20` samples.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CcsoAccumulator<const N: usize = CLASSES> {
    /// `sum(2^31 + source - filtered)`.
    sums: [[u64; WAYS]; N],
}

/// The band count of a table of `classes` classes.
const fn bands(classes: usize) -> usize {
    classes / (EDGE_CLASSES * EDGE_CLASSES)
}

/// One row of samples below `2^15`: the deblocked luma centre and taps of each
/// sample, and the source and filtered samples. The shortest slice sets the
/// length.
#[derive(Clone, Copy)]
pub(crate) struct CcsoRow<'a, T> {
    pub(crate) center: &'a [T],
    pub(crate) tap0: &'a [T],
    pub(crate) tap1: &'a [T],
    pub(crate) source: &'a [T],
    pub(crate) filtered: &'a [T],
}

impl<'a, T> CcsoRow<'a, T> {
    /// The five rows in the order of the fields, cut to one length.
    fn rows(&self) -> [&'a [T]; 5] {
        let rows = [
            self.center,
            self.tap0,
            self.tap1,
            self.source,
            self.filtered,
        ];
        let len = rows.iter().fold(usize::MAX, |len, row| len.min(row.len()));
        rows.map(|row| &row[..len])
    }
}

/// The class of `center` and its taps (§ 7.19.1 `ccso_score` with
/// `edgeClassifier = 0`).
#[cfg(test)]
fn class_of<const N: usize>(
    center: u16,
    taps: [u16; 2],
    quant_step: u16,
    band_shift: u32,
) -> usize {
    let score = |tap: u16| {
        let diff = i32::from(tap) - i32::from(center);
        if diff > i32::from(quant_step) {
            2
        } else {
            usize::from(diff >= -i32::from(quant_step))
        }
    };
    (score(taps[0]) * EDGE_CLASSES + score(taps[1])) * bands(N)
        + usize::from(center >> band_shift) % bands(N)
}

/// The scalar reference of [`CcsoAccumulator`].
#[cfg(test)]
pub(crate) fn accumulate_scalar<T: ReconSample, const N: usize>(
    row: CcsoRow<'_, T>,
    quant_step: u16,
    band_shift: u32,
    stats: &mut CcsoStats<N>,
) {
    let rows = row.rows();
    for x in 0..rows[0].len() {
        let [center, tap0, tap1, source, filtered] = rows.map(|row| row[x].to_u16());
        let class = class_of::<N>(center, [tap0, tap1], quant_step, band_shift);
        stats.sum[class] += i64::from(source) - i64::from(filtered);
        stats.count[class] += 1;
    }
}

/// The scalar reference of [`CcsoAccumulator::add_bands`].
#[cfg(test)]
fn accumulate_bands_scalar<T: ReconSample>(
    (center, source, filtered): (&[T], &[T], &[T]),
    band_shift: u32,
    stats: &mut CcsoStats<BO_BANDS>,
) {
    let len = center.len().min(source.len()).min(filtered.len());
    for x in 0..len {
        let class = usize::from(center[x].to_u16() >> band_shift) & (BO_BANDS - 1);
        stats.sum[class] += i64::from(source[x].to_u16()) - i64::from(filtered[x].to_u16());
        stats.count[class] += 1;
    }
}

impl<const N: usize> CcsoAccumulator<N> {
    pub(crate) const fn new() -> Self {
        Self {
            sums: [[0; WAYS]; N],
        }
    }

    pub(crate) fn stats(&self) -> CcsoStats<N> {
        let sums = self.sums.map(|ways| ways.iter().sum::<u64>());
        let count = sums.map(|sum| ((sum + (1 << 30)) >> 31) as u32);
        CcsoStats {
            sum: core::array::from_fn(|i| sums[i] as i64 - (i64::from(count[i]) << 31)),
            count,
        }
    }

    /// Adds the samples of `row`; `band_shift` is `BitDepth` minus the base 2
    /// logarithm of the band count of `N`.
    pub(crate) fn add<T: ReconSample>(
        &mut self,
        backend: Option<splot_core::simd::SimdBackend>,
        row: CcsoRow<'_, T>,
        quant_step: u16,
        band_shift: u32,
    ) {
        let rows = row.rows();
        super::encode_simd!(backend, simd => {
            let ways = u16x16::load_array(simd, core::array::from_fn(|i| (i % WAYS) as u16));
            let sums = self.sums.as_flattened_mut();
            for_each_group(
                simd,
                rows,
                #[inline(always)]
                |[center, tap0, tap1, source, filtered], first| {
                    let class = classes::<_, N>(simd, center, [tap0, tap1], quant_step, band_shift);
                    add_classified(sums, ways, class, source, filtered, first);
                },
            );
        });
    }
}

impl CcsoAccumulator<BO_BANDS> {
    /// Accumulates `source - filtered` and counts directly into [`BO_BANDS`]
    /// bands indexed by `(center >> band_shift) & 63`, without tap loads.
    pub(crate) fn add_bands<T: ReconSample>(
        &mut self,
        backend: Option<splot_core::simd::SimdBackend>,
        (center, source, filtered): (&[T], &[T], &[T]),
        band_shift: u32,
    ) {
        let len = center.len().min(source.len()).min(filtered.len());
        let rows = [&center[..len], &source[..len], &filtered[..len]];
        super::encode_simd!(backend, simd => {
            let ways = u16x16::load_array(simd, core::array::from_fn(|i| (i % WAYS) as u16));
            let sums = self.sums.as_flattened_mut();
            for_each_group(
                simd,
                rows,
                #[inline(always)]
                |[center, source, filtered], first| {
                    let class = (center >> band_shift) & (BO_BANDS as u16 - 1);
                    add_classified(sums, ways, class, source, filtered, first);
                },
            );
        });
    }
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn for_each_group<S: Simd, T: ReconSample, const K: usize>(
    simd: S,
    rows: [&[T]; K],
    mut f: impl FnMut([u16x16<S>; K], usize),
) {
    let len = rows[0].len();
    let (groups, fresh) = (len / LANES, len % LANES);
    let chunks = rows.map(
        #[inline(always)]
        |row| &row.as_chunks::<LANES>().0[..groups],
    );
    for x in 0..groups {
        f(
            chunks.map(
                #[inline(always)]
                |row| T::lanes(simd, &row[x]),
            ),
            0,
        );
    }
    if fresh != 0 {
        f(
            rows.map(
                #[inline(always)]
                |row| load_last16(simd, row),
            ),
            LANES - fresh,
        );
    }
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn add_classified<S: Simd>(
    sums: &mut [u64],
    ways: u16x16<S>,
    class: u16x16<S>,
    source: u16x16<S>,
    filtered: u16x16<S>,
    first: usize,
) {
    let slots: [u16; LANES] = (class * WAYS as u16 + ways).into();
    let (lo, hi) = (source - filtered).cast_signed().widen();
    let biased = [lo, hi].map(|diff| <[u32; 8]>::from((diff + i32::MIN).cast_unsigned()));
    for (&slot, &biased) in slots[first..].iter().zip(&biased.as_flattened()[first..]) {
        sums[usize::from(slot)] += u64::from(biased);
    }
}

/// The § 7.19.1 class of each lane of `center` and its taps.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn classes<S: Simd, const N: usize>(
    simd: S,
    center: u16x16<S>,
    taps: [u16x16<S>; 2],
    quant_step: u16,
    band_shift: u32,
) -> u16x16<S> {
    let (one, zero) = (i16x16::splat(simd, 1), i16x16::splat(simd, 0));
    let [score0, score1] = taps.map(
        #[inline(always)]
        |tap| {
            let diff = (tap - center).cast_signed();
            let above = diff.simd_gt(quant_step as i16).select(one, zero);
            let below = diff.simd_lt(-(quant_step as i16)).select(one, zero);
            above + one - below
        },
    );
    let edge = (score0 * EDGE_CLASSES as i16 + score1).cast_unsigned();
    edge * bands(N) as u16 + ((center >> band_shift) & (bands(N) as u16 - 1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernels::{tail_lengths, test_samples};
    use proptest::prelude::*;

    #[test]
    fn chroma_taps_clamp_at_tile_edges_and_odd_widths() {
        fn check<T: ReconSample>(bits: u32) {
            let samples: Vec<_> = test_samples(134, bits, 9)
                .into_iter()
                .map(|x| T::try_from_u16(x).unwrap())
                .collect();
            for w in 1usize..=131 {
                let row = &samples[3..][..w];
                let limits: Vec<_> = (0..w)
                    .step_by(64)
                    .map(|x| (x as isize, ((x + 64).min(w) - 1) as isize))
                    .collect();
                for dx in -3..=3 {
                    let mut out = vec![T::default(); w.div_ceil(2)];
                    chroma_tap(crate::simd_backend(), row, &mut out, &limits, 32, dx);
                    for (x, y) in out.iter().enumerate() {
                        let (lo, hi) = limits[x / 32];
                        let pos = (2 * x as isize + dx).clamp(lo, hi);
                        assert_eq!(y.to_u16(), row[pos as usize].to_u16());
                    }
                }
            }
        }
        check::<u8>(8);
        check::<u16>(10);
    }

    /// The SIMD and scalar forms agree on the samples of `planes`, whose
    /// values fit `T`, with and without edge classes.
    fn check<T: ReconSample>(planes: &[Vec<u16>; 5], quant_step: u16) {
        let planes = planes.each_ref().map(|plane| -> Vec<T> {
            plane.iter().map(|&x| T::try_from_u16(x).unwrap()).collect()
        });
        let [center, tap0, tap1, source, filtered] = planes.each_ref().map(Vec::as_slice);
        let row = CcsoRow {
            center,
            tap0,
            tap1,
            source,
            filtered,
        };
        check_classes::<T, CLASSES>(row, quant_step);
        check_classes::<T, BO_CLASSES>(row, quant_step);
        check_band_only::<T>(row);
    }

    fn check_band_only<T: ReconSample>(row: CcsoRow<'_, T>) {
        let bits = if T::MAX_VALUE == 255 { 8 } else { 10 };
        let band_shift = bits - BO_BANDS.trailing_zeros();
        let mut expected = CcsoStats {
            sum: [0; BO_BANDS],
            count: [0; BO_BANDS],
        };
        let mut accumulator = CcsoAccumulator::<BO_BANDS>::new();
        for _ in 0..2 {
            accumulate_bands_scalar(
                (row.center, row.source, row.filtered),
                band_shift,
                &mut expected,
            );
            accumulator.add_bands(
                crate::simd_backend(),
                (row.center, row.source, row.filtered),
                band_shift,
            );
        }
        assert_eq!(accumulator.stats(), expected, "add_bands");
    }

    fn check_classes<T: ReconSample, const N: usize>(row: CcsoRow<'_, T>, quant_step: u16) {
        let bits = if T::MAX_VALUE == 255 { 8 } else { 10 };
        let band_shift = bits - bands(N).trailing_zeros();
        let mut expected = CcsoStats {
            sum: [0; N],
            count: [0; N],
        };
        let mut accumulator = CcsoAccumulator::new();
        for _ in 0..2 {
            accumulate_scalar(row, quant_step, band_shift, &mut expected);
            accumulator.add(crate::simd_backend(), row, quant_step, band_shift);
        }
        let len = row.rows()[0].len();
        assert_eq!(accumulator.stats(), expected, "{N} classes, {len} samples");
    }

    proptest! {
        #[test]
        fn simd_matches_scalar(
            seed in any::<u32>(),
            len in 0usize..80,
            quant_step in prop_oneof![Just(0u16), Just(8), Just(16), Just(48), Just(256)],
        ) {
            let planes = |bits| core::array::from_fn(|i| test_samples(len, bits, seed ^ i as u32));
            check::<u8>(&planes(8), quant_step);
            check::<u16>(&planes(10), quant_step);
        }
    }

    #[test]
    fn simd_matches_scalar_at_every_tail_length() {
        for len in tail_lengths(LANES) {
            let planes = |bits| core::array::from_fn(|i| test_samples(len + i, bits, i as u32));
            for quant_step in [0, 16] {
                check::<u8>(&planes(8), quant_step);
                check::<u16>(&planes(10), quant_step);
            }
        }
    }

    /// Taps above, at and below the quantization window land in classes 2, 1
    /// and 0, and the band is the top three bits of the centre.
    #[test]
    fn classes_follow_the_decoder_score() {
        let row = CcsoRow {
            center: &[512u16; 5],
            tap0: &[530, 512, 490, 528, 496],
            tap1: &[512, 400, 600, 529, 495],
            source: &[10, 20, 30, 7, 9],
            filtered: &[4, 25, 30, 0, 0],
        };
        let mut accumulator = CcsoAccumulator::<CLASSES>::new();
        accumulator.add(crate::simd_backend(), row, 16, 7);
        let stats = accumulator.stats();
        let class = |cls0: usize, cls1: usize| (cls0 * EDGE_CLASSES + cls1) * BANDS + 4;
        assert_eq!(stats.sum[class(2, 1)], 6);
        assert_eq!(stats.sum[class(1, 0)], -5 + 9);
        assert_eq!(stats.sum[class(1, 2)], 7);
        assert_eq!(stats.count[class(0, 2)], 1);
        assert_eq!(stats.count.iter().sum::<u32>(), 5);
    }

    /// The largest differences of one sign over the largest unit and more.
    #[test]
    fn sums_hold_the_largest_differences() {
        let (low, high) = ([0u16; 1024], [1023u16; 1024]);
        for (source, filtered, diff) in [(&low, &high, -1023), (&high, &low, 1023)] {
            let row = CcsoRow {
                center: &low[..],
                tap0: &low,
                tap1: &low,
                source,
                filtered,
            };
            let mut accumulator = CcsoAccumulator::<CLASSES>::new();
            for _ in 0..1024 {
                accumulator.add(crate::simd_backend(), row, 0, 7);
            }
            let stats = accumulator.stats();
            let class = (EDGE_CLASSES + 1) * BANDS;
            assert_eq!(stats.count[class], 1 << 20);
            assert_eq!(stats.sum[class], diff << 20);
        }
    }
}
