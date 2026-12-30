// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Normal equations of the Wiener-NS filter (§ 7.20.3).
//!
//! The filter adds `sum(coeff[k] * f[k]) / 2^7` to the centre `m`, where
//! `f[k]` is the tap difference of coefficient `k`. A least-squares fit of
//! `source - m` needs `A = sum(f f^T)` and `b = sum(f (source - m))`: the
//! products of every two of the signals `f[0], .., f[N - 1], source - m`.
//!
//! The unit of work is a cell of 4x4 samples, which has one § 7.20.4 class and
//! fills one vector of `i16` lanes per signal. Cells of one class wait until a
//! batch is full, and then each signal multiplies the ones after it with all
//! sums in registers.

use fearless_simd::{Simd, SimdBase as _, SimdInt as _, i16x16, i32x8, u16x16};
use splot_recon::{ReconSample, WIENER_NS_CONFIG_UV, WIENER_NS_CONFIG_Y_PAIRS};

use super::distortion::load4x4;

/// Side of a cell.
pub(crate) const CELL: usize = 4;
/// Cells of a full batch: the most whose products of 10-bit samples, up to
/// `(2 * 1023)^2`, sum to an `i32`.
const BATCH: usize = 32;

/// The normal-equation sums of a set of samples over `n` coefficients.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WienerStats {
    n: usize,
    /// `sum(s[i] * s[(i + d) % (n + 1)])` for `d <= n / 2`, signal by signal.
    /// As `n` is even, that is each pair of the `n + 1` signals once.
    sums: Vec<i64>,
    /// Samples.
    pub(crate) samples: u64,
}

impl WienerStats {
    /// Empty sums over `n` coefficients.
    pub(crate) fn new(n: usize) -> Self {
        Self {
            n,
            sums: vec![0; (n + 1) * (n / 2 + 1)],
            samples: 0,
        }
    }

    /// The coefficient count.
    pub(crate) fn len(&self) -> usize {
        self.n
    }

    /// The place in `sums` of the products of the signals `i` and `j`.
    fn pair(&self, i: usize, j: usize) -> usize {
        let (signals, reach) = (self.n + 1, self.n / 2 + 1);
        let ahead = if i <= j { j - i } else { j + signals - i };
        if ahead < reach {
            i * reach + ahead
        } else {
            j * reach + signals - ahead
        }
    }

    /// `A[i][j] = sum(f[i] * f[j])`.
    pub(crate) fn a(&self, i: usize, j: usize) -> i64 {
        self.sums[self.pair(i, j)]
    }

    /// `b[i] = sum(f[i] * (source - m))`.
    pub(crate) fn b(&self, i: usize) -> i64 {
        self.sums[self.pair(i, self.n)]
    }

    /// Adds the samples of `other`, which has the same coefficients.
    pub(crate) fn add(&mut self, other: &Self) {
        for (sum, value) in self.sums.iter_mut().zip(&other.sums) {
            *sum += value;
        }
        self.samples += other.samples;
    }
}

/// Adds the samples of the rows one at a time.
#[cfg(test)]
pub(crate) fn accumulate_scalar(features: &[&[i32]], target: &[i32], stats: &mut WienerStats) {
    stats.samples += target.len() as u64;
    for x in 0..target.len() {
        let signal = |i: usize| i64::from(features.get(i).map_or(target[x], |row| row[x]));
        for i in 0..=features.len() {
            for j in i..=features.len() {
                let pair = stats.pair(i, j);
                stats.sums[pair] += signal(i) * signal(j);
            }
        }
    }
}

/// The signals of a cell, and past them again the first ones, so that the
/// signals a signal multiplies follow it.
type Cell<const ROWS: usize> = [[i16; CELL * CELL]; ROWS];

/// The normal equations of one class of cells over `N` coefficients, with
/// `REACH = N / 2 + 1` products per signal and `ROWS = N + REACH`.
pub(crate) struct WienerAccumulator<const N: usize, const REACH: usize, const ROWS: usize> {
    /// Room for up to [`BATCH`] cells, the first `waiting` of them taken.
    cells: Vec<Cell<ROWS>>,
    backend: Option<splot_core::simd::SimdBackend>,
    waiting: usize,
    stats: WienerStats,
}

/// Accumulates the cells of [`add_luma`].
pub(crate) type LumaAccumulator = WienerAccumulator<16, 9, 25>;
/// Accumulates the cells of [`add_chroma`].
pub(crate) type ChromaAccumulator = WienerAccumulator<18, 10, 28>;

