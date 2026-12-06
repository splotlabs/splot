// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The x86 AVX2 GDF row-pair kernel: class-0 slots, whose lanes swap their
//! taps by class, and `pmaddwd` on slot pairs. Kept until a measurement on
//! x86 shows [`super::rough_half`] at least as fast.

use fearless_simd::{Avx2, Simd, i16x16, i32x8, kernel, prelude::*, u16x16};

use splot_core::tables::loop_restoration::{GDF_ALPHA, GDF_WEIGHT};

use super::{
    GDF_BIAS, GDF_COORDS, GdfBlock, GdfSymParams, LINEAR_RANGE, ROUGH, RowPairs, RowSink,
    TAP_GROUPS, TAP_REACH, WindowRows, window_range,
};

/// The class-0 clip bounds and weights of one GDF table for [`InLane`].
#[repr(C, align(32))]
pub(super) struct SlotParams {
    /// Each tap's clip bounds `[-alpha, alpha]` plus [`ABOVE_OFFSET`], then
    /// plus [`BELOW_OFFSET`], as whole vectors that the clamps read from memory.
    bounds: [[[u16; 16]; 4]; GDF_COORDS.len()],
    /// The weights of each `SYM_PAIRS` entry in alternating lanes.
    pair_weights: [[i16; 16]; SYM_PAIRS.len()],
    /// The widest `tap_range` at which every comb skips the clips: the
    /// smallest clip bound, at most [`LINEAR_RANGE`].
    linear_bound: u16,
    /// The widest `tap_range` at which [`MIXED_PAIRS`] comb pairs skip the
    /// clips, at most [`LINEAR_RANGE`].
    mixed_bound: u16,
    /// Bit `g` is set when `TAP_GROUPS` entry `g` clips in tier [`MIXED`]:
    /// one of its unit's clip bounds is below `mixed_bound`.
    mixed_groups: u32,
    /// The bias less [`COMB_BIAS`] times the weights of each sum, which the
    /// biased combs add back.
    tap_bias: [i32; 3],
    index_radix: i16,
    index_radix_sq: i16,
    index_offset: i16,
}

const _: () = {
    use core::mem::{align_of, offset_of};
    assert!(align_of::<GdfSymParams>() >= 32);
    assert!(offset_of!(GdfSymParams, slot).is_multiple_of(32));
    assert!(offset_of!(SlotParams, bounds).is_multiple_of(32));
    assert!(offset_of!(SlotParams, pair_weights).is_multiple_of(32));
};

impl SlotParams {
    pub(super) fn new(block: &GdfBlock, scale: i16) -> Self {
        let alpha = &GDF_ALPHA[block.ref_dst_idx][block.qp_idx];
        let table = &GDF_WEIGHT[block.ref_dst_idx][block.qp_idx];
        let bias = GDF_BIAS[block.ref_dst_idx][block.qp_idx];
        let radix = 2 * scale;
        let mut weight_sums = [0i32; 3];
        let pair_weights = SYM_PAIRS.map(|(a, b, sum)| {
            let pair = [table[sum][a][0], table[sum][b][0]];
            weight_sums[sum] += i32::from(pair[0]) + i32::from(pair[1]);
            core::array::from_fn(|lane| pair[lane & 1])
        });
        let mixed_bound = UNITS
            .iter()
            .map(|unit| unit_bound(alpha, unit))
            .filter(|&bound| {
                let pairs = UNITS.iter().filter(|unit| unit_bound(alpha, unit) >= bound);
                pairs.map(|unit| unit_pairs(unit)).sum::<usize>() >= MIXED_PAIRS
            })
            .fold(0, u16::max)
            .min(LINEAR_RANGE);
        Self {
            linear_bound: UNITS.iter().fold(LINEAR_RANGE, |bound, unit| {
                bound.min(unit_bound(alpha, unit))
            }),
            mixed_bound,
            mixed_groups: UNITS
                .iter()
                .filter(|unit| unit_bound(alpha, unit) < mixed_bound)
                .fold(0, |groups, unit| groups | unit_groups(unit)),
            index_radix: radix,
            index_radix_sq: radix * radix,
            index_offset: (scale * radix + scale) * radix + scale,
            bounds: core::array::from_fn(|k| {
                let alpha = alpha[k][0];
                [
                    [ABOVE_OFFSET - alpha; 16],
                    [ABOVE_OFFSET + alpha; 16],
                    [BELOW_OFFSET - alpha; 16],
                    [BELOW_OFFSET + alpha; 16],
                ]
            }),
            pair_weights,
            tap_bias: core::array::from_fn(|sum| bias[sum] - COMB_BIAS * weight_sums[sum]),
        }
    }
}

