// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Normal equations of the Wiener-NS filter (§ 7.20.3).
//!
//! The filter adds `sum(coeff[k] * f[k]) / 2^7` to the centre `m`, where
//! `f[k]` is the tap difference of coefficient `k`. A least-squares fit of
//! `source - m` needs `A = sum(f f^T)` and `b = sum(f (source - m))`. The SIMD
//! form takes eight samples at a time in `i32` lanes, carries them across the
//! rows of a unit, and moves them to `i64` sums before they can overflow.

use fearless_simd::{Level, Simd, SimdBase, dispatch, i32x4, i32x8};

use super::{fresh_lanes, last_group, load_u16_as_i32};

const LANES: usize = 8;

/// The normal-equation sums of a set of samples over `n` coefficients.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WienerStats {
    /// `sum(f[i] * f[j])` for `i <= j`, row by row.
    a: Vec<i64>,
    /// `sum(f[i] * (source - m))`.
    pub(crate) b: Vec<i64>,
    /// Samples.
    pub(crate) samples: u64,
}

impl WienerStats {
    /// Empty sums over `n` coefficients.
    pub(crate) fn new(n: usize) -> Self {
        Self {
            a: vec![0; n * (n + 1) / 2],
            b: vec![0; n],
            samples: 0,
        }
    }

    /// The coefficient count.
    pub(crate) fn len(&self) -> usize {
        self.b.len()
    }

    /// `A[i][j]`.
    pub(crate) fn a(&self, i: usize, j: usize) -> i64 {
        let (i, j) = (i.min(j), i.max(j));
        self.a[i * self.len() - i * i.saturating_sub(1) / 2 + j - i]
    }

    /// Adds the samples of `other`, which has the same coefficients.
    pub(crate) fn add(&mut self, other: &Self) {
        for (sum, value) in self.a.iter_mut().zip(&other.a) {
            *sum += value;
        }
        for (sum, value) in self.b.iter_mut().zip(&other.b) {
            *sum += value;
        }
        self.samples += other.samples;
    }
}

/// Accumulates samples `range` of the rows one at a time.
#[cfg(test)]
fn accumulate_samples(
    features: &[&[i32]],
    target: &[i32],
    range: core::ops::Range<usize>,
    stats: &mut WienerStats,
) {
    stats.samples += range.len() as u64;
    for x in range {
        let mut pair = 0;
        for (i, fi) in features.iter().enumerate() {
            stats.b[i] += i64::from(fi[x] * target[x]);
            for fj in &features[i..] {
                stats.a[pair] += i64::from(fi[x] * fj[x]);
                pair += 1;
            }
        }
    }
}

/// The scalar reference of [`WienerAccumulator`].
#[cfg(test)]
pub(crate) fn accumulate_scalar(features: &[&[i32]], target: &[i32], stats: &mut WienerStats) {
    accumulate_samples(features, target, 0..target.len(), stats);
}

/// Adds `f[i] * t` and `f[i] * f[j]` (`i <= j`) of the `L` samples at `x`
/// to the lane sums.
#[expect(
    clippy::inline_always,
    reason = "the loop and the final group call it; out of line it loses the target features"
)]
#[inline(always)]
fn add_products<S, V, const L: usize, const N: usize>(
    simd: S,
    (pairs, cross): (&mut [[[i32; L]; N]; N], &mut [[i32; L]; N]),
    features: &[&[i32]; N],
    target: &[i32],
    x: usize,
) where
    S: Simd,
    V: SimdBase<S, Element = i32, Array = [i32; L]>,
{
    let add = |lanes: &mut [i32; L], product: V| {
        (V::load_array_ref(simd, lanes) + product).store_slice(lanes);
    };
    let mut f = [V::splat(simd, 0); N];
    for k in 0..N {
        f[k] = V::from_slice(simd, &features[k][x..x + L]);
    }
    let t = V::from_slice(simd, &target[x..x + L]);
    for i in 0..N {
        add(&mut cross[i], f[i] * t);
        for j in i..N {
            add(&mut pairs[i][j], f[i] * f[j]);
        }
    }
}

