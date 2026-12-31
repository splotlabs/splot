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

    /// Fixed-point precision bits (`WIENER_NS_PREC_BITS = 7`).
    pub(crate) const PREC_BITS: u32 = 7;

    /// Adds the samples of `other`, which has the same coefficients.
    pub(crate) fn add(&mut self, other: &Self) {
        for (sum, value) in self.sums.iter_mut().zip(&other.sums) {
            *sum += value;
        }
        self.samples += other.samples;
    }

    /// Exact quadratic squared-error change
    /// `(t^T A t - 2 * 128 * b^T t) / 128^2` for `WIENER_NS_PREC_BITS = 7`
    /// fixed-point `taps`, computed directly from `(A, b)`.
    pub(crate) fn sse_delta(&self, taps: &[i16]) -> i128 {
        const DENOM: i128 = 1i128 << (2 * WienerStats::PREC_BITS);
        const HALF: i128 = DENOM / 2;
        let n = taps.len().min(self.n);
        if taps[..n].iter().all(|&t| t == 0) {
            return 0;
        }
        let (mut diag, mut cross, mut linear) = (0i128, 0i128, 0i128);
        for (i, &ti_i16) in taps[..n].iter().enumerate() {
            let ti = i128::from(ti_i16);
            if ti == 0 {
                continue;
            }
            linear += ti * i128::from(self.b(i));
            diag += ti * ti * i128::from(self.a(i, i));
            let mut row_cross = 0i128;
            for (j, &tj_i16) in taps[i + 1..n].iter().enumerate() {
                let tj = i128::from(tj_i16);
                if tj != 0 {
                    row_cross += tj * i128::from(self.a(i, i + 1 + j));
                }
            }
            cross += ti * row_cross;
        }
        let num = diag + (cross << 1) - (linear << (Self::PREC_BITS + 1));
        if num >= 0 {
            (num + HALF) / DENOM
        } else {
            -((HALF - num) / DENOM)
        }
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

/// Bitmask of the `(columns, rows)` visible samples inside a 4x4 cell.
#[inline]
const fn visible_mask((columns, rows): (usize, usize)) -> u16 {
    let cols = match columns {
        0 => 0u16,
        1 => 0x1111,
        2 => 0x3333,
        3 => 0x7777,
        _ => 0xFFFF,
    };
    let rows = match rows {
        0 => 0u16,
        1 => 0x000F,
        2 => 0x00FF,
        3 => 0x0FFF,
        _ => 0xFFFF,
    };
    cols & rows
}

/// Clears the samples of `cell` outside `visible` or cleared in `mask_bits`.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn hide<S: Simd, const ROWS: usize>(
    simd: S,
    visible: (usize, usize),
    mask_bits: u16,
    cell: &mut Cell<ROWS>,
) {
    if visible == (CELL, CELL) && mask_bits == u16::MAX {
        return;
    }
    let keep = |i: usize| {
        -i16::from(i % CELL < visible.0 && i / CELL < visible.1 && ((mask_bits >> i) & 1) != 0)
    };
    let keep = i16x16::load_array(simd, core::array::from_fn(keep));
    for signal in cell {
        (i16x16::load_array_ref(simd, signal) & keep).store_array(signal);
    }
}

/// Adds each luma cell to the accumulator of its class: the features are
/// `s(tap) + s(-tap) - 2m` over [`WIENER_NS_CONFIG_Y_PAIRS`].
pub(crate) fn add_luma<T: ReconSample>(
    row: &CellRow<'_, T, 12>,
    classes: &[u8],
    accumulators: &mut [LumaAccumulator],
) {
    add_luma_masked(row, classes, None, accumulators);
}