impl RowPairs<Avx2> for InLane {
    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn rows<W: WindowRows, R: RowSink>(
        self,
        simd: Avx2,
        window: &W,
        sink: R,
        classes: i32x8<Avx2>,
        (block, params): (&GdfBlock, &GdfSymParams),
    ) {
        slot_rows_with(simd, window, sink, classes, block, params);
    }

    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn classify_chunk(
        self,
        simd: Avx2,
        sums: [i16x16<Avx2>; 4],
        next: [i16x16<Avx2>; 4],
        tables: &[[i16; 16]; 4],
    ) -> i32x8<Avx2> {
        classify_chunk_avx2(simd, sums, next, tables)
    }
}

kernel!(
    /// AVX2 in-lane [`super::classify_chunk`]: keeps direction pairs inside
    /// each 128-bit lane instead of crossing lanes with `vpermq`.
    #[inline(always)]
    fn classify_chunk_avx2(
        simd: Avx2,
        sums: [i16x16<Avx2>; 4],
        next: [i16x16<Avx2>; 4],
        tables: &[[i16; 16]; 4],
    ) -> i32x8<Avx2> {
        use core::arch::x86_64::{
            _mm256_add_epi32, _mm256_andnot_si256, _mm256_cmpgt_epi16, _mm256_hadd_epi16,
            _mm256_madd_epi16, _mm256_min_epi16, _mm256_or_si256, _mm256_set1_epi16,
            _mm256_setr_epi8, _mm256_setzero_si256, _mm256_shuffle_epi8, _mm256_shuffle_epi32,
            _mm256_slli_epi32, _mm256_srai_epi16, _mm256_unpacklo_epi16,
        };
        let interleave = _mm256_setr_epi8(
            0, 1, 8, 9, 2, 3, 10, 11, 4, 5, 12, 13, 6, 7, 14, 15, 0, 1, 8, 9, 2, 3, 10, 11, 4, 5,
            12, 13, 6, 7, 14, 15,
        );
        let columns = |d: usize| sums[d] + simd.slide_i16x16::<2>(sums[d], next[d]);
        let pair = |d: usize, class_bit: i16| {
            let hab = _mm256_hadd_epi16(columns(d).into(), columns(d + 1).into());
            let swapped = _mm256_shuffle_epi32::<0x4e>(hab);
            let gt = _mm256_cmpgt_epi16(hab, swapped);
            let bit = _mm256_andnot_si256(gt, _mm256_set1_epi16(class_bit));
            let packed = _mm256_srai_epi16::<4>(_mm256_shuffle_epi8(hab, interleave));
            let clipped = _mm256_min_epi16(packed, i16x16::from_slice(simd, &tables[d]).into());
            let bias = _mm256_madd_epi16(clipped, i16x16::from_slice(simd, &tables[d + 1]).into());
            (bit, bias)
        };
        let (first, bias0) = pair(0, 1);
        let (second, bias1) = pair(2, 2);
        let index = _mm256_unpacklo_epi16(_mm256_or_si256(first, second), _mm256_setzero_si256());
        let bias = _mm256_add_epi32(bias0, bias1);
        _mm256_or_si256(_mm256_slli_epi32::<2>(bias), index).simd_into(simd)
    }
);

/// Bit `index * 18 + k` is set when weight `index` of tap `k` is zero in every
/// GDF table for every class in the `classes` bit set.
const fn zero_weight_taps(classes: u8) -> u64 {
    let mut mask = 0;
    let mut bit = 0;
    while bit < 3 * GDF_COORDS.len() {
        let (index, k) = (bit / GDF_COORDS.len(), bit % GDF_COORDS.len());
        let mut zero = true;
        let mut table = 0;
        while table < GDF_WEIGHT.len() * GDF_WEIGHT[0].len() {
            let weights = &GDF_WEIGHT[table / GDF_WEIGHT[0].len()][table % GDF_WEIGHT[0].len()];
            let mut class = 0;
            while class < 4 {
                zero &= classes >> class & 1 == 0 || weights[index][k][class] == 0;
                class += 1;
            }
            table += 1;
        }
        if zero {
            mask |= 1 << bit;
        }
        bit += 1;
    }
    mask
}

/// The tap that class `class` reads in place of class-0 tap `k`: class bit 0
/// transposes the tap and bit 1 mirrors it horizontally. A tap and its
/// negation are the same tap. `GDF_COORDS.len()` marks a missing tap.
const fn class_tap(k: usize, class: usize) -> usize {
    let (mut dy, mut dx) = GDF_COORDS[k];
    if class & 1 != 0 {
        (dy, dx) = (dx, dy);
    }
    if class & 2 != 0 {
        dx = -dx;
    }
    if dy < 0 || (dy == 0 && dx < 0) {
        (dy, dx) = (-dy, -dx);
    }
    let mut tap = 0;
    while tap < GDF_COORDS.len() && (GDF_COORDS[tap].0 != dy || GDF_COORDS[tap].1 != dx) {
        tap += 1;
    }
    tap
}

