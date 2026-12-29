// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! What many CDEF strengths change in the squared error of a block.
//!
//! A § 7.18.3 sample moves by one rounding of a primary and a secondary sum.
//! The secondary sum does not depend on the primary strength, and the sample
//! range that limits the move depends on no strength. So the strengths of a
//! search share the taps, the range and most of the sums.

use super::*;

/// The distinct strengths and filters of a list of filters that differ only
/// in their strengths.
#[derive(Debug)]
struct ErrorPlan {
    primary: Vec<i32>,
    secondary: Vec<i32>,
    /// The filters, as positions in `primary` and `secondary`.
    pairs: Vec<(usize, usize)>,
    /// The position in `pairs` of each filter of the list.
    filters: Vec<usize>,
}

/// Coded primary strengths, `0..=15`.
const MAX_PRIMARY: usize = 16;
/// Coded secondary strengths: 0, 1, 2 and 4.
const MAX_SECONDARY: usize = 4;

fn position<T: PartialEq>(list: &mut Vec<T>, value: T) -> usize {
    let found = list.iter().position(|known| *known == value);
    found.unwrap_or_else(|| {
        list.push(value);
        list.len() - 1
    })
}

impl ErrorPlan {
    fn new(filters: impl Iterator<Item = CdefBlockFilter>) -> Self {
        let mut plan = Self {
            primary: Vec::new(),
            secondary: Vec::new(),
            pairs: Vec::new(),
            filters: Vec::new(),
        };
        for filter in filters {
            let primary = position(&mut plan.primary, filter.pri_str);
            let secondary = position(&mut plan.secondary, filter.sec_str);
            let pair = position(&mut plan.pairs, (primary, secondary));
            plan.filters.push(pair);
        }
        plan
    }
}

/// The strengths of a CDEF search that all code a primary strength, or all
/// none: § 7.18.1 gives those the same direction.
#[derive(Debug)]
struct ErrorGroup {
    first: CdefStrengths,
    /// The positions of the strengths in the list of the search.
    at: Vec<usize>,
    /// The luma filters by the § 7.18.1 variance class of the block: no
    /// variance, then the 13 values of its strength adjustment.
    luma: Vec<ErrorPlan>,
    chroma: ErrorPlan,
}

/// The CDEF strengths of a search, which differ only in their strengths.
#[derive(Debug)]
pub struct CdefErrorSearch(Vec<ErrorGroup>);

/// The samples of a block for [`CdefErrorSearch::add_changes_with`], as
/// [`cdef_gather_rows_with`] or [`cdef_gather_chroma_pair_with`] lays them out.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CdefErrorBlock {
    /// An 8x8 block of one plane with every tap in the filter region.
    Interior,
    /// At most 8x8 samples of one plane. [`CDEF_UNAVAILABLE`] marks the taps
    /// outside the filter region, and the source samples not to measure.
    Edge,
    /// A 4x4 chroma pair with every tap in the filter region.
    ChromaPair,
}

impl CdefErrorSearch {
    /// A search over `strengths` that a frame header can code, each the same
    /// for luma and chroma, with one damping, bit depth and chroma format.
    #[must_use]
    pub fn new(strengths: &[CdefStrengths]) -> Self {
        let group = |coded: bool| {
            let at: Vec<usize> = (0..strengths.len())
                .filter(|&at| {
                    let CdefStrengths { y_pri, y_sec, .. } = strengths[at];
                    (y_pri != 0) == coded && (y_pri, y_sec) != (0, 0)
                })
                .collect();
            let plan = |plane: usize, var| {
                let filter = |&at: &usize| strengths[at].filters(0, var)[plane];
                ErrorPlan::new(at.iter().map(filter))
            };
            Some(ErrorGroup {
                first: *strengths.get(*at.first()?)?,
                luma: core::iter::once(0)
                    .chain((6..=18).map(|log2| 1 << log2))
                    .map(|var| plan(0, var))
                    .collect(),
                chroma: plan(1, 0),
                at,
            })
        };
        Self([true, false].into_iter().filter_map(group).collect())
    }

