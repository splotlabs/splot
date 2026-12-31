// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! CDEF strength search (§ 7.18.3).
//!
//! A filtered sample is its value plus the rounded sum of a primary and a
//! secondary part, limited to the range of its taps. The secondary part does
//! not depend on the primary strength, and the range depends on no strength.
//! So all strengths of a search share the taps, the range and most sums.

use fearless_simd::{
    Bytes as _, Select as _, Simd, SimdBase as _, SimdInt as _, i16x16, i32x8, u16x8, u16x16,
};
use splot_core::simd::SimdBackend;
use splot_recon::{
    CDEF_DIRECTIONS, CDEF_PADDED_AREA, CDEF_PADDED_SIDE, CDEF_PAIR_STRIDE, CDEF_UNAVAILABLE,
    CdefStrengths,
};

/// The samples of a block with the border of its taps, and the source samples
/// at the same places. [`CDEF_UNAVAILABLE`] marks the taps outside the filter
/// region and the source samples not to measure.
pub(crate) struct CdefBlock {
    pub(crate) pad: [u16; CDEF_PADDED_AREA],
    pub(crate) source: [u16; CDEF_PADDED_AREA],
    /// The layout: a 4x4 chroma pair, or at most 8x8 samples of one plane.
    pub(crate) pair: bool,
    /// The rows to measure, 4 or 8.
    pub(crate) rows: usize,
}

/// The strengths of a search that all code a primary strength, or all none:
/// § 7.18.1 gives those the same direction.
#[derive(Default)]
struct Group {
    /// A strength for each distinct primary one, and the strengths with it as
    /// their places in the search and in `secondary`.
    primary: Vec<(CdefStrengths, Vec<(usize, usize)>)>,
    /// A strength for each distinct secondary one.
    secondary: Vec<CdefStrengths>,
}

/// The strengths of a search.
pub(crate) struct CdefSearch {
    groups: [Group; 2],
    len: usize,
}

/// The most distinct secondary strengths that a header codes.
const SECONDARY: usize = 4;

impl CdefSearch {
    /// A search over `strengths` that a frame header can code, each the same
    /// for luma and chroma, with one bit depth and chroma format.
    pub(crate) fn new(strengths: &[CdefStrengths]) -> Self {
        let mut groups = <[Group; 2]>::default();
        for (at, &new) in strengths.iter().enumerate() {
            if (new.y_pri, new.y_sec) == (0, 0) {
                continue;
            }
            let Group { primary, secondary } = &mut groups[usize::from(new.y_pri == 0)];
            let known = secondary.iter().position(|known| known.y_sec == new.y_sec);
            let second = known.unwrap_or(secondary.len());
            if known.is_none() {
                secondary.push(new);
            }
            match primary
                .iter_mut()
                .find(|(known, _)| known.y_pri == new.y_pri)
            {
                Some((_, pairs)) => pairs.push((at, second)),
                None => primary.push((new, vec![(at, second)])),
            }
        }
        Self {
            groups,
            len: strengths.len(),
        }
    }

    /// Adds to `changes[d_idx * strengths.len() + i][plane]` what strength `i`
    /// at raw frame `CdefDamping` `dampings[d_idx]` changes in the squared
    /// error of a block of `plane` (0 luma, 1 chroma), with the luma direction
    /// and variance `luma` (§ 7.18.2).
    pub(crate) fn add_changes_dampings(
        &self,
        backend: Option<SimdBackend>,
        block: &CdefBlock,
        (plane, luma): (usize, (usize, i32)),
        dampings: &[i32],
        changes: &mut [[i64; 2]],
    ) {
        for (chunk_idx, damp_chunk) in dampings.chunks(4).enumerate() {
            let base_d = chunk_idx * 4;
            for group in &self.groups {
                if let Some((first, _)) = group.primary.first() {
                    super::encode_simd!(backend, simd => {
                        add_group(
                            simd,
                            (group, first),
                            block,
                            (plane, luma),
                            (self.len, base_d, damp_chunk),
                            changes,
                        );
                    });
                }
            }
        }
    }
}