/// Every table's weights and clip bounds of class `c` are those of class 0
/// with the taps moved by `class_tap`, so one class-0 table serves all lanes.
const _: () = {
    let mut index = 0;
    while index < 6 * 6 * 4 * GDF_COORDS.len() {
        let (reference, qp) = (
            index / (6 * 4 * GDF_COORDS.len()),
            index / (4 * GDF_COORDS.len()) % 6,
        );
        let (class, k) = (index / GDF_COORDS.len() % 4, index % GDF_COORDS.len());
        let tap = class_tap(k, class);
        assert!(tap < GDF_COORDS.len());
        assert!(GDF_ALPHA[reference][qp][tap][class] == GDF_ALPHA[reference][qp][k][0]);
        let mut sum = 0;
        while sum < 3 {
            let weights = &GDF_WEIGHT[reference][qp][sum];
            assert!(weights[tap][class] == weights[k][0]);
            sum += 1;
        }
        index += 1;
    }
};

/// Class-0 tap pairs and the sum that each pair's multiply-add feeds.
const SYM_PAIRS: [(usize, usize, usize); 15] = [
    (0, 1, 0),
    (12, 13, 1),
    (2, 3, 0),
    (14, 15, 1),
    (3, 15, 2),
    (4, 6, 0),
    (7, 11, 1),
    (8, 10, 0),
    (8, 10, 1),
    (9, 17, 0),
    (9, 17, 1),
    (9, 17, 2),
    (5, 16, 0),
    (5, 16, 1),
    (5, 16, 2),
];

const CLASS0_ZERO_WEIGHTS: u64 = zero_weight_taps(0b0001);

/// The distinct tap pairs of `SYM_PAIRS`, in the order [`row_index`] interleaves them.
const COMB_PAIRS: [(usize, usize); 10] = [
    (0, 1),
    (12, 13),
    (2, 3),
    (14, 15),
    (3, 15),
    (4, 6),
    (7, 11),
    (8, 10),
    (9, 17),
    (5, 16),
];

/// The `COMB_PAIRS` slot of each `SYM_PAIRS` entry.
const PAIR_SLOT: [usize; SYM_PAIRS.len()] = {
    let mut slots = [0; SYM_PAIRS.len()];
    let mut pair = 0;
    while pair < SYM_PAIRS.len() {
        let mut slot = 0;
        while COMB_PAIRS[slot].0 != SYM_PAIRS[pair].0 || COMB_PAIRS[slot].1 != SYM_PAIRS[pair].1 {
            slot += 1;
        }
        slots[pair] = slot;
        pair += 1;
    }
    slots
};

/// `SYM_PAIRS` adds every class-0 weight that some table makes nonzero once.
const _: () = {
    let mut bit = 0;
    while bit < 3 * GDF_COORDS.len() {
        let (sum, k) = (bit / GDF_COORDS.len(), bit % GDF_COORDS.len());
        let mut uses = 0;
        let mut pair = 0;
        while pair < SYM_PAIRS.len() {
            let (a, b, target) = SYM_PAIRS[pair];
            if target == sum && (a == k || b == k) {
                uses += 1;
            }
            pair += 1;
        }
        assert!(uses == 1 || (uses == 0 && CLASS0_ZERO_WEIGHTS >> bit & 1 != 0));
        bit += 1;
    }
};

/// Adds to `sums` the combs `pair` of `COMB_PAIRS` slot `slot` times their
/// weights in each `SYM_PAIRS` entry of the slot, or subtracts them when the
/// combs are `negated`.
#[inline(always)]
fn accumulate(
    simd: Avx2,
    sums: &mut Sums,
    (slot, pair, negated): (usize, [i16x16<Avx2>; 2], bool),
    params: &GdfSymParams,
) {
    macro_rules! add_pairs {
        ($($pair:literal)*) => {$(if PAIR_SLOT[$pair] == slot {
            const PAIR: usize = $pair;
            let weights = i16x16::from_slice(simd, &params.slot.pair_weights[PAIR]);
            let sum = &mut sums[SYM_PAIRS[PAIR].2];
            for (sum, half) in sum.iter_mut().zip(pair) {
                let product = simd.pairwise_dot_product_i16x16(half, weights);
                *sum = if negated { *sum - product } else { *sum + product };
            }
        })*};
    }
    add_pairs!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14);
}

/// Pairs by AVX2 in-lane unpacks: the first half holds samples `0..4` and
/// `8..12`, which an in-lane pack of the two halves puts back in order.
#[derive(Clone, Copy)]
pub(super) struct InLane;

kernel!(
    #[inline(always)]
    fn unpack_pairs(t: Avx2, a: i16x16<Avx2>, b: i16x16<Avx2>) -> [i16x16<Avx2>; 2] {
        use core::arch::x86_64::{_mm256_unpackhi_epi16, _mm256_unpacklo_epi16};
        [
            _mm256_unpacklo_epi16(a.into(), b.into()).simd_into(t),
            _mm256_unpackhi_epi16(a.into(), b.into()).simd_into(t),
        ]
    }
);