    /// Adds to `changes[i]` what the filter of strength `i` changes in the
    /// squared error of a block of `plane` (0 luma, 1 chroma) with the luma
    /// direction and variance `(y_dir, var)`. `pad` holds the block with its
    /// border and `source` the source samples at the same places. `false` when
    /// `changes` is too short.
    pub fn add_changes_with(
        &self,
        backend: SimdBackend,
        (pad, source): (&[u16; CDEF_PADDED_AREA], &[u16; CDEF_PADDED_AREA]),
        block: CdefErrorBlock,
        (plane, y_dir, var): (usize, usize, i32),
        changes: &mut [i64],
    ) -> bool {
        self.0.iter().all(|group| {
            let filter = group.first.filters(y_dir, var)[plane & 1];
            let class = match var {
                0 => 0,
                _ => 1 + (var >> 6).checked_ilog2().unwrap_or(0).min(12) as usize,
            };
            let plan = if plane == 0 {
                &group.luma[class]
            } else {
                &group.chroma
            };
            let mut sums = [0i32; MAX_PRIMARY * MAX_SECONDARY];
            splot_core::with_simd!(backend, simd => {
                const SIDE: usize = CDEF_PADDED_SIDE;
                const PAIR: usize = CDEF_PAIR_STRIDE;
                let args = (pad, source, &filter, plan);
                match block {
                    CdefErrorBlock::Interior => {
                        error_changes::<_, SIDE, 2, 4, { 7 * SIDE + 8 }, false>(simd, args, &mut sums)
                    }
                    CdefErrorBlock::Edge => {
                        error_changes::<_, SIDE, 2, 4, { 7 * SIDE + 8 }, true>(simd, args, &mut sums)
                    }
                    CdefErrorBlock::ChromaPair => {
                        error_changes::<_, PAIR, 4, 2, { 3 * PAIR + 8 }, false>(simd, args, &mut sums)
                    }
                }
            })
            .is_some()
                && group.at.iter().zip(&plan.filters).all(|(&at, &pair)| {
                    let change = changes.get_mut(at).zip(sums.get(pair));
                    change.map(|(change, &sum)| *change += i64::from(sum)).is_some()
                })
        })
    }
}

type ErrorArgs<'a> = (
    &'a [u16; CDEF_PADDED_AREA],
    &'a [u16; CDEF_PADDED_AREA],
    &'a CdefBlockFilter,
    &'a ErrorPlan,
);

/// Sets `changes[i]` to what the pair `i` of the plan changes in the squared
/// error of `PAIRS` row pairs. `filter` gives the direction and the damping.
fn error_changes<
    S: SimdToken,
    const STRIDE: usize,
    const CENTER: usize,
    const PAIRS: usize,
    const SPAN: usize,
    const EDGE: bool,
>(
    simd: S,
    (pad, source, filter, plan): ErrorArgs<'_>,
    changes: &mut [i32; MAX_PRIMARY * MAX_SECONDARY],
) -> Option<()> {
    splot_core::in_scope!(simd, {
        let starts = if STRIDE == CDEF_PAIR_STRIDE {
            &CDEF_PAIR_TAP_STARTS
        } else {
            &CDEF_TAP_STARTS
        };
        let (center, [p0, p1, p2, p3], [s0, s1, s2, s3, s4, s5, s6, s7]) =
            cdef_tap_views::<_, STRIDE, CENTER, SPAN, CDEF_PADDED_AREA, true, true>(
                pad, filter.dir, starts,
            )?;
        let target = source.get(2 * STRIDE + CENTER..)?.first_chunk()?;
        let taps = [p0, p1, p2, p3, s0, s1, s2, s3, s4, s5, s6, s7];
        let zero = i16x16::splat(simd, 0);
        let unavailable = i16x16::splat(simd, CDEF_UNAVAILABLE as i16);
        let mut diffs = [[zero; PAIRS]; 12];
        let mut limits = [[zero; 3]; PAIRS];
        for (at, [low, high, twice]) in limits.iter_mut().enumerate() {
            let pair = |view| cdef_row_pair_i16::<S, STRIDE, SPAN>(simd, view, 2 * at);
            let (center, target) = (pair(center)?, pair(target)?);
            *twice = (center - target) << 1;
            for (diffs, view) in diffs.iter_mut().zip(taps) {
                let tap = pair(view)?;
                let mut diff = tap - center;
                if EDGE {
                    let outside = tap.simd_eq(unavailable) | target.simd_eq(unavailable);
                    diff = outside.select(zero, diff);
                }
                (*low, *high) = (low.min(diff), high.max(diff));
                diffs[at] = diff;
            }
        }
        let mut primary = [[zero; PAIRS]; MAX_PRIMARY];
        for (sums, &strength) in primary.iter_mut().zip(&plan.primary) {
            if strength == 0 {
                continue;
            }
            let near = CdefConstrain::new(simd, strength, filter.damping);
            let weights = cdef_primary_taps(strength, filter.coeff_shift).map(|tap| tap as i16);
            for (at, sum) in sums.iter_mut().enumerate() {
                let two = |tap: usize| near.apply(diffs[tap][at]) + near.apply(diffs[tap + 1][at]);
                *sum = two(0) * weights[0] + two(2) * weights[1];
            }
        }
        let mut secondary = [[zero; PAIRS]; MAX_SECONDARY];
        for (sums, &strength) in secondary.iter_mut().zip(&plan.secondary) {
            if strength == 0 {
                continue;
            }
            let near = CdefConstrain::new(simd, strength, filter.damping);
            for (at, sum) in sums.iter_mut().enumerate() {
                let two = |tap: usize| near.apply(diffs[tap][at]) + near.apply(diffs[tap + 1][at]);
                *sum = ((two(4) + two(6)) << 1) + two(8) + two(10);
            }
        }
        for (change, &(p, s)) in changes.iter_mut().zip(&plan.pairs) {
            let (primary, secondary) = (primary.get(p)?, secondary.get(s)?);
            let mut sum = i32x8::splat(simd, 0);
            for (at, &[low, high, twice]) in limits.iter().enumerate() {
                let offset = cdef_round(primary[at] + secondary[at]).max(low).min(high);
                sum += simd.pairwise_dot_product_i16x16(offset, offset + twice);
            }
            *change = sum.reduce_sum();
        }
        Some(())
    })
}