impl<const N: usize, const REACH: usize, const ROWS: usize> WienerAccumulator<N, REACH, ROWS> {
    pub(crate) fn new(backend: Option<splot_core::simd::SimdBackend>) -> Self {
        const { assert!(N.is_multiple_of(2) && REACH == N / 2 + 1 && ROWS == N + REACH) };
        Self {
            cells: Vec::new(),
            backend,
            waiting: 0,
            stats: WienerStats::new(N),
        }
    }

    /// Whether no cell arrived since the last [`Self::take`].
    pub(crate) fn is_empty(&self) -> bool {
        self.stats.samples == 0
    }

    /// The sums of the cells since the last call.
    pub(crate) fn take(&mut self) -> WienerStats {
        self.drain();
        core::mem::replace(&mut self.stats, WienerStats::new(N))
    }

    /// The place of a new cell with `samples` visible samples.
    #[inline]
    fn next(&mut self, samples: usize) -> &mut Cell<ROWS> {
        if self.waiting == self.cells.len() {
            self.make_room();
        }
        self.stats.samples += samples as u64;
        self.waiting += 1;
        &mut self.cells[self.waiting - 1]
    }

    /// Doubles the room up to a batch, as few classes ever fill one, and
    /// empties a full batch.
    #[cold]
    fn make_room(&mut self) {
        let room = self.cells.len();
        if room == BATCH {
            self.drain();
        } else {
            let room = (2 * room).clamp(4, BATCH);
            self.cells.resize(room, [[0; CELL * CELL]; ROWS]);
        }
    }

    /// Adds the products of the waiting cells to the sums.
    #[inline(never)]
    fn drain(&mut self) {
        let cells = &self.cells[..self.waiting];
        if cells.is_empty() {
            return;
        }
        super::encode_simd!(self.backend, simd => {
            for (i, sums) in self.stats.sums.as_chunks_mut::<REACH>().0.iter_mut().enumerate() {
                let mut lanes = [i32x8::splat(simd, 0); REACH];
                for cell in cells {
                    let signal = i16x16::load_array_ref(simd, &cell[i]);
                    for ahead in 0..REACH {
                        let other = i16x16::load_array_ref(simd, &cell[i + ahead]);
                        lanes[ahead] = super::distortion::add_products(lanes[ahead], signal, other);
                    }
                }
                for (sum, lanes) in sums.iter_mut().zip(lanes) {
                    *sum += i64::from(lanes.reduce_sum());
                }
            }
        });
        self.waiting = 0;
    }
}

/// The rows of a row of cells: `window` holds the filter input from the reach
/// of the taps, `(SIDE - CELL) / 2` samples, above and left of the first cell
/// to as far below and right of the last one.
pub(crate) struct CellRow<'a, T, const SIDE: usize> {
    pub(crate) window: [&'a [T]; SIDE],
    pub(crate) source: [&'a [T]; CELL],
    /// Visible columns and rows. The equations leave out the other samples,
    /// which the rows hold as well when a cell is visible in part.
    pub(crate) visible: (usize, usize),
}

impl<'a, T: ReconSample, const SIDE: usize> CellRow<'a, T, SIDE> {
    /// Calls `visit` with the index, the window and the source samples of
    /// each cell, and its visible columns and rows.
    #[expect(clippy::inline_always, reason = "retain SIMD target features")]
    #[inline(always)]
    fn for_each(
        &self,
        mut visit: impl FnMut(usize, [&'a [T; SIDE]; SIDE], [&'a [T; CELL]; CELL], (usize, usize)),
    ) {
        let width = self.visible.0.next_multiple_of(CELL);
        let window = self.window.map(|row| &row[..width + SIDE - CELL]);
        let source = self.source.map(|row| &row[..width]);
        for (i, x) in (0..width).step_by(CELL).enumerate() {
            let visible = ((self.visible.0 - x).min(CELL), self.visible.1.min(CELL));
            visit(i, cells_at(window, x), cells_at(source, x), visible);
        }
    }
}

/// The `N` samples from column `x` of each row.
#[expect(
    clippy::inline_always,
    reason = "its checks fold into those of the caller"
)]
#[inline(always)]
fn cells_at<T, const N: usize>(rows: [&[T]; N], x: usize) -> [&[T; N]; N] {
    rows.map(
        #[inline(always)]
        |row| &row[x..].as_chunks().0[0],
    )
}