kernel!(
    /// Saturating the sums to i16 preserves every clipped, rounded digit.
    #[inline(always)]
    fn packed_digits(t: Avx2, low: i32x8<Avx2>, high: i32x8<Avx2>, scale: i16) -> i16x16<Avx2> {
        use core::arch::x86_64::{
            _mm256_min_epi16, _mm256_mulhrs_epi16, _mm256_packs_epi32, _mm256_set1_epi16,
            _mm256_sign_epi16,
        };
        let value = _mm256_packs_epi32(low.into(), high.into());
        let signed_scale = _mm256_sign_epi16(_mm256_set1_epi16(scale), value);
        let magnitude = _mm256_mulhrs_epi16(signed_scale, value);
        let signed = _mm256_sign_epi16(magnitude, value);
        _mm256_min_epi16(signed, _mm256_set1_epi16(scale - 1)).simd_into(t)
    }
);

kernel!(
    #[inline(always)]
    fn lane_range(_t: Avx2, low: u16x16<Avx2>, high: u16x16<Avx2>) -> u16 {
        use core::arch::x86_64::{
            _mm_cvtsi128_si32, _mm_max_epu16, _mm_min_epu16, _mm_minpos_epu16, _mm_set1_epi8,
            _mm_xor_si128, _mm256_castsi256_si128, _mm256_extracti128_si256,
        };
        let (low, high) = (low.into(), high.into());
        let low = _mm_min_epu16(
            _mm256_castsi256_si128(low),
            _mm256_extracti128_si256::<1>(low),
        );
        let high = _mm_max_epu16(
            _mm256_castsi256_si128(high),
            _mm256_extracti128_si256::<1>(high),
        );
        let inverted_max = _mm_minpos_epu16(_mm_xor_si128(high, _mm_set1_epi8(-1)));
        let min = _mm_cvtsi128_si32(_mm_minpos_epu16(low)) as u16;
        !(_mm_cvtsi128_si32(inverted_max) as u16) - min
    }
);

kernel!(
    #[inline(always)]
    fn unpack_blocks(t: Avx2, blocks: i32x8<Avx2>) -> [i32x8<Avx2>; 2] {
        use core::arch::x86_64::{_mm256_unpackhi_epi32, _mm256_unpacklo_epi32};
        let blocks = blocks.into();
        [
            _mm256_unpacklo_epi32(blocks, blocks).simd_into(t),
            _mm256_unpackhi_epi32(blocks, blocks).simd_into(t),
        ]
    }
);

/// Offsets of the negated tap reads above and below a sample: each read
/// `center - tap` is taken modulo 2^16 with its offset added, which keeps it
/// in `u16`. The offsets sum to [`COMB_OFFSET`], so that a saturating `u16`
/// add of the two clipped reads clips their negated comb to at most 512.
const ABOVE_OFFSET: u16 = 32512;
const BELOW_OFFSET: u16 = COMB_OFFSET - ABOVE_OFFSET;
const COMB_OFFSET: u16 = u16::MAX - 512;
/// A negated comb plus [`COMB_OFFSET`], read as `i16`, is the comb less this.
const COMB_BIAS: i32 = 65536 - COMB_OFFSET as i32;

/// The centre samples of a row plus [`ABOVE_OFFSET`] and [`BELOW_OFFSET`].
type Centers<S> = (u16x16<S>, u16x16<S>);

/// The samples of `row` from column `col`.
#[expect(clippy::inline_always)]
#[inline(always)]
fn samples<S: Simd>(simd: S, row: &[u16; 28], col: usize) -> u16x16<S> {
    u16x16::from_slice(simd, &row[col..col + 16])
}

/// The offset negated differences `center - tap` of tap `TAP` for row
/// `ROW`: the tap's two mirrored reads.
#[expect(clippy::inline_always)]
#[inline(always)]
fn tap_diffs<S: Simd, W: WindowRows, const TAP: usize, const ROW: usize>(
    simd: S,
    window: &W,
    (above, below): Centers<S>,
) -> (u16x16<S>, u16x16<S>) {
    let (dy, dx) = GDF_COORDS[TAP];
    let row = TAP_REACH + ROW;
    (
        above
            - samples(
                simd,
                window.row(row - dy as usize),
                (TAP_REACH as isize - dx) as usize,
            ),
        below
            - samples(
                simd,
                window.row(row + dy as usize),
                (TAP_REACH as isize + dx) as usize,
            ),
    )
}