/// The final group ([`last_group`]) of the first `len` samples of the rows,
/// with the features of the lanes an earlier group took cleared, so they add
/// nothing.
#[inline]
fn last_rows<S, V, const L: usize, const N: usize>(
    simd: S,
    features: &[&[i32]; N],
    target: &[i32],
    len: usize,
) -> ([[i32; L]; N], [i32; L])
where
    S: Simd,
    V: SimdBase<S, Element = i32, Array = [i32; L]> + core::ops::BitAnd<Output = V>,
{
    let keep = V::load_array(simd, fresh_lanes(len % L));
    let mut rows = [[0; L]; N];
    for k in 0..N {
        let group = V::load_array_ref(simd, last_group(&features[k][..len], &mut [0; L]));
        (group & keep).store_slice(&mut rows[k]);
    }
    (rows, *last_group(&target[..len], &mut [0; L]))
}

/// The `i64` sum of `lanes`, which it zeroes.
fn drain<const L: usize>(lanes: &mut [i32; L]) -> i64 {
    core::mem::replace(lanes, [0; L])
        .iter()
        .map(|&lane| i64::from(lane))
        .sum()
}

/// The SIMD accumulation over `N` coefficients: `i32` lane sums carried
/// across rows, moved to `i64` before a lane can overflow.
pub(crate) struct WienerAccumulator<const N: usize> {
    pairs: [[[i32; LANES]; N]; N],
    cross: [[i32; LANES]; N],
    chunks: usize,
    budget: usize,
}

impl<const N: usize> WienerAccumulator<N> {
    /// An accumulator whose feature and target products are at most
    /// `max_product` in magnitude.
    pub(crate) fn new(max_product: u64) -> Self {
        Self {
            pairs: [[[0; LANES]; N]; N],
            cross: [[0; LANES]; N],
            chunks: 0,
            budget: (i32::MAX as u64 / max_product.max(1)).max(1) as usize,
        }
    }

    /// Accumulates the rows `features[k]` and `target`, which have the same
    /// length, into the lanes; a final group of its own dispatch adds the
    /// samples the whole groups do not cover.
    pub(crate) fn add(&mut self, features: &[&[i32]; N], target: &[i32], stats: &mut WienerStats) {
        let len = target.len();
        let mut x = 0;
        stats.samples += len as u64;
        dispatch!(Level::baseline(), simd => while x + LANES <= len {
            if self.chunks == self.budget {
                self.flush(stats);
            }
            let lanes = (&mut self.pairs, &mut self.cross);
            add_products::<_, i32x8<_>, LANES, N>(simd, lanes, features, target, x);
            x += LANES;
            self.chunks += 1;
        });
        if !len.is_multiple_of(LANES) {
            if self.chunks == self.budget {
                self.flush(stats);
            }
            dispatch!(Level::baseline(), simd => {
                let (rows, target) = last_rows::<_, i32x8<_>, LANES, N>(simd, features, target, len);
                let rows = core::array::from_fn(|k| rows[k].as_slice());
                let lanes = (&mut self.pairs, &mut self.cross);
                add_products::<_, i32x8<_>, LANES, N>(simd, lanes, &rows, &target, 0);
            });
            self.chunks += 1;
        }
    }

    /// Moves the lane sums into `stats`.
    pub(crate) fn flush(&mut self, stats: &mut WienerStats) {
        let mut pair = 0;
        for i in 0..N {
            stats.b[i] += drain(&mut self.cross[i]);
            for j in i..N {
                stats.a[pair] += drain(&mut self.pairs[i][j]);
                pair += 1;
            }
        }
        self.chunks = 0;
    }
}

/// Samples of a row that share a § 7.20.4 class: one 4x4 cell.
const CELL: usize = 4;