/// The samples of the cell in the middle of `window`, moved by `(dy, dx)`.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn tap<S: Simd, T: ReconSample, const SIDE: usize>(
    simd: S,
    window: &[&[T; SIDE]; SIDE],
    (dy, dx): (isize, isize),
) -> u16x16<S> {
    let reach = (SIDE - CELL) / 2;
    let (y, x) = (reach.wrapping_add_signed(dy), reach.wrapping_add_signed(dx));
    load4x4(
        simd,
        core::array::from_fn(
            #[inline(always)]
            |i| &window[y + i][x..].as_chunks().0[0],
        ),
    )
}

/// Stores signal `k` of a cell of `N` features.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn put<S: Simd, const N: usize, const ROWS: usize>(
    cell: &mut Cell<ROWS>,
    k: usize,
    signal: u16x16<S>,
) {
    let signal = signal.cast_signed();
    signal.store_array(&mut cell[k]);
    if let Some(again) = cell.get_mut(N + 1 + k) {
        signal.store_array(again);
    }
}

/// Calls `visit` with the index and the position of each tap. In a loop the
/// positions would not be constants, and each load would check its bounds.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn each_tap(taps: &[(isize, isize, usize)], mut visit: impl FnMut(usize, (isize, isize))) {
    let mut call = {
        #[inline(always)]
        |k: usize| {
            if let Some(&(dy, dx, _)) = taps.get(k) {
                visit(k, (dy, dx));
            }
        }
    };
    const { assert!(WIENER_NS_CONFIG_Y_PAIRS.len() <= 16 && WIENER_NS_CONFIG_UV.len() <= 16) };
    call(0);
    call(1);
    call(2);
    call(3);
    call(4);
    call(5);
    call(6);
    call(7);
    call(8);
    call(9);
    call(10);
    call(11);
    call(12);
    call(13);
    call(14);
    call(15);
}

/// Clears the samples of `cell` past its `columns` and `rows`.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn hide<S: Simd, const ROWS: usize>(
    simd: S,
    (columns, rows): (usize, usize),
    cell: &mut Cell<ROWS>,
) {
    if (columns, rows) == (CELL, CELL) {
        return;
    }
    let visible = |i: usize| -i16::from(i % CELL < columns && i / CELL < rows);
    let visible = i16x16::load_array(simd, core::array::from_fn(visible));
    for signal in cell {
        (i16x16::load_array_ref(simd, signal) & visible).store_array(signal);
    }
}

/// Adds each luma cell to the accumulator of its class: the features are
/// `s(tap) + s(-tap) - 2m` over [`WIENER_NS_CONFIG_Y_PAIRS`].
pub(crate) fn add_luma<T: ReconSample>(
    row: &CellRow<'_, T, 12>,
    classes: &[u8],
    accumulators: &mut [LumaAccumulator],
) {
    let backend = accumulators
        .first()
        .and_then(|accumulator| accumulator.backend);
    super::encode_simd!(backend, simd => row.for_each(
        #[inline(always)]
        |i, window, source, visible| {
            let cell = accumulators[usize::from(classes[i])].next(visible.0 * visible.1);
            let centre = tap(simd, &window, (0, 0));
            each_tap(
                &WIENER_NS_CONFIG_Y_PAIRS,
                #[inline(always)]
                |k, (dy, dx)| {
                    let pair = tap(simd, &window, (dy, dx)) + tap(simd, &window, (-dy, -dx));
                    put::<_, 16, 25>(cell, k, pair - (centre + centre));
                },
            );
            put::<_, 16, 25>(cell, 16, load4x4(simd, source) - centre);
            hide(simd, visible, cell);
        },
    ));
}

/// Adds the cells of a chroma plane: the features are its
/// `s(tap) + s(-tap) - 2m` over the pairs of [`WIENER_NS_CONFIG_UV`] and then
/// `s(tap) - m` over all its taps in `luma`, the § 7.20.3 luma samples in the
/// place of the window, which the decoder computes as `u16` for each `T`.
pub(crate) fn add_chroma<T: ReconSample>(
    row: &CellRow<'_, T, 8>,
    luma: [&[u16]; 8],
    accumulator: &mut ChromaAccumulator,
) {
    super::encode_simd!(accumulator.backend, simd => row.for_each(
        #[inline(always)]
        |i, window, source, visible| {
            let cell = accumulator.next(visible.0 * visible.1);
            let luma = cells_at(luma, CELL * i);
            let (centre, luma_centre) = (tap(simd, &window, (0, 0)), tap(simd, &luma, (0, 0)));
            each_tap(
                &WIENER_NS_CONFIG_UV,
                #[inline(always)]
                |k, (dy, dx)| {
                    if k % 2 == 0 {
                        let pair = tap(simd, &window, (dy, dx)) + tap(simd, &window, (-dy, -dx));
                        put::<_, 18, 28>(cell, k / 2, pair - (centre + centre));
                    }
                    put::<_, 18, 28>(cell, WIENER_NS_CONFIG_UV.len() / 2 + k, tap(simd, &luma, (dy, dx)) - luma_centre);
                },
            );
            put::<_, 18, 28>(cell, 18, load4x4(simd, source) - centre);
            hide(simd, visible, cell);
        },
    ));
}