/// The negated comb, less [`COMB_BIAS`], of the offset negated reads
/// `above` and `below`, each clipped to its offset tap bounds: the
/// saturating add clips the comb's upper end at 512 and the max its lower
/// end at -511.
#[expect(clippy::inline_always)]
#[inline(always)]
fn clipped_sum<S: Simd>(
    simd: S,
    above: u16x16<S>,
    below: u16x16<S>,
    bounds: &[[u16; 16]; 4],
) -> i16x16<S> {
    let bound = |index: usize| u16x16::from_slice(simd, &bounds[index]);
    let (above, below) = (
        above.max(bound(0)).min(bound(1)),
        below.max(bound(2)).min(bound(3)),
    );
    above
        .saturating_add(below)
        .max(u16x16::splat(simd, COMB_OFFSET - 511))
        .bitcast()
}

/// `a` and `b` with the lanes where `select` (all ones or zero per lane) is
/// set exchanged: two xors of one masked difference, four operations where
/// two AVX2 blends are six micro-ops.
#[expect(clippy::inline_always)]
#[inline(always)]
fn swap<S: Simd>(a: u16x16<S>, b: u16x16<S>, select: u16x16<S>) -> (u16x16<S>, u16x16<S>) {
    let moved = (a ^ b) & select;
    (a ^ moved, b ^ moved)
}

/// The comb of tap `TAP` for row `ROW` plus [`COMB_BIAS`], without the
/// clips: `center2` is the centre doubled less [`COMB_BIAS`]. It is the
/// clipped negated comb, negated, when no tap read differs from the centre
/// by more than the tap's bound or by more than [`LINEAR_RANGE`].
#[expect(clippy::inline_always)]
#[inline(always)]
fn linear_comb<S: Simd, W: WindowRows, const TAP: usize, const ROW: usize>(
    simd: S,
    window: &W,
    center2: u16x16<S>,
) -> u16x16<S> {
    let (dy, dx) = GDF_COORDS[TAP];
    let row = TAP_REACH + ROW;
    samples(
        simd,
        window.row(row - dy as usize),
        (TAP_REACH as isize - dx) as usize,
    ) + samples(
        simd,
        window.row(row + dy as usize),
        (TAP_REACH as isize + dx) as usize,
    ) - center2
}

/// The class lane masks that transpose and mirror the taps.
type Masks<S> = (u16x16<S>, u16x16<S>);

/// The clipped sums of taps `K` and `T`, whose candidate samples coincide:
/// each lane of one reads the tap its class moves `K` to, so the two combs
/// select between the same two diff pairs. `select` is the class mask that
/// sends `K`'s lanes to `T` (`transposed`, or `mirrored` when `K`'s transpose
/// is itself and its mirror is `T`).
#[expect(clippy::inline_always)]
#[inline(always)]
fn paired_combs<
    S: Simd,
    W: WindowRows,
    const K: usize,
    const T: usize,
    const ROW: usize,
    const SWAP: bool,
>(
    simd: S,
    window: &W,
    centers: Centers<S>,
    select: u16x16<S>,
    params: &GdfSymParams,
) -> [i16x16<S>; 2] {
    let (above, below) = tap_diffs::<S, W, K, ROW>(simd, window, centers);
    let (t_above, t_below) = tap_diffs::<S, W, T, ROW>(simd, window, centers);
    let (above, t_above) = if SWAP {
        swap(above, t_above, select)
    } else {
        (above, t_above)
    };
    let (below, t_below) = if SWAP {
        swap(below, t_below, select)
    } else {
        (below, t_below)
    };
    [
        clipped_sum(simd, above, below, &params.slot.bounds[K]),
        clipped_sum(simd, t_above, t_below, &params.slot.bounds[T]),
    ]
}

/// The clipped sums of the tap cycle `A`, `B`, `C`, `D`, whose four combs
/// select among the same four diff pairs: mirroring swaps `A`/`B` and
/// `C`/`D`, transposing swaps the pairs.
#[expect(clippy::inline_always)]
#[inline(always)]
fn cycle_combs<
    S: Simd,
    W: WindowRows,
    const A: usize,
    const B: usize,
    const C: usize,
    const D: usize,
    const ROW: usize,
    const SWAP_TRANSPOSE: bool,