/// The SIMD accumulation of samples into per-class normal equations: each
/// run of four samples of one cell adds to its class's `i32` lanes, which
/// move to `i64` before they can overflow.
pub(crate) struct WienerClassAccumulator<const N: usize> {
    pairs: Vec<[[[i32; CELL]; N]; N]>,
    cross: Vec<[[i32; CELL]; N]>,
    chunks: Vec<usize>,
    touched: Vec<usize>,
    budget: usize,
}

impl<const N: usize> WienerClassAccumulator<N> {
    /// An accumulator of `classes` classes whose feature and target products
    /// are at most `max_product` in magnitude.
    pub(crate) fn new(classes: usize, max_product: u64) -> Self {
        Self {
            pairs: vec![[[[0; CELL]; N]; N]; classes],
            cross: vec![[[0; CELL]; N]; classes],
            chunks: vec![0; classes],
            touched: Vec::new(),
            budget: (i32::MAX as u64 / max_product.max(1)).max(1) as usize,
        }
    }

    /// Accumulates the rows `features[k]` and `target`, whose samples
    /// `4 * i .. 4 * i + 4` have class `cells[i]`, into the lanes; a final
    /// cell of its own dispatch adds the samples the whole cells do not cover.
    pub(crate) fn add(
        &mut self,
        features: &[&[i32]; N],
        target: &[i32],
        cells: &[u8],
        stats: &mut [WienerStats],
    ) {
        let len = target.len();
        dispatch!(Level::baseline(), simd => {
            for (i, &class) in cells.iter().enumerate().take(len / CELL) {
                let class = usize::from(class);
                if self.chunks[class] == self.budget {
                    self.flush_class(class, stats);
                }
                if self.chunks[class] == 0 {
                    self.touched.push(class);
                }
                let lanes = (&mut self.pairs[class], &mut self.cross[class]);
                add_products::<_, i32x4<_>, CELL, N>(simd, lanes, features, target, i * CELL);
                self.chunks[class] += 1;
                stats[class].samples += CELL as u64;
            }
        });
        let fresh = len % CELL;
        if let Some(&class) = cells.get(len / CELL).filter(|_| fresh != 0) {
            let class = usize::from(class);
            if self.chunks[class] == self.budget {
                self.flush_class(class, stats);
            }
            if self.chunks[class] == 0 {
                self.touched.push(class);
            }
            dispatch!(Level::baseline(), simd => {
                let (rows, target) = last_rows::<_, i32x4<_>, CELL, N>(simd, features, target, len);
                let rows = core::array::from_fn(|k| rows[k].as_slice());
                let lanes = (&mut self.pairs[class], &mut self.cross[class]);
                add_products::<_, i32x4<_>, CELL, N>(simd, lanes, &rows, &target, 0);
            });
            self.chunks[class] += 1;
            stats[class].samples += fresh as u64;
        }
    }

    /// Moves the lane sums of every class into `stats` and returns the classes
    /// with samples since the last call, sorted.
    pub(crate) fn flush(&mut self, stats: &mut [WienerStats]) -> Vec<usize> {
        let mut touched = core::mem::take(&mut self.touched);
        for &class in &touched {
            self.flush_class(class, stats);
        }
        touched.sort_unstable();
        touched.dedup();
        touched
    }

    fn flush_class(&mut self, class: usize, stats: &mut [WienerStats]) {
        let (pairs, cross, stats) = (
            &mut self.pairs[class],
            &mut self.cross[class],
            &mut stats[class],
        );
        let mut pair = 0;
        for i in 0..N {
            stats.b[i] += drain(&mut cross[i]);
            for lanes in &mut pairs[i][i..] {
                stats.a[pair] += drain(lanes);
                pair += 1;
            }
        }
        self.chunks[class] = 0;
    }
}