/// The § 7.18.3 `constrain` of `diff` by a strength and its damping shift.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn constrain<S: Simd>(diff: i16x16<S>, (strength, shift): (u16x16<S>, u32)) -> i16x16<S> {
    let reduced = strength.saturating_sub(diff.abs().bitcast::<u16x16<S>>() >> shift);
    let limit = reduced.bitcast::<i16x16<S>>();
    diff.min(limit).max(-limit)
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn add_group<S: Simd>(
    simd: S,
    (group, first): (&Group, &CdefStrengths),
    block: &CdefBlock,
    (plane, (y_dir, var)): (usize, (usize, i32)),
    (self_len, base_d, damp_chunk): (usize, usize, &[i32]),
    changes: &mut [[i64; 2]],
) {
    let (stride, center, step) = if block.pair {
        (CDEF_PAIR_STRIDE, 4, 2)
    } else {
        (CDEF_PADDED_SIDE, 2, 1)
    };
    let pairs = block.rows / 2;
    let load = {
        #[inline(always)]
        |samples: &[u16; CDEF_PADDED_AREA], at: usize| -> i16x16<S> {
            let [upper, lower] = [at, at + stride].map(
                #[inline(always)]
                |at| u16x8::from_slice(simd, &samples[at..at + 8]),
            );
            simd.combine_u16x8(upper, lower).bitcast()
        }
    };
    let filter = first.filters(y_dir, var)[plane];
    let taps: [usize; 12] = core::array::from_fn(|tap| {
        let direction = CDEF_DIRECTIONS[(filter.dir + [0, 2, 6][tap / 4]) & 7];
        let [down, right] = direction[tap / 2 % 2];
        let offset = down as isize * stride as isize + right as isize * step;
        let start = 2 * stride + center;
        start.wrapping_add_signed(if tap % 2 == 0 { offset } else { -offset })
    });
    let zero = i16x16::splat(simd, 0);
    let unavailable = i16x16::splat(simd, CDEF_UNAVAILABLE as i16);
    let mut diffs = [[zero; 12]; 4];
    let mut limits = [[zero; 3]; 4];
    let rows = diffs.iter_mut().zip(&mut limits).take(pairs);
    for (at, (diffs, [low, high, twice])) in rows.enumerate() {
        let start = 2 * at * stride;
        let value = load(&block.pad, start + 2 * stride + center);
        let source = load(&block.source, start + 2 * stride + center);
        *twice = (value - source) << 1;
        for (diff, tap) in diffs.iter_mut().zip(taps) {
            let sample = load(&block.pad, start + tap);
            let outside = sample.simd_eq(unavailable) | source.simd_eq(unavailable);
            *diff = outside.select(zero, sample - value);
            (*low, *high) = (low.min(*diff), high.max(*diff));
        }
    }
    let mut d_planes = [0i32; 4];
    for (dst, &d) in d_planes.iter_mut().zip(damp_chunk) {
        *dst = d + filter.coeff_shift as i32 - plane as i32;
    }
    let mut sec_sums = [[zero; 4]; SECONDARY * 4 + 1];
    let mut sec_keys = [(0i32, 0u32); SECONDARY * 4];
    let mut n_sec = 0usize;
    let mut sec_map = [[0usize; 4]; SECONDARY];
    for (s_idx, strengths) in group.secondary.iter().enumerate() {
        let strength = strengths.filters(y_dir, var)[plane].sec_str;
        if strength == 0 {
            continue;
        }
        let log = strength.max(1).ilog2() as i32;
        for (d_idx, &d_plane) in d_planes[..damp_chunk.len()].iter().enumerate() {
            let shift = (d_plane - log).max(0) as u32;
            let key = (strength, shift);
            let slot = if let Some(pos) = sec_keys[..n_sec].iter().position(|&k| k == key) {
                pos + 1
            } else {
                let slot = n_sec + 1;
                sec_keys[n_sec] = key;
                n_sec += 1;
                let near = (u16x16::splat(simd, strength as u16), shift);
                for (sum, diffs) in sec_sums[slot].iter_mut().zip(&diffs[..pairs]) {
                    for tap in [4, 5, 8, 9] {
                        *sum += constrain(diffs[tap], near);
                    }
                    *sum <<= 1;
                    for tap in [6, 7, 10, 11] {
                        *sum += constrain(diffs[tap], near);
                    }
                }
                slot
            };
            sec_map[s_idx][d_idx] = slot;
        }
    }
    for (strengths, uses) in &group.primary {
        let strength = strengths.filters(y_dir, var)[plane].pri_str;
        let odd = (strength >> filter.coeff_shift & 1) as i16;
        let mut pri_shifts = [u32::MAX; 4];
        let mut pri_sums = [[zero; 4]; 4];
        for (d_idx, &d_plane) in d_planes[..damp_chunk.len()].iter().enumerate() {
            let sum_slot = if strength == 0 {
                0
            } else {
                let shift = (d_plane - strength.max(1).ilog2() as i32).max(0) as u32;
                pri_shifts[d_idx] = shift;
                if let Some(prev) = pri_shifts[..d_idx].iter().position(|&s| s == shift) {
                    prev
                } else {
                    let near = (u16x16::splat(simd, strength as u16), shift);
                    for (sum, diffs) in pri_sums[d_idx].iter_mut().zip(&diffs[..pairs]) {
                        *sum = (constrain(diffs[0], near) + constrain(diffs[1], near)) * (4 - odd)
                            + (constrain(diffs[2], near) + constrain(diffs[3], near)) * (2 + odd);
                    }
                    d_idx
                }
            };
            for &(at, second) in uses {
                let sec_slot = sec_map[second][d_idx];
                let mut change = i32x8::splat(simd, 0);
                let sums = pri_sums[sum_slot].iter().zip(&sec_sums[sec_slot]);
                for ((&primary, &secondary), &[low, high, twice]) in sums.zip(&limits[..pairs]) {
                    let sum = primary + secondary;
                    let step = ((sum + 8 + (sum >> 15)) >> 4).max(low).min(high);
                    change = super::distortion::add_products(change, step, step + twice);
                }
                if let Some(slot) = changes.get_mut((base_d + d_idx) * self_len + at) {
                    slot[plane] += i64::from(change.reduce_sum());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use splot_recon::{
        CDEF_PAIR_OUTPUT, CDEF_UV_DIR, cdef_filter_block_boundary_to_valid_stride_with,
        cdef_filter_block_chroma_pair_with,
    };

    use super::*;

    /// Each change is that of the filter of the decoder, for random, extreme
    /// and alternating samples, in both layouts and every direction, at both bit
    /// depths, with taps and samples outside the region.
    #[test]
    fn changes_are_those_of_the_decoder_filter() {
        let backend = crate::test_simd_backend();
        let mut state = 0x2545_f491u32;
        let mut random = move |below: usize| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 12) as usize % below
        };
        for case in 0..480usize {
            let (pair, coeff_shift) = (case % 2 == 1, case as u32 / 16 % 2 * 2);
            let luma = (case / 2 % 8, [0, 40, 64, 3000, 70_000, 1 << 20][random(6)]);
            let strengths: Vec<CdefStrengths> = (0..64)
                .filter(|_| random(3) != 0)
                .map(|at| {
                    let (pri, sec) = (at / 4, [0, 1, 2, 4][at as usize % 4]);
                    CdefStrengths {
                        y_pri: pri,
                        y_sec: sec,
                        uv_pri: pri,
                        uv_sec: sec,
                        damping: 3 + case as i32 / 5 % 4,
                        coeff_shift,
                        uv_dir: CDEF_UV_DIR[1][case / 32 % 2],
                    }
                })
                .collect();
            let max = (256usize << coeff_shift) - 1;
            let (base, reach) = (random(max + 1), [2, 12, 60, max][case / 6 % 4]);
            let mut sample = |at: usize| {
                (match case % 11 {
                    0 | 1 => [0, max][random(2)],
                    2 => [0, max][at % 2],
                    _ => (base + random(reach + 1)).min(max),
                }) as u16
            };
            let mut block = CdefBlock {
                pad: core::array::from_fn(&mut sample),
                source: core::array::from_fn(&mut sample),
                pair,
                rows: if pair || case % 8 == 2 { 4 } else { 8 },
            };
            if !pair && case % 4 == 0 {
                let (cols, first) = (random(11) + 2, random(3));
                for at in 0..CDEF_PADDED_SIDE * CDEF_PADDED_SIDE {
                    let (row, col) = (at / CDEF_PADDED_SIDE, at % CDEF_PADDED_SIDE);
                    if row < first || col > cols {
                        block.pad[at] = CDEF_UNAVAILABLE;
                    }
                    if col > cols.min(6) {
                        block.source[at] = CDEF_UNAVAILABLE;
                    }
                }
            }
            let (stride, center) = if pair {
                (CDEF_PAIR_STRIDE, 4)
            } else {
                (CDEF_PADDED_SIDE, 2)
            };
            let dampings = [3, 4, 5, 6];
            let mut changes = vec![[0; 2]; dampings.len() * strengths.len()];
            let search = CdefSearch::new(&strengths);
            for plane in 0..2 {
                search.add_changes_dampings(
                    Some(backend),
                    &block,
                    (plane, luma),
                    &dampings,
                    &mut changes,
                );
            }
            for (d_idx, &damping) in dampings.iter().enumerate() {
                for (s_idx, strength) in strengths.iter().enumerate() {
                    let mut tuned = *strength;
                    tuned.damping = damping;
                    let changes = changes[d_idx * strengths.len() + s_idx];
                    for (filter, change) in tuned.filters(luma.0, luma.1).iter().zip(changes) {
                        let mut out = [0u16; 64];
                        let pad = &block.pad;
                        assert!(if pair {
                            let out = out.first_chunk_mut::<CDEF_PAIR_OUTPUT>().unwrap();
                            cdef_filter_block_chroma_pair_with(backend, pad, 4, filter, out)
                        } else {
                            cdef_filter_block_boundary_to_valid_stride_with(
                                backend, pad, 8, 8, filter, &mut out, 8,
                            )
                        });
                        let expected: i64 = (0..8 * block.rows)
                            .map(|lane| ((lane / 8 + 2) * stride + center + lane % 8, out[lane]))
                            .filter(|&(at, _)| block.source[at] != CDEF_UNAVAILABLE)
                            .map(|(at, out)| {
                                let error = |sample: u16| {
                                    (i64::from(sample) - i64::from(block.source[at])).pow(2)
                                };
                                error(out) - error(pad[at])
                            })
                            .sum();
                        assert_eq!(change, expected, "case {case} d={damping} {filter:?}");
                    }
                }
            }
        }
    }
}