>(
    simd: S,
    window: &W,
    centers: Centers<S>,
    (transposed, mirrored): Masks<S>,
    params: &GdfSymParams,
) -> [i16x16<S>; 4] {
    let (a_above, a_below) = tap_diffs::<S, W, A, ROW>(simd, window, centers);
    let (b_above, b_below) = tap_diffs::<S, W, B, ROW>(simd, window, centers);
    let (c_above, c_below) = tap_diffs::<S, W, C, ROW>(simd, window, centers);
    let (d_above, d_below) = tap_diffs::<S, W, D, ROW>(simd, window, centers);
    let select4 = {
        #[inline(always)]
        |a: u16x16<S>, b: u16x16<S>, c: u16x16<S>, d: u16x16<S>| {
            let ((ab0, ab1), (cd0, cd1)) = (swap(a, b, mirrored), swap(c, d, mirrored));
            if SWAP_TRANSPOSE {
                let ((first, third), (second, fourth)) =
                    (swap(ab0, cd0, transposed), swap(ab1, cd1, transposed));
                [first, second, third, fourth]
            } else {
                [ab0, ab1, cd0, cd1]
            }
        }
    };
    let above = select4(a_above, b_above, c_above, d_above);
    let below = select4(a_below, b_below, c_below, d_below);
    [
        clipped_sum(simd, above[0], below[0], &params.slot.bounds[A]),
        clipped_sum(simd, above[1], below[1], &params.slot.bounds[B]),
        clipped_sum(simd, above[2], below[2], &params.slot.bounds[C]),
        clipped_sum(simd, above[3], below[3], &params.slot.bounds[D]),
    ]
}

/// The [`row_index`] tier whose combs all skip the clips.
const LINEAR: u8 = 0;
/// The [`row_index`] tier whose combs clip in the `TAP_GROUPS` entries of a bit set.
const MIXED: u8 = 1;
/// The [`row_index`] tier whose combs all clip.
const CLIPPED: u8 = 2;

/// The units of [`row_index`], each by one tap of each of its `TAP_GROUPS`
/// entries: the groups of a unit share multiply-adds.
const UNITS: [&[usize]; 6] = [&[4], &[0, 1], &[2, 3], &[8], &[9], &[5]];
/// The comb pairs that skip the clips in every window of tier [`MIXED`]:
/// with fewer, the tier's branches cost more than the clips.
const MIXED_PAIRS: usize = 6;

/// The comb pairs of `unit`.
const fn unit_pairs(unit: &[usize]) -> usize {
    let (mut pairs, mut index) = (0, 0);
    while index < unit.len() {
        pairs += TAP_GROUPS[tap_group(unit[index])].len() / 2;
        index += 1;
    }
    pairs
}

/// The smallest class-0 clip bound of `unit`'s taps in `alpha`.
fn unit_bound(alpha: &[[u16; 4]], unit: &[usize]) -> u16 {
    let groups = unit.iter().flat_map(|&tap| TAP_GROUPS[tap_group(tap)]);
    groups.fold(u16::MAX, |bound, &k| bound.min(alpha[k][0]))
}

/// Bit `g` for each `TAP_GROUPS` entry `g` of `unit`.
const fn unit_groups(unit: &[usize]) -> u32 {
    let (mut groups, mut index) = (0, 0);
    while index < unit.len() {
        groups |= 1 << tap_group(unit[index]);
        index += 1;
    }
    groups
}

/// The `TAP_GROUPS` entry of tap `k`.
const fn tap_group(k: usize) -> usize {
    let mut group = 0;
    loop {
        let mut index = 0;
        while index < TAP_GROUPS[group].len() {
            if TAP_GROUPS[group][index] == k {
                return group;
            }
            index += 1;
        }
        group += 1;
    }
}

/// The three § 7.20.5 `gdfIdx` sums of a row, in the halves of [`unpack_blocks`].
type Sums = [[i32x8<Avx2>; 2]; 3];

/// The § 7.20.5 error index `pos` of the biased `gdfIdx` sums `sums`.
#[expect(clippy::inline_always)]
#[inline(always)]
fn error_index(simd: Avx2, sums: Sums, params: &GdfSymParams) -> [u16; 16] {
    let scale = params.scale;
    let [first, second, third] = sums.map(|[low, high]| packed_digits(simd, low, high, scale));
    let slot = &params.slot;
    (first * slot.index_radix_sq + second * slot.index_radix + third + slot.index_offset)
        .bitcast::<u16x16<Avx2>>()
        .to_array()
}