#[cfg(test)]
mod tests {
    use super::super::oracle::{CdefTap, reference_sample};
    use super::*;

    /// Each change is that of the scalar filter, for random and extreme
    /// samples, in every layout, direction and variance class, with taps and
    /// samples outside the region, on every backend.
    #[test]
    fn error_changes_are_those_of_the_scalar_filter() {
        let mut state = 0x2545_f491u32;
        let mut random = move || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 12) as usize
        };
        let blocks = [
            CdefErrorBlock::Interior,
            CdefErrorBlock::Edge,
            CdefErrorBlock::ChromaPair,
        ];
        for case in 0..480usize {
            let (block, y_dir, coeff_shift) = (blocks[case % 3], case / 3 % 8, case / 24 % 2 * 2);
            let var = [0, 40, 64, 3000, 70_000, 1 << 20][random() % 6];
            let (sx, sy) = [(1, 1), (1, 0), (0, 0)][case / 48 % 3];
            let strengths: Vec<CdefStrengths> = (0..64)
                .filter(|_| random() % 3 != 0)
                .map(|at| CdefStrengths {
                    y_pri: at / 4,
                    y_sec: [0, 1, 2, 4][at as usize % 4],
                    uv_pri: at / 4,
                    uv_sec: [0, 1, 2, 4][at as usize % 4],
                    damping: 3 + (case / 5 % 4) as i32,
                    coeff_shift: coeff_shift as u32,
                    uv_dir: CDEF_UV_DIR[sx][sy],
                })
                .collect();
            let max = (256usize << coeff_shift) - 1;
            let (base, reach) = (random() % (max + 1), [2, 12, 60, max][case / 6 % 4]);
            let mut sample = |_| {
                let near = (base + random() % (reach + 1)).min(max);
                let extreme = [0, max][random() % 2];
                (if case % 11 == 0 { extreme } else { near }) as u16
            };
            let mut pad: [u16; CDEF_PADDED_AREA] = core::array::from_fn(&mut sample);
            let mut source: [u16; CDEF_PADDED_AREA] = core::array::from_fn(&mut sample);
            let (stride, center, step, rows) = match block {
                CdefErrorBlock::ChromaPair => (CDEF_PAIR_STRIDE, 4, 2, 4),
                _ => (CDEF_PADDED_SIDE, 2, 1, 8),
            };
            if block == CdefErrorBlock::Edge {
                let (cols, first) = (random() % 11 + 2, random() % 3);
                for at in 0..CDEF_PADDED_SIDE * CDEF_PADDED_SIDE {
                    let (row, col) = (at / CDEF_PADDED_SIDE, at % CDEF_PADDED_SIDE);
                    if row < first || col >= cols {
                        pad[at] = CDEF_UNAVAILABLE;
                    }
                    if col >= cols.min(8) {
                        source[at] = CDEF_UNAVAILABLE;
                    }
                }
            }
            for plane in 0..2 {
                let expected: Vec<i64> = strengths
                    .iter()
                    .map(|strength| {
                        let filter = strength.filters(y_dir, var)[plane];
                        let error = |(row, lane): (usize, usize)| {
                            let at = (row + 2) * stride + center + lane;
                            if source[at] == CDEF_UNAVAILABLE {
                                return 0;
                            }
                            let tap = |dy: isize, dx: isize| {
                                let at = at as isize + dy * stride as isize + dx * step;
                                let value = pad[at as usize];
                                CdefTap {
                                    value: value.into(),
                                    available: value != CDEF_UNAVAILABLE,
                                }
                            };
                            let error =
                                |value: i32| i64::from(value - i32::from(source[at])).pow(2);
                            error(reference_sample(&filter, tap)) - error(pad[at].into())
                        };
                        (0..rows)
                            .flat_map(|row| (0..8).map(move |lane| (row, lane)))
                            .map(error)
                            .sum()
                    })
                    .collect();
                for backend in crate::wide_kernels::test_support::host_backends() {
                    let mut changes = vec![0; strengths.len()];
                    assert!(CdefErrorSearch::new(&strengths).add_changes_with(
                        backend,
                        (&pad, &source),
                        block,
                        (plane, y_dir, var),
                        &mut changes,
                    ));
                    assert_eq!(changes, expected, "case {case} {block:?} plane {plane}");
                }
            }
        }
    }
}