/// Calls `visit` with the source sample and the `(y, x)` of each visible
/// sample of `row`.
#[cfg(test)]
fn each_sample<T: ReconSample, const SIDE: usize>(
    row: &CellRow<'_, T, SIDE>,
    mut visit: impl FnMut(i32, (usize, usize)),
) {
    for y in 0..row.visible.1.min(CELL) {
        for x in 0..row.visible.0 {
            visit(i32::from(row.source[y][x].to_u16()), (y, x));
        }
    }
}

/// The samples of `window` at a tap `(dy, dx)` of the cell sample `(y, x)`.
#[cfg(test)]
fn taps_at<T: ReconSample, const SIDE: usize>(
    window: &[&[T]; SIDE],
    (y, x): (usize, usize),
) -> impl Fn(isize, isize) -> i32 {
    let reach = (SIDE - CELL) / 2;
    move |dy, dx| {
        let row = window[(y + reach).wrapping_add_signed(dy)];
        i32::from(row[(x + reach).wrapping_add_signed(dx)].to_u16())
    }
}

/// The scalar reference of [`add_luma`].
#[cfg(test)]
pub(crate) fn add_luma_scalar<T: ReconSample>(
    row: &CellRow<'_, T, 12>,
    classes: &[u8],
    stats: &mut [WienerStats],
) {
    each_sample(row, |source, at| {
        let tap = taps_at(&row.window, at);
        let centre = tap(0, 0);
        let features =
            WIENER_NS_CONFIG_Y_PAIRS.map(|(dy, dx, _)| [tap(dy, dx) + tap(-dy, -dx) - 2 * centre]);
        accumulate_scalar(
            &features.each_ref().map(<[i32; 1]>::as_slice),
            &[source - centre],
            &mut stats[usize::from(classes[at.1 / CELL])],
        );
    });
}