/// The § 7.20.5 error indices of row `ROW` of 16 samples of any class mix:
/// each `COMB_PAIRS` slot's combs, paired by [`unpack_pairs`], go
/// into the sums from `init` as soon as they exist. Taps are grouped so that
/// each group's combs share their candidate samples and selects: a tap and
/// its transpose read mirrored offsets, and taps `4`, `6`, `7`, `11` form a
/// cycle. Each of the [`UNITS`] skips the clips and swaps its combs instead
/// of each diff in tier [`LINEAR`], and in tier [`MIXED`] when `clipped` has
/// bit `g` clear for each of its `TAP_GROUPS` entries `g`. Each unit
/// puts its own combs into the sums, adding where it skips the clips and
/// subtracting where it clips: the two forms keep the compiler from merging
/// them after the branch, which would hold every product on the stack. Out
/// of line, so that the rows share no loads that would spill.
#[inline(never)]
fn row_index<W: WindowRows, const ROW: usize, const TIER: u8, const SWAP_TRANSPOSE: bool>(
    simd: Avx2,
    window: &W,
    masks: &Masks<Avx2>,
    gradient: &[i32x8<Avx2>; 2],
    clipped: u32,
    params: &GdfSymParams,
) -> [u16; 16] {
    splot_core::in_scope!(simd, {
        let center = samples(simd, window.row(TAP_REACH + ROW), TAP_REACH);
        let centers = (center + ABOVE_OFFSET, center + BELOW_OFFSET);
        let center2 = centers.0 + centers.1;
        let (transposed, mirrored) = *masks;
        macro_rules! unit {
            ($unit:literal, |$linear:ident| $body:block) => {{
                const GROUPS: u32 = unit_groups(UNITS[$unit]);
                if TIER == LINEAR || (TIER == MIXED && clipped & GROUPS == 0) {
                    let $linear = true;
                    $body
                } else {
                    let $linear = false;
                    $body
                }
            }};
        }
        macro_rules! pair {
            ($linear:ident, $k:literal, $t:literal, $select:expr, $swap:expr) => {
                if $linear {
                    let k = linear_comb::<Avx2, W, $k, ROW>(simd, window, center2);
                    let t = linear_comb::<Avx2, W, $t, ROW>(simd, window, center2);
                    let (k, t) = if $swap { swap(k, t, $select) } else { (k, t) };
                    [k.bitcast(), t.bitcast()]
                } else {
                    paired_combs::<Avx2, W, $k, $t, ROW, $swap>(
                        simd, window, centers, $select, params,
                    )
                }
            };
        }
        let bias = &params.slot.tap_bias;
        let mut sums = [
            [i32x8::splat(simd, bias[0]); 2],
            [i32x8::splat(simd, bias[1]); 2],
            *gradient,
        ];
        let mut add = |linear: bool, slot: usize, a: i16x16<Avx2>, b: i16x16<Avx2>| {
            splot_core::in_scope!(simd, {
                let pair = unpack_pairs(simd, a, b);
                accumulate(simd, &mut sums, (slot, pair, !linear), params);
            });
        };
        unit!(0, |linear| {
            let [tap4, tap6, tap7, tap11] = if linear {
                let comb = {
                    #[inline(always)]
                    |tap: u16x16<Avx2>| tap.bitcast::<i16x16<Avx2>>()
                };
                let (a, b) = swap(
                    linear_comb::<Avx2, W, 4, ROW>(simd, window, center2),
                    linear_comb::<Avx2, W, 6, ROW>(simd, window, center2),
                    mirrored,
                );
                let (c, d) = swap(
                    linear_comb::<Avx2, W, 7, ROW>(simd, window, center2),
                    linear_comb::<Avx2, W, 11, ROW>(simd, window, center2),
                    mirrored,
                );
                let ((first, third), (second, fourth)) = if SWAP_TRANSPOSE {
                    (swap(a, c, transposed), swap(b, d, transposed))
                } else {
                    ((a, c), (b, d))
                };
                [comb(first), comb(second), comb(third), comb(fourth)]
            } else {
                cycle_combs::<Avx2, W, 4, 6, 7, 11, ROW, SWAP_TRANSPOSE>(
                    simd, window, centers, *masks, params,
                )
            };
            add(linear, 5, tap4, tap6);
            add(linear, 6, tap7, tap11);
        });
        unit!(1, |linear| {
            let [tap0, tap12] = pair!(linear, 0, 12, transposed, SWAP_TRANSPOSE);
            let [tap1, tap13] = pair!(linear, 1, 13, transposed, SWAP_TRANSPOSE);
            add(linear, 0, tap0, tap1);
            add(linear, 1, tap12, tap13);
        });
        unit!(2, |linear| {
            let [tap2, tap14] = pair!(linear, 2, 14, transposed, SWAP_TRANSPOSE);
            let [tap3, tap15] = pair!(linear, 3, 15, transposed, SWAP_TRANSPOSE);
            add(linear, 2, tap2, tap3);
            add(linear, 3, tap14, tap15);
            add(linear, 4, tap3, tap15);
        });
        unit!(3, |linear| {
            let [tap8, tap10] = pair!(linear, 8, 10, mirrored, true);
            add(linear, 7, tap8, tap10);
        });
        unit!(4, |linear| {
            let [tap9, tap17] = pair!(linear, 9, 17, transposed, SWAP_TRANSPOSE);
            add(linear, 8, tap9, tap17);
        });
        unit!(5, |linear| {
            let [tap5, tap16] = pair!(linear, 5, 16, transposed, SWAP_TRANSPOSE);
            add(linear, 9, tap5, tap16);
        });
        error_index(simd, sums, params)
    })
}