/// `plus + minus - 2 * centre` per sample into `out`, the length of the
/// shortest input: the symmetric tap pair feature of the Wiener-NS fit.
pub(crate) fn pair_features(plus: &[u16], minus: &[u16], centre: &[u16], out: &mut Vec<i32>) {
    let n = plus.len().min(minus.len()).min(centre.len());
    out.clear();
    out.reserve(n);
    let p = plus[..n].as_chunks::<WIDE>().0;
    let m = minus[..n].as_chunks::<WIDE>().0;
    let c = centre[..n].as_chunks::<WIDE>().0;
    dispatch!(Level::baseline(), simd => for ((p, m), c) in p.iter().zip(m).zip(c) {
        let mut lanes = [0; WIDE];
        for (half, lanes) in lanes.chunks_exact_mut(LANES).enumerate() {
            let wide = |v: &[u16; WIDE]| load_u16_as_i32(simd, &v[half * LANES..]);
            (wide(p) + wide(m) - wide(c) * 2).store_slice(lanes);
        }
        out.extend_from_slice(&lanes);
    });
    weighted_last([&plus[..n], &minus[..n], &centre[..n]], [1, 1, -2], out);
}

/// Feature rows take 16 samples a step.
const WIDE: usize = 2 * LANES;

/// Appends to `out` `Σ weights[k] · rows[k][x]` of the samples of the equal
/// rows that the whole groups of 16 do not cover, from a final group
/// ([`last_group`]) of its own dispatch.
fn weighted_last<const K: usize>(rows: [&[u16]; K], weights: [i32; K], out: &mut Vec<i32>) {
    let n = rows[0].len();
    let fresh = n % WIDE;
    if fresh == 0 {
        return;
    }
    if n > WIDE {
        let lanes = weighted_group(rows.map(|row| &row[n - WIDE..]), weights);
        out.truncate(n - WIDE);
        out.extend_from_slice(&lanes);
    } else {
        let pads = rows.map(|row| *last_group(row, &mut [0; WIDE]));
        let lanes = weighted_group(pads.each_ref().map(|pad| &pad[..]), weights);
        out.extend_from_slice(&lanes[WIDE - fresh..]);
    }
}

/// `Σ weights[k] · groups[k][x]` of 16 samples.
fn weighted_group<const K: usize>(groups: [&[u16]; K], weights: [i32; K]) -> [i32; WIDE] {
    dispatch!(Level::baseline(), simd => {
        let mut lanes = [0; WIDE];
        for half in [0, LANES] {
            let mut sum = i32x8::splat(simd, 0);
            for k in 0..K {
                sum += load_u16_as_i32(simd, &groups[k][half..]) * weights[k];
            }
            sum.store_slice(&mut lanes[half..half + LANES]);
        }
        lanes
    })
}

#[cfg(test)]
fn pair_features_scalar(plus: &[u16], minus: &[u16], centre: &[u16], out: &mut Vec<i32>) {
    out.clear();
    out.extend(
        plus.iter()
            .zip(minus)
            .zip(centre)
            .map(|((&p, &m), &c)| i32::from(p) + i32::from(m) - 2 * i32::from(c)),
    );
}

/// `a - b` per sample into `out`, the length of the shorter input.
pub(crate) fn differences(a: &[u16], b: &[u16], out: &mut Vec<i32>) {
    let n = a.len().min(b.len());
    out.clear();
    out.reserve(n);
    let (a, b) = (&a[..n], &b[..n]);
    let (a_groups, b_groups) = (a.as_chunks::<WIDE>().0, b.as_chunks::<WIDE>().0);
    dispatch!(Level::baseline(), simd => for (a, b) in a_groups.iter().zip(b_groups) {
        let mut lanes = [0; WIDE];
        for (half, lanes) in lanes.chunks_exact_mut(LANES).enumerate() {
            let wide = |v: &[u16; WIDE]| load_u16_as_i32(simd, &v[half * LANES..]);
            (wide(a) - wide(b)).store_slice(lanes);
        }
        out.extend_from_slice(&lanes);
    });
    weighted_last([a, b], [1, -1], out);
}