/// The scalar reference of [`add_chroma`].
#[cfg(test)]
pub(crate) fn add_chroma_scalar<T: ReconSample>(
    row: &CellRow<'_, T, 8>,
    luma: [&[u16]; 8],
    stats: &mut WienerStats,
) {
    each_sample(row, |source, at| {
        let (tap, luma) = (taps_at(&row.window, at), taps_at(&luma, at));
        let centre = tap(0, 0);
        let pairs = WIENER_NS_CONFIG_UV
            .iter()
            .step_by(2)
            .map(|&(dy, dx, _)| [tap(dy, dx) + tap(-dy, -dx) - 2 * centre]);
        let differences = WIENER_NS_CONFIG_UV
            .iter()
            .map(|&(dy, dx, _)| [luma(dy, dx) - luma(0, 0)]);
        let features: Vec<_> = pairs.chain(differences).collect();
        let features: Vec<_> = features.iter().map(<[i32; 1]>::as_slice).collect();
        accumulate_scalar(&features, &[source - centre], stats);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernels::test_samples;
    use proptest::prelude::*;

    const CLASSES: usize = 3;

    /// Splits `plane` into `SIDE` rows.
    fn rows<T, const SIDE: usize>(plane: &[T]) -> [&[T]; SIDE] {
        let mut rows = plane.chunks_exact(plane.len() / SIDE);
        core::array::from_fn(|_| rows.next().unwrap())
    }

    /// Adds a row of `classes.len()` cells whose samples `plane` returns by
    /// their number, once as luma and once as chroma, and compares the sums
    /// with the scalar references. Each row of samples ends where its slice
    /// ends.
    fn check<T: ReconSample>(
        classes: &[u8],
        visible: (usize, usize),
        mut plane: impl FnMut(usize) -> Vec<u16>,
    ) {
        let width = CELL * classes.len();
        let mut plane = |side: usize| -> Vec<T> {
            let samples = plane(side * (width + side - CELL)).into_iter();
            samples.map(|x| T::try_from_u16(x).unwrap()).collect()
        };
        let (luma, chroma) = (plane(12), plane(8));
        let chroma_luma: Vec<u16> = plane(8).into_iter().map(T::to_u16).collect();
        let source = plane(CELL);
        let row = CellRow {
            window: rows(&luma),
            source: rows(&source),
            visible,
        };
        let mut accumulators: [_; CLASSES] =
            core::array::from_fn(|_| LumaAccumulator::new(crate::simd_backend()));
        let mut expected: [_; CLASSES] = core::array::from_fn(|_| WienerStats::new(16));
        for _ in 0..2 {
            add_luma(&row, classes, &mut accumulators);
            add_luma_scalar(&row, classes, &mut expected);
        }
        for (accumulator, expected) in accumulators.iter_mut().zip(&expected) {
            assert_eq!(accumulator.is_empty(), expected.samples == 0);
            assert_eq!(&accumulator.take(), expected, "luma {visible:?}");
            assert_eq!(accumulator.take(), WienerStats::new(16));
        }

        let row = CellRow {
            window: rows(&chroma),
            source: rows(&source),
            visible,
        };
        let mut accumulator = ChromaAccumulator::new(crate::simd_backend());
        let mut expected = WienerStats::new(18);
        add_chroma(&row, rows(&chroma_luma), &mut accumulator);
        add_chroma_scalar(&row, rows(&chroma_luma), &mut expected);
        assert_eq!(accumulator.take(), expected, "chroma {visible:?}");
    }

    /// Classes of the cells, and visible columns and rows that reach the last.
    fn cells() -> impl Strategy<Value = (Vec<u8>, (usize, usize))> {
        (
            proptest::collection::vec(0..CLASSES as u8, 1..40),
            0..CELL,
            1..=6usize,
        )
            .prop_map(|(classes, hidden, rows)| {
                let columns = CELL * classes.len() - hidden;
                (classes, (columns, rows))
            })
    }

    proptest! {
        #[test]
        fn cells_match_scalar((classes, visible) in cells(), seed in any::<u32>()) {
            let mut seeds = seed..;
            check::<u8>(&classes, visible, |n| test_samples(n, 8, seeds.next().unwrap()));
            check::<u16>(&classes, visible, |n| test_samples(n, 10, seeds.next().unwrap()));
        }
    }

    #[test]
    fn cells_match_scalar_at_every_visible_size() {
        let mut seeds = 0..;
        for columns in 1..=3 * CELL {
            for rows in 1..=CELL {
                let classes = &[2, 0, 1][..columns.div_ceil(CELL)];
                let visible = (columns, rows);
                check::<u8>(classes, visible, |n| {
                    test_samples(n, 8, seeds.next().unwrap())
                });
                check::<u16>(classes, visible, |n| {
                    test_samples(n, 10, seeds.next().unwrap())
                });
            }
        }
    }

    /// Samples that change between the extremes from column to column, over
    /// more than two batches of one class.
    #[test]
    fn extreme_samples_match_scalar() {
        let classes = [1; 2 * BATCH + 1];
        let visible = (CELL * classes.len(), CELL);
        for period in 1..=4 {
            let stripes =
                |max: u16| move |n: usize| (0..n).map(|x| max * (x / period % 2) as u16).collect();
            check::<u8>(&classes, visible, stripes(255));
            check::<u16>(&classes, visible, stripes(1023));
        }
    }

    /// The largest products of 10-bit samples over full batches.
    #[test]
    fn batches_hold_the_largest_products() {
        let cells = 2 * BATCH + 1;
        let mut accumulator = ChromaAccumulator::new(crate::simd_backend());
        for _ in 0..cells {
            for (k, signal) in accumulator.next(16).iter_mut().enumerate() {
                *signal = [if k % 19 < 9 { 2046 } else { -2046 }; 16];
            }
        }
        let (stats, largest) = (accumulator.take(), 2046i64.pow(2) * 16 * cells as i64);
        assert_eq!(stats.samples, 16 * cells as u64);
        for i in 0..18 {
            for j in 0..18 {
                let sign = if (i < 9) == (j < 9) { 1 } else { -1 };
                assert_eq!(stats.a(i, j), sign * largest);
            }
            assert_eq!(stats.b(i), if i < 9 { -largest } else { largest });
        }
    }
}