/// Filters in place a row pair of 16 samples whose class changes every two
/// samples, reading class-0 weights and moving each lane's taps by its
/// class. A window with `tap_range` 0 adds zero at every tap, so its sums
/// stay at the bias.
#[expect(clippy::inline_always)]
#[inline(always)]
fn slot_rows_with<W: WindowRows, R: RowSink>(
    simd: Avx2,
    window: &W,
    mut sink: R,
    classes: i32x8<Avx2>,
    block: &GdfBlock,
    params: &GdfSymParams,
) {
    let range = window_range(simd, window, params.slot.mixed_bound, |low, high| {
        lane_range(simd, low, high)
    });
    let flat = range == 0;
    if flat && params.keeps_flat && (classes >> 2).simd_eq(i32x8::splat(simd, 0)).all_true() {
        sink.keep(simd);
        return;
    }
    if flat {
        let bias = &params.bias;
        let init = [
            unpack_blocks(simd, i32x8::splat(simd, bias[0])),
            unpack_blocks(simd, i32x8::splat(simd, bias[1])),
            unpack_blocks(simd, (classes >> 2) + bias[2]),
        ];
        let pos = error_index(simd, init, params);
        sink.row(simd, 0, &pos, block);
        sink.row(simd, 1, &pos, block);
        return;
    }
    let gradient = unpack_blocks(simd, (classes >> 2) + params.slot.tap_bias[2]);
    let zero = u16x16::splat(simd, 0);
    let masks = (
        ((classes << 31) >> 31).bitcast::<u16x16<Avx2>>(),
        ((classes << 30) >> 31).bitcast::<u16x16<Avx2>>(),
    );
    let clipped = params.slot.mixed_groups;
    macro_rules! rows {
        ($tier:ident, $swap_transpose:literal) => {{
            let pos = row_index::<W, 0, $tier, $swap_transpose>(
                simd, window, &masks, &gradient, clipped, params,
            );
            sink.row(simd, 0, &pos, block);
            let pos = row_index::<W, 1, $tier, $swap_transpose>(
                simd, window, &masks, &gradient, clipped, params,
            );
            sink.row(simd, 1, &pos, block);
        }};
    }
    match (range == ROUGH, masks.0.simd_eq(zero).all_true()) {
        (false, _) if range <= params.slot.linear_bound => rows!(LINEAR, true),
        (false, true) => rows!(MIXED, false),
        (false, false) => rows!(MIXED, true),
        (true, true) => rows!(CLIPPED, false),
        (true, false) => rows!(CLIPPED, true),
    }
}

#[cfg(test)]
#[test]
fn lane_range_matches_lane_extremes() {
    let Some(simd) = fearless_simd::Level::baseline().as_avx2() else {
        return;
    };
    let mut seed = 0x9e37_79b9_u32;
    for case in 0..256 {
        let mut sample = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            match (seed >> 8) % 8 {
                0 if case % 2 == 0 => 0,
                1 if case % 3 == 0 => u16::MAX,
                _ => (seed >> 16) as u16,
            }
        };
        let pairs: [(u16, u16); 16] = core::array::from_fn(|_| {
            let (a, b) = (sample(), sample());
            (a.min(b), a.max(b))
        });
        let (low, high) = (pairs.map(|pair| pair.0), pairs.map(|pair| pair.1));
        let expected =
            high.iter().max().copied().unwrap_or(0) - low.iter().min().copied().unwrap_or(0);
        let lanes = (
            u16x16::from_slice(simd, &low),
            u16x16::from_slice(simd, &high),
        );
        assert_eq!(lane_range(simd, lanes.0, lanes.1), expected, "case {case}");
    }
}

#[cfg(test)]
#[test]
fn classify_chunk_avx2_matches_generic() {
    let Some(simd) = fearless_simd::Level::baseline().as_avx2() else {
        return;
    };
    let mut seed = 0x517c_c1b7_u32;
    let mut next = || {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        seed >> 16
    };
    for case in 0..256 {
        let mut grad = || {
            core::array::from_fn::<i16, 16, _>(|_| match case {
                0 => 0,
                1 => 8184,
                2 => 4092,
                _ => (next() % 8185) as i16,
            })
        };
        let sums = [grad(), grad(), grad(), grad()];
        let next_sums = if case == 2 {
            sums
        } else {
            [grad(), grad(), grad(), grad()]
        };
        let tables = [
            core::array::from_fn(|_| (next() % 512) as i16),
            core::array::from_fn(|_| ((next() % 1025) as i16) - 512),
            core::array::from_fn(|_| (next() % 512) as i16),
            core::array::from_fn(|_| ((next() % 1025) as i16) - 512),
        ];
        let sums_v = sums.map(|v| i16x16::from_slice(simd, &v));
        let next_v = next_sums.map(|v| i16x16::from_slice(simd, &v));
        let actual = classify_chunk_avx2(simd, sums_v, next_v, &tables).to_array();
        let expected = super::classify_chunk(simd, sums_v, next_v, &tables).to_array();
        assert_eq!(actual, expected, "case {case}");
    }
}