/// [`add_luma`] keeping only the 4x4 cell samples set in `cell_masks[cell]`
/// when provided.
pub(crate) fn add_luma_masked<T: ReconSample>(
    row: &CellRow<'_, T, 12>,
    classes: &[u8],
    cell_masks: Option<&[u16]>,
    accumulators: &mut [LumaAccumulator],
) {
    let backend = accumulators
        .first()
        .and_then(|accumulator| accumulator.backend);
    super::encode_simd!(backend, simd => row.for_each(
        #[inline(always)]
        |i, window, source, visible| {
            let mask_bits = cell_masks.map_or(u16::MAX, |masks| masks[i]);
            let samples = (visible_mask(visible) & mask_bits).count_ones() as usize;
            if samples == 0 {
                return;
            }
            let cell = accumulators[usize::from(classes[i])].next(samples);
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
            hide(simd, visible, mask_bits, cell);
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
    add_chroma_masked(row, luma, None, accumulator);
}

/// [`add_chroma`] keeping only the 4x4 cell samples set in `cell_masks[cell]`
/// when provided.
pub(crate) fn add_chroma_masked<T: ReconSample>(
    row: &CellRow<'_, T, 8>,
    luma: [&[u16]; 8],
    cell_masks: Option<&[u16]>,
    accumulator: &mut ChromaAccumulator,
) {
    super::encode_simd!(accumulator.backend, simd => row.for_each(
        #[inline(always)]
        |i, window, source, visible| {
            let mask_bits = cell_masks.map_or(u16::MAX, |masks| masks[i]);
            let samples = (visible_mask(visible) & mask_bits).count_ones() as usize;
            if samples == 0 {
                return;
            }
            let cell = accumulator.next(samples);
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
            hide(simd, visible, mask_bits, cell);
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

    /// `WienerStats::sse_delta` matches direct pixel-domain SSE changes on
    /// 8-bit and 10-bit 16-coeff luma and 18-coeff chroma filters.
    #[test]
    fn sse_delta_matches_pixel_domain_luma_and_chroma() {
        fn verify_depth<T: ReconSample>(bits: u8, luma_taps: &[i16; 16], chroma_taps: &[i16; 18]) {
            let classes = [0u8, 0, 1];
            let width = CELL * classes.len();
            let mk = |side: usize, seed: u32| -> Vec<T> {
                test_samples(side * (width + side - CELL), u32::from(bits), seed)
                    .into_iter()
                    .map(|x| T::try_from_u16(x).unwrap())
                    .collect()
            };
            let (luma_w, chroma_w, src_p) = (mk(12, 11), mk(8, 22), mk(CELL, 33));
            let cl_u16: Vec<u16> = mk(8, 44).into_iter().map(T::to_u16).collect();
            let visible = (width - 1, CELL - 1);

            let lrow = CellRow {
                window: rows(&luma_w),
                source: rows(&src_p),
                visible,
            };
            let mut lacc = [
                LumaAccumulator::new(crate::simd_backend()),
                LumaAccumulator::new(crate::simd_backend()),
            ];
            add_luma_masked(&lrow, &classes, Some(&[0x0F3F, 0xFFFF, 0x55AA]), &mut lacc);
            let lstats = lacc[0].take();
            assert_eq!(lstats.sse_delta(&[0; 16]), 0);
            let (mut exact_num, mut pixel_delta, mut err_abs_sum, mut count) =
                (0i128, 0i64, 0i64, 0u64);
            let masks = [0x0F3Fu16, 0xFFFF, 0x55AA];
            each_sample(&lrow, |source, (y, x)| {
                let ci = x / CELL;
                let bit = (y % CELL) * CELL + (x % CELL);
                if classes[ci] != 0 || ((masks[ci] >> bit) & 1) == 0 {
                    return;
                }
                count += 1;
                let tap = taps_at(&lrow.window, (y, x));
                let c = tap(0, 0);
                let fsum: i64 = WIENER_NS_CONFIG_Y_PAIRS
                    .iter()
                    .zip(luma_taps)
                    .map(|(&(dy, dx, _), &w)| {
                        i64::from(tap(dy, dx) + tap(-dy, -dx) - 2 * c) * i64::from(w)
                    })
                    .sum();
                let err = i64::from(source - c);
                exact_num += i128::from(fsum - (err << 7)).pow(2) - i128::from(err << 7).pow(2);
                let pred = c + ((fsum + 64) >> 7) as i32;
                pixel_delta += i64::from(source - pred).pow(2) - err.pow(2);
                err_abs_sum += err.abs() + (fsum.abs() >> 7) + 1;
            });
            assert_eq!(lstats.samples, count);
            let want = if exact_num >= 0 {
                (exact_num + 8192) / 16384
            } else {
                -((8192 - exact_num) / 16384)
            };
            assert_eq!(lstats.sse_delta(luma_taps), want);
            assert!(
                (lstats.sse_delta(luma_taps) as i64 - pixel_delta).abs() <= err_abs_sum,
                "luma {bits}-bit: {} vs {pixel_delta} (bound {err_abs_sum})",
                lstats.sse_delta(luma_taps)
            );

            let crow = CellRow {
                window: rows(&chroma_w),
                source: rows(&src_p),
                visible,
            };
            let cl_rows = rows::<u16, 8>(&cl_u16);
            let mut cacc = ChromaAccumulator::new(crate::simd_backend());
            add_chroma_masked(&crow, cl_rows, Some(&masks), &mut cacc);
            let cstats = cacc.take();
            assert_eq!(cstats.sse_delta(&[0; 18]), 0);
            let (mut exact_num, mut pixel_delta, mut err_abs_sum, mut count) =
                (0i128, 0i64, 0i64, 0u64);
            each_sample(&crow, |source, (y, x)| {
                let ci = x / CELL;
                let bit = (y % CELL) * CELL + (x % CELL);
                if ((masks[ci] >> bit) & 1) == 0 {
                    return;
                }
                count += 1;
                let (ctap, ltap) = (taps_at(&crow.window, (y, x)), taps_at(&cl_rows, (y, x)));
                let (cc, lc) = (ctap(0, 0), ltap(0, 0));
                let mut fsum = 0i64;
                for (k, &(dy, dx, _)) in WIENER_NS_CONFIG_UV.iter().enumerate().step_by(2) {
                    fsum += i64::from(ctap(dy, dx) + ctap(-dy, -dx) - 2 * cc)
                        * i64::from(chroma_taps[k / 2]);
                }
                for (k, &(dy, dx, _)) in WIENER_NS_CONFIG_UV.iter().enumerate() {
                    fsum += i64::from(ltap(dy, dx) - lc) * i64::from(chroma_taps[6 + k]);
                }
                let err = i64::from(source - cc);
                exact_num += i128::from(fsum - (err << 7)).pow(2) - i128::from(err << 7).pow(2);
                let pred = cc + ((fsum + 64) >> 7) as i32;
                pixel_delta += i64::from(source - pred).pow(2) - err.pow(2);
                err_abs_sum += err.abs() + (fsum.abs() >> 7) + 1;
            });
            assert_eq!(cstats.samples, count);
            let want = if exact_num >= 0 {
                (exact_num + 8192) / 16384
            } else {
                -((8192 - exact_num) / 16384)
            };
            assert_eq!(cstats.sse_delta(chroma_taps), want);
            assert!(
                (cstats.sse_delta(chroma_taps) as i64 - pixel_delta).abs() <= err_abs_sum,
                "chroma {bits}-bit: {} vs {pixel_delta} (bound {err_abs_sum})",
                cstats.sse_delta(chroma_taps)
            );
        }
        let luma_taps: [i16; 16] = [5, -3, 2, 0, -4, 1, 2, 0, -1, 2, 0, -2, 3, -1, 0, 1];
        let chroma_taps: [i16; 18] = [4, -2, 3, 1, -3, 2, -2, 1, 3, -1, 2, -2, 1, 0, -1, 2, 1, -1];
        verify_depth::<u8>(8, &luma_taps, &chroma_taps);
        verify_depth::<u16>(10, &luma_taps, &chroma_taps);
    }
}