#[cfg(test)]
fn differences_scalar(a: &[u16], b: &[u16], out: &mut Vec<i32>) {
    out.clear();
    out.extend(a.iter().zip(b).map(|(&a, &b)| i32::from(a) - i32::from(b)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernels::{tail_lengths, test_samples};
    use proptest::prelude::*;

    /// `(coefficients, bound, rows of (features, target))`.
    type Case = (usize, i32, Vec<(Vec<Vec<i32>>, Vec<i32>)>);

    proptest! {
        /// Asymmetric rows of different lengths, any sample value.
        #[test]
        fn feature_rows_match_scalar(
            a in proptest::collection::vec(any::<u16>(), 0..80),
            b in proptest::collection::vec(any::<u16>(), 0..80),
            c in proptest::collection::vec(any::<u16>(), 0..80),
        ) {
            let (mut simd, mut scalar) = (vec![5], vec![6]);
            pair_features(&a, &b, &c, &mut simd);
            pair_features_scalar(&a, &b, &c, &mut scalar);
            prop_assert_eq!(&simd, &scalar);
            differences(&a, &c, &mut simd);
            differences_scalar(&a, &c, &mut scalar);
            prop_assert_eq!(simd, scalar);
        }
    }

    fn case() -> impl Strategy<Value = Case> {
        (
            8u32..=12,
            0usize..300,
            1usize..4,
            prop_oneof![Just(16usize), Just(18)],
        )
            .prop_flat_map(|(bits, width, rows, n)| {
                let max = (1i32 << bits) - 1;
                let row = (
                    proptest::collection::vec(
                        proptest::collection::vec(-2 * max..=2 * max, width),
                        n,
                    ),
                    proptest::collection::vec(-max..=max, width),
                );
                (Just(n), Just(max), proptest::collection::vec(row, rows))
            })
    }

    fn run_n<const N: usize>(
        max: i32,
        rows: &[(Vec<Vec<i32>>, Vec<i32>)],
    ) -> (WienerStats, WienerStats) {
        let (mut scalar, mut simd) = (WienerStats::new(N), WienerStats::new(N));
        let mut lanes = WienerAccumulator::<N>::new(4 * (max as u64).pow(2));
        for (features, target) in rows {
            let features: [&[i32]; N] = core::array::from_fn(|k| features[k].as_slice());
            accumulate_scalar(&features, target, &mut scalar);
            lanes.add(&features, target, &mut simd);
        }
        lanes.flush(&mut simd);
        (scalar, simd)
    }

    fn run(n: usize, max: i32, rows: &[(Vec<Vec<i32>>, Vec<i32>)]) -> (WienerStats, WienerStats) {
        if n == 16 {
            run_n::<16>(max, rows)
        } else {
            run_n::<18>(max, rows)
        }
    }

    proptest! {
        #[test]
        fn class_simd_matches_scalar(
            (_, max, rows) in case(),
            seed in any::<u64>(),
        ) {
            let classes = 7usize;
            let mut state = seed | 1;
            let mut next = move || {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state % classes as u64) as u8
            };
            let n = rows.first().map_or(16, |row| row.0.len());
            let (mut scalar, mut simd) = (vec![WienerStats::new(n); classes], vec![WienerStats::new(n); classes]);
            let mut touched = Vec::new();
            if n == 16 {
                let mut lanes = WienerClassAccumulator::<16>::new(classes, 4 * (max as u64).pow(2));
                for (features, target) in &rows {
                    let cells: Vec<u8> = (0..target.len().div_ceil(4)).map(|_| next()).collect();
                    let features: [&[i32]; 16] = core::array::from_fn(|k| features[k].as_slice());
                    for (x, &t) in target.iter().enumerate() {
                        let one: [&[i32]; 16] = core::array::from_fn(|k| &features[k][x..=x]);
                        accumulate_scalar(&one, &[t], &mut scalar[usize::from(cells[x / 4])]);
                    }
                    lanes.add(&features, target, &cells, &mut simd);
                }
                touched = lanes.flush(&mut simd);
            }
            prop_assert_eq!(&scalar, &simd);
            prop_assert!(touched.windows(2).all(|pair| pair[0] < pair[1]));
        }

        #[test]
        fn simd_matches_scalar((n, max, rows) in case()) {
            let (scalar, simd) = run(n, max, &rows);
            prop_assert_eq!(scalar, simd);
        }
    }

    /// Full-range 12-bit features of one sign over long rows reach the flush
    /// bound without overflow.
    #[test]
    fn extreme_rows_do_not_overflow() {
        let width = 8 * 40 + 5;
        let rows = vec![(vec![vec![8190; width]; 16], vec![-4095; width]); 3];
        let (scalar, simd) = run(16, 4095, &rows);
        assert_eq!(scalar, simd);
        assert_eq!(scalar.a(0, 15), 8190i64.pow(2) * 3 * width as i64);
    }

    #[test]
    fn simd_matches_scalar_at_every_tail_length() {
        for bits in [8u32, 10] {
            let max = (1i32 << bits) - 1;
            for len in tail_lengths(2 * LANES) {
                let row = |seed: u32, scale: i32| -> Vec<i32> {
                    test_samples(len, bits, seed)
                        .iter()
                        .map(|&x| scale * (i32::from(x) - max / 2))
                        .collect()
                };
                let rows: Vec<Vec<i32>> = (0..16).map(|k| row(k, 4)).collect();
                let target = row(99, 2);
                let features: [&[i32]; 16] = core::array::from_fn(|k| rows[k].as_slice());
                let (mut scalar, mut simd) = (WienerStats::new(16), WienerStats::new(16));
                let mut lanes = WienerAccumulator::<16>::new(4 * (max as u64).pow(2));
                accumulate_scalar(&features, &target, &mut scalar);
                lanes.add(&features, &target, &mut simd);
                lanes.flush(&mut simd);
                assert_eq!(simd, scalar, "{bits}-bit, {len}");
                let cells: Vec<u8> = (0..len.div_ceil(CELL) as u8).map(|i| i % 3).collect();
                let mut scalar = vec![WienerStats::new(16); 3];
                for (x, &t) in target.iter().enumerate() {
                    let one: [&[i32]; 16] = core::array::from_fn(|k| &features[k][x..=x]);
                    accumulate_scalar(&one, &[t], &mut scalar[usize::from(cells[x / CELL])]);
                }
                let mut simd = vec![WienerStats::new(16); 3];
                let mut lanes = WienerClassAccumulator::<16>::new(3, 4 * (max as u64).pow(2));
                lanes.add(&features, &target, &cells, &mut simd);
                let touched = lanes.flush(&mut simd);
                assert_eq!(simd, scalar, "{bits}-bit, {len}");
                assert_eq!(touched.len(), len.div_ceil(CELL).min(3));
                let (a, b, c) = (
                    test_samples(len, bits, 1),
                    test_samples(len + 1, bits, 2),
                    test_samples(len + 2, bits, 3),
                );
                let (mut simd, mut scalar) = (vec![5], vec![6]);
                pair_features(&a, &b, &c, &mut simd);
                pair_features_scalar(&a, &b, &c, &mut scalar);
                assert_eq!(simd, scalar, "{bits}-bit, {len}");
                differences(&c, &a, &mut simd);
                differences_scalar(&c, &a, &mut scalar);
                assert_eq!(simd, scalar, "{bits}-bit, {len}");
            }
        }
    }

    /// A class that only the last, partial cell of a row reaches is returned
    /// by `flush` with its samples, as the caller copies and resets only the
    /// returned classes.
    #[test]
    fn flush_returns_a_class_only_a_partial_cell_reaches() {
        let rows: Vec<Vec<i32>> = (0..16)
            .map(|k| (0..6).map(|x| k + x - 3).collect())
            .collect();
        let features: [&[i32]; 16] = core::array::from_fn(|k| rows[k].as_slice());
        let target = [1, -2, 3, -4, 5, -6];
        let mut stats = vec![WienerStats::new(16); 2];
        let mut lanes = WienerClassAccumulator::<16>::new(2, 1 << 20);
        lanes.add(&features, &target, &[0, 1], &mut stats);
        assert_eq!(lanes.flush(&mut stats), [0, 1]);
        assert_eq!((stats[0].samples, stats[1].samples), (4, 2));
    }
}
