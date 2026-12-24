// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.12.2 motion vector candidate stacks of single and compound blocks.

use core::hint::select_unpredictable;

use splot_core::headers::sequence::DrlReorder;

use super::derived::MAX_DR_STACK_SIZE;
use super::{
    CWP_EQUAL, FixedStack, LeafRecord, MAX_PR_NUM, MAX_REF_MV_STACK_SIZE, MotionVector,
    MvBlockContext, NeighbourFlags, NeighbourMvGrid, RefMvBank, TIP_REF_FRAME, TIP_REFS,
    TemporalMvView, clamp_mv, mv_in_frame_bounds, mv_stack_spatial_probes,
};

const MIXTURE_PAIRS: [(usize, usize); 6] = [(0, 1), (1, 0), (0, 2), (2, 0), (1, 2), (2, 1)];
const NEAREST_PROBES: u16 = 0b0_0011_1111;
const TOP_LEFT_PROBE: u16 = 0b0_0100_0000;
const FAR_PROBES: u16 = 0b1_1000_0000;

/// The leaves under the § 7.12.2 probes of `block`, in scan order.
#[derive(Clone, Copy)]
pub(super) struct SpatialScan<'g> {
    pub(super) grid: &'g NeighbourMvGrid,
    pub(super) block: &'g MvBlockContext,
    pub(super) temporal: Option<&'g TemporalMvView<'g>>,
    leaves: [&'g LeafRecord; 9],
    rows: [i32; 9],
    cols: [i32; 9],
    present: u16,
}

impl<'g> SpatialScan<'g> {
    #[inline]
    #[expect(clippy::needless_bitwise_bool, reason = "branch-free hot path")]
    pub(super) fn new(
        grid: &'g NeighbourMvGrid,
        block: &'g MvBlockContext,
        temporal: Option<&'g TemporalMvView<'g>>,
    ) -> Self {
        let (rows, cols, enabled) = mv_stack_spatial_probes(block);
        let leaves = grid.probed_leaves(block, (&rows, &cols, enabled));
        let beside =
            |near: &LeafRecord, far: &LeafRecord| near.is_resolved() & (near.base_c != far.base_c);
        let far = u16::from(beside(leaves[0], leaves[7])) << 7
            | u16::from(beside(leaves[2], leaves[8])) << 8;
        let resolved = Self::bits(&leaves, NeighbourFlags::is_resolved);
        Self {
            grid,
            block,
            temporal,
            leaves,
            rows,
            cols,
            present: enabled & resolved & (far | !FAR_PROBES),
        }
    }

    #[inline]
    pub(super) const fn with_block<'a>(self, block: &'a MvBlockContext) -> SpatialScan<'a>
    where
        'g: 'a,
    {
        SpatialScan { block, ..self }
    }

    #[inline]
    fn bits(leaves: &[&LeafRecord; 9], test: impl Fn(NeighbourFlags) -> bool) -> u16 {
        let bit = |(index, leaf): (usize, &&LeafRecord)| u16::from(test(leaf.flags)) << index;
        leaves
            .iter()
            .enumerate()
            .map(bit)
            .fold(0, |all, bit| all | bit)
    }

    /// Probes whose leaf predicts from the references of the block, itself or through its TIP pair.
    #[inline]
    fn naming<const LISTS: usize>(&self) -> u16 {
        let ref_frame0 = self.block.ref_frame0;
        let own = NeighbourFlags::refs_of(ref_frame0, self.block.ref_frame1);
        let tip_names = self
            .temporal
            .and_then(|t| t.tip_references())
            .is_some_and(|tip| {
                if LISTS == 1 {
                    tip.past_ref == ref_frame0 || tip.future_ref == ref_frame0
                } else {
                    NeighbourFlags::refs_of(tip.past_ref, Some(tip.future_ref)) == own
                }
            });
        let tip = if tip_names { TIP_REFS } else { own };
        let names = |flags: NeighbourFlags| {
            let itself = if LISTS == 1 {
                (flags.list_ref_frame(0) == ref_frame0) | (flags.list_ref_frame(1) == ref_frame0)
            } else {
                flags.refs() == own
            };
            itself | (flags.refs() == tip)
        };
        self.present & Self::bits(&self.leaves, names)
    }

    /// Absolute position of probe `index`.
    fn target(&self, index: usize) -> (i32, i32) {
        (
            self.block.mi_row as i32 + self.rows[index],
            self.block.mi_col as i32 + self.cols[index],
        )
    }

    /// Both motion vectors the TIP leaf under probe `index` predicts with.
    pub(super) fn tip_mvs(&self, index: usize) -> Option<[MotionVector; 2]> {
        self.temporal?
            .tip_spatial_mvs(self.grid, self.target(index), self.leaves[index])
    }

    /// The leaves found, each with its probe and its position, in scan order.
    pub(super) fn found(&self) -> impl Iterator<Item = (usize, &'g LeafRecord, (i32, i32))> + '_ {
        (0..self.leaves.len())
            .filter(|index| self.present >> index & 1 != 0)
            .map(|index| (index, self.leaves[index], self.target(index)))
    }
}

/// What a candidate carries next to its motion vectors.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct CandidateSource {
    offsets: [i8; 2],
    cwp_weight: i16,
}

impl CandidateSource {
    const NONE: Self = Self {
        offsets: [0; 2],
        cwp_weight: CWP_EQUAL,
    };
}

/// Candidates of `LISTS` motion vectors each. The slot behind the last candidate takes writes that do not count.
#[derive(Clone, Debug)]
pub struct CandidateStack<const LISTS: usize> {
    mvs: [[MotionVector; LISTS]; MAX_REF_MV_STACK_SIZE + 1],
    weights: [u32; MAX_REF_MV_STACK_SIZE + 1],
    sources: [CandidateSource; MAX_REF_MV_STACK_SIZE + 1],
    len: usize,
    prune_count: usize,
}

/// Candidates of a single-reference block.
pub type MvStack = CandidateStack<1>;
/// Candidates of a compound block.
pub type CompoundMvStack = CandidateStack<2>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CompoundMvCandidate {
    pub(crate) mvs: [MotionVector; 2],
    pub(crate) cwp_weight: i16,
}

impl CompoundMvCandidate {
    /// The candidate with one vector from the stack of each list.
    pub const fn from_lists(mvs: [MotionVector; 2]) -> Self {
        Self {
            mvs,
            cwp_weight: CWP_EQUAL,
        }
    }
}

impl MvStack {
    /// The candidate at `idx`.
    #[inline]
    pub fn candidate(&self, idx: usize) -> MotionVector {
        self.entry(idx).0[0]
    }

    /// The candidates in stack order.
    pub fn candidates(&self) -> impl Iterator<Item = MotionVector> + '_ {
        self.mvs[..self.len].iter().map(|&[mv]| mv)
    }

    pub(crate) fn candidate_offsets(&self, idx: usize) -> (i32, i32) {
        let [row, col] = self.entry(idx).1.offsets;
        (i32::from(row), i32::from(col))
    }
}

impl PartialEq for MvStack {
    fn eq(&self, other: &Self) -> bool {
        let n = self.len;
        n == other.len
            && self.mvs[..n] == other.mvs[..n]
            && (0..n).all(|i| self.sources[i].offsets == other.sources[i].offsets)
    }
}

impl Eq for MvStack {}

impl CompoundMvStack {
    #[cfg(test)]
    pub(crate) fn from_candidates(candidates: Vec<CompoundMvCandidate>) -> Self {
        let mut stack = Self::new();
        for CompoundMvCandidate { mvs, cwp_weight } in candidates {
            let source = CandidateSource {
                offsets: [0; 2],
                cwp_weight,
            };
            stack.place(stack.len, mvs, 0, source);
        }
        stack
    }

    /// The candidate at `idx`.
    #[inline]
    pub fn candidate(&self, idx: usize) -> CompoundMvCandidate {
        let (mvs, CandidateSource { cwp_weight, .. }) = self.entry(idx);
        CompoundMvCandidate { mvs, cwp_weight }
    }
}

impl<const LISTS: usize> CandidateStack<LISTS> {
    pub(super) const fn new() -> Self {
        Self {
            mvs: [[MotionVector::ZERO; LISTS]; MAX_REF_MV_STACK_SIZE + 1],
            weights: [0; MAX_REF_MV_STACK_SIZE + 1],
            sources: [CandidateSource::NONE; MAX_REF_MV_STACK_SIZE + 1],
            len: 0,
            prune_count: 0,
        }
    }

    #[cfg(test)]
    pub(super) fn entries(&self) -> Vec<([MotionVector; LISTS], CandidateSource)> {
        (0..self.len).map(|idx| self.entry(idx)).collect()
    }

    #[inline]
    fn entry(&self, idx: usize) -> ([MotionVector; LISTS], CandidateSource) {
        if idx < self.len {
            (self.mvs[idx], self.sources[idx])
        } else {
            ([MotionVector::ZERO; LISTS], CandidateSource::NONE)
        }
    }

    /// Index of the first candidate equal to `mvs`; the length when there is none or the pruning budget is spent.
    #[inline]
    fn find(&mut self, mvs: &[MotionVector; LISTS]) -> usize {
        if self.len == 0 {
            return 0;
        }
        if self.prune_count >= MAX_PR_NUM {
            return self.len;
        }
        let mut found = self.len;
        for (index, entry) in self.mvs[..MAX_REF_MV_STACK_SIZE].iter().enumerate().rev() {
            let differs = |list: usize| entry[list].bits() ^ mvs[list].bits();
            let equal = (0..LISTS).fold(0, |all, list| all | differs(list)) == 0;
            found = select_unpredictable(equal, index, found);
        }
        self.prune_count += (found + 1).min(self.len);
        found.min(self.len)
    }

    /// Adds `weight` to candidate `at`, which is a new one when it is the length. Tells whether the stack grew.
    #[inline]
    #[expect(clippy::needless_bitwise_bool, reason = "branch-free hot path")]
    fn place(
        &mut self,
        at: usize,
        mvs: [MotionVector; LISTS],
        weight: u32,
        source: CandidateSource,
    ) -> bool {
        let len = self.len;
        self.mvs[len] = mvs;
        self.sources[len] = source;
        self.weights[len] = 0;
        self.weights[at] += weight;
        let grown = (at == len) & (len < MAX_REF_MV_STACK_SIZE);
        self.len = len + usize::from(grown);
        grown
    }

    #[inline]
    fn merge(&mut self, mvs: [MotionVector; LISTS], weight: u32, source: CandidateSource) -> bool {
        let at = self.find(&mvs);
        self.place(at, mvs, weight, source)
    }

    /// Merges the leaves under `probes`, all of them named by [`SpatialScan::naming`].
    #[inline(never)]
    #[expect(clippy::needless_bitwise_bool, reason = "branch-free hot path")]
    fn add_spatial(
        &mut self,
        scan: &SpatialScan<'_>,
        mut probes: u16,
        global_mvs: &[MotionVector; LISTS],
    ) {
        while probes != 0 && self.len < MAX_REF_MV_STACK_SIZE {
            let index = probes.trailing_zeros() as usize;
            probes &= probes - 1;
            let (leaf, row, col) = (scan.leaves[index], scan.rows[index], scan.cols[index]);
            let weight = u32::from((col >= -1) & (row & col != -1));
            let source = CandidateSource {
                offsets: [row as i8, col as i8],
                cwp_weight: leaf.cwp_weight(),
            };
            let flags = leaf.flags;
            let lists = [0, 1].map(|list| flags.list_ref_frame(list) == scan.block.ref_frame0);
            if flags.moves_as_stored()
                && (LISTS == 2 || lists[0] != lists[1])
                && lists != [false; 2]
            {
                let first = select_unpredictable(lists[0], leaf.mv, leaf.mv1);
                let mvs = core::array::from_fn(|list| if list == 0 { first } else { leaf.mv1 });
                self.merge(mvs, weight, source);
            } else {
                self.add_modelled(scan, index, global_mvs, (weight, source));
            }
        }
    }

    /// Merges a leaf whose motion is not its stored vector: TIP, global or warped, or one naming a reference twice.
    #[inline(never)]
    fn add_modelled(
        &mut self,
        scan: &SpatialScan<'_>,
        index: usize,
        global_mvs: &[MotionVector; LISTS],
        (weight, source): (u32, CandidateSource),
    ) {
        let (grid, leaf, target) = (scan.grid, scan.leaves[index], scan.target(index));
        let ref_frame0 = scan.block.ref_frame0;
        let mut merge = |mvs| {
            self.merge(mvs, weight, source);
        };
        if leaf.flags.refs() == TIP_REFS && ref_frame0 != TIP_REF_FRAME {
            let refs = scan.temporal.and_then(|temporal| temporal.tip_references());
            let (Some(refs), Some(mvs)) = (refs, scan.tip_mvs(index)) else {
                return;
            };
            let source = CandidateSource {
                cwp_weight: CWP_EQUAL,
                ..source
            };
            if LISTS == 2 {
                self.merge(core::array::from_fn(|list| mvs[list]), weight, source);
                return;
            }
            for (ref_frame, mv) in [refs.past_ref, refs.future_ref].into_iter().zip(mvs) {
                if ref_frame == ref_frame0 {
                    self.merge([mv; LISTS], weight, source);
                }
            }
            return;
        }
        let mv = |list: usize, global_mv| {
            if leaf.is_global_mv(list) {
                global_mv
            } else {
                grid.sub_mv(leaf, list, target)
            }
        };
        if LISTS == 2 {
            return merge(core::array::from_fn(|list| mv(list, global_mvs[list])));
        }
        for list in 0..2 {
            if leaf.flags.list_ref_frame(list) == ref_frame0 {
                merge([mv(list, global_mvs[0]); LISTS]);
            }
        }
    }

    fn add_temporal(&mut self, scan: &SpatialScan<'_>) {
        let block = scan.block;
        let is_pair = block.ref_frame1.is_some();
        let Some(temporal) = scan.temporal.filter(|_| is_pair == (LISTS == 2)) else {
            return;
        };
        let (row_end, col_end) = (block.bh4.min(16), block.bw4.min(16));
        let [step_h4, step_w4] = [block.bh4, block.bw4].map(|size| if size >= 16 { 4 } else { 2 });
        let samples = [
            (row_end >= step_h4 && col_end >= step_w4)
                .then(|| (row_end - step_h4, col_end - step_w4)),
            (row_end >= 3 * step_h4 || col_end >= 3 * step_w4)
                .then_some((row_end >> 1, col_end >> 1)),
        ];
        for (delta_row, delta_col) in samples.into_iter().flatten() {
            let (row, col) = (block.mi_row + delta_row, block.mi_col + delta_col);
            if self.len >= MAX_REF_MV_STACK_SIZE || !scan.grid.is_inside(row, col) {
                continue;
            }
            let sample = |ref_frame| temporal.motion_field_mv(ref_frame, row >> 1, col >> 1);
            let Some(first) = sample(block.ref_frame0) else {
                continue;
            };
            let (second, weight) = match block.ref_frame1 {
                Some(ref_frame1) => (sample(ref_frame1), Some(1)),
                None => (Some(first), temporal.single_ref_weight(block.ref_frame0)),
            };
            let (Some(second), Some(weight)) = (second, weight) else {
                continue;
            };
            let mvs = core::array::from_fn(|list| if list == 0 { first } else { second });
            if self.merge(mvs, weight, CandidateSource::NONE) {
                break;
            }
        }
    }

    /// Swaps the heaviest of the first `nearest` candidates, the earliest one of equals, to the front.
    #[expect(clippy::needless_bitwise_bool, reason = "branch-free hot path")]
    fn move_heaviest_to_front(&mut self, nearest: usize) {
        let (mut heaviest, mut top) = (0, self.weights[0]);
        for (index, &weight) in self.weights.iter().enumerate().skip(1) {
            let heavier = (index < nearest) & (weight > top);
            heaviest = select_unpredictable(heavier, index, heaviest);
            top = select_unpredictable(heavier, weight, top);
        }
        self.mvs.swap(0, heaviest);
        self.sources.swap(0, heaviest);
    }

    fn clamp_all(&mut self, block: &MvBlockContext) {
        for mvs in &mut self.mvs {
            *mvs = mvs.map(|mv| clamp_mv(block, mv));
        }
    }

    /// Completes a stack of at most `need` candidates from the bank of reference motion vectors, `derive` and mixtures.
    #[inline(never)]
    fn fill(
        &mut self,
        block: &MvBlockContext,
        global_mvs: &[MotionVector; LISTS],
        bank: Option<(&RefMvBank, usize)>,
        need: usize,
        derive: impl FnOnce() -> FixedStack<[MotionVector; LISTS], MAX_DR_STACK_SIZE>,
    ) {
        let max_count = bank.map_or(MAX_REF_MV_STACK_SIZE, |(_, count)| count);
        let max_count = max_count.min(need.saturating_add(1));
        if LISTS == 1
            && let Some((bank, _)) = bank
        {
            self.fill_from_bank(block, bank, max_count);
        }
        if self.len < max_count {
            for &mvs in derive().iter() {
                if self.len < max_count {
                    self.merge(mvs, 0, CandidateSource::NONE);
                }
            }
        }
        if LISTS == 2
            && let Some((bank, _)) = bank
        {
            self.fill_from_bank(block, bank, max_count);
        }
        if self.len <= need {
            self.fill_mixtures(block, global_mvs);
        }
    }

    pub(super) fn fill_from_bank(
        &mut self,
        block: &MvBlockContext,
        bank: &RefMvBank,
        max_count: usize,
    ) {
        for entry in bank.newest_first(block.ref_frame0, block.ref_frame1) {
            if self.len >= max_count {
                return;
            }
            let mvs = core::array::from_fn(|list| if list == 0 { entry.mv0 } else { entry.mv1 });
            let at = self.find(&mvs);
            if at == self.len && mvs.iter().all(|&mv| mv_in_frame_bounds(block, mv)) {
                let cwp_weight = entry.cwp_weight;
                let offsets = [0; 2];
                self.place(
                    at,
                    mvs,
                    0,
                    CandidateSource {
                        offsets,
                        cwp_weight,
                    },
                );
            }
        }
    }

    /// Adds the global motion and the row and column mixtures of the first candidates.
    fn fill_mixtures(&mut self, block: &MvBlockContext, global_mvs: &[MotionVector; LISTS]) {
        self.clamp_all(block);
        self.merge(*global_mvs, 0, CandidateSource::NONE);
        let pairs = match self.len {
            _ if block.bw4 <= 8 || block.bh4 <= 8 => 0,
            0 | 1 => 0,
            2 => 2,
            _ => MIXTURE_PAIRS.len(),
        };
        for &(y, x) in &MIXTURE_PAIRS[..pairs] {
            let mvs = core::array::from_fn(|list| MotionVector {
                row: self.mvs[y][list].row,
                col: self.mvs[x][list].col,
            });
            self.merge(mvs, 0, CandidateSource::NONE);
        }
    }
}

/// Runs the § 7.12.2 scans until more than `need` candidates are known and fills a stack they leave short.
pub(super) fn find_candidates<const LISTS: usize>(
    scan: &SpatialScan<'_>,
    global_mvs: &[MotionVector; LISTS],
    bank: Option<(&RefMvBank, usize)>,
    (drl_reorder, temporal_first): (DrlReorder, bool),
    need: usize,
    derive: impl FnOnce() -> FixedStack<[MotionVector; LISTS], MAX_DR_STACK_SIZE>,
) -> CandidateStack<LISTS> {
    let mut stack = CandidateStack::new();
    let named = scan.naming::<LISTS>();
    if temporal_first {
        stack.add_temporal(scan);
    }
    stack.add_spatial(scan, named & NEAREST_PROBES, global_mvs);
    if !temporal_first {
        stack.add_temporal(scan);
    }
    if stack.len <= need || drl_reorder == DrlReorder::Constraint {
        stack.add_spatial(scan, named & TOP_LEFT_PROBE, global_mvs);
    }
    let nearest = stack.len;
    if stack.len <= need {
        stack.add_spatial(scan, named & FAR_PROBES, global_mvs);
    }
    let sorted = match drl_reorder {
        DrlReorder::Always => true,
        DrlReorder::Constraint => !temporal_first && nearest >= 4,
        DrlReorder::Disabled => false,
    };
    if sorted {
        stack.move_heaviest_to_front(nearest);
    }
    if stack.len <= need {
        stack.fill(scan.block, global_mvs, bank, need, derive);
    }
    stack.len = stack.len.min(need.saturating_add(1));
    stack.clamp_all(scan.block);
    stack
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn mv(row: i32, col: i32) -> MotionVector {
        MotionVector { row, col }
    }

    fn source(tag: i32) -> CandidateSource {
        CandidateSource {
            offsets: [-1, tag as i8],
            cwp_weight: tag as i16,
        }
    }

    fn stack_of<const LISTS: usize>(
        mvs: impl Fn(i32) -> [MotionVector; LISTS],
        count: usize,
    ) -> CandidateStack<LISTS> {
        let mut stack = CandidateStack::new();
        for tag in 0..count as i32 {
            assert!(stack.merge(mvs(tag), 1, source(tag)));
        }
        stack
    }

    fn keeps_the_first_six<const LISTS: usize>(mvs: impl Fn(i32) -> [MotionVector; LISTS]) {
        let mut stack = stack_of(&mvs, MAX_REF_MV_STACK_SIZE);
        let full: Vec<_> = (0..6).map(|tag| (mvs(tag), source(tag))).collect();
        assert!(!stack.merge(mvs(6), 1, source(6)));
        assert_eq!(stack.entries(), full);
        stack.prune_count = 0;
        assert!(!stack.merge(mvs(1), 1, source(9)));
        assert_eq!((stack.entries(), stack.weights[1]), (full, 2));
    }

    #[test]
    fn full_stacks_drop_new_candidates_and_still_merge_equal_ones() {
        keeps_the_first_six(|tag| [mv(0, tag)]);
        keeps_the_first_six(|tag| [mv(0, tag), mv(1, tag)]);
        keeps_the_first_six(|tag| [mv(7, 7), mv(1, tag)]);
    }

    #[test]
    fn a_spent_pruning_budget_keeps_equal_candidates() {
        let mut stack = stack_of(|tag| [mv(0, tag)], 2);
        assert!(!stack.merge([mv(0, 1)], 1, source(5)));
        stack.prune_count = MAX_PR_NUM;
        assert!(stack.merge([mv(0, 1)], 1, source(5)));
        let mvs = stack.candidates().map(|mv| mv.col).collect::<Vec<_>>();
        assert_eq!((mvs, &stack.weights[..3]), (vec![0, 1, 1], &[1, 2, 1][..]));
    }

    #[test]
    fn derived_candidates_keep_their_order_up_to_the_drl_limit() {
        let block = MvBlockContext {
            mi_row: 0,
            mi_col: 0,
            bw4: 4,
            bh4: 4,
            sb_h4: 16,
            ref_frame0: 0,
            ref_frame1: None,
            mi_rows: 16,
            mi_cols: 16,
        };
        let mut stack = stack_of(|tag| [mv(17, tag - 10)], 3);
        let derive = || FixedStack::from_entries([[mv(10, 365)], [mv(-6, 233)]]);
        stack.fill(&block, &[MotionVector::ZERO], None, 3, derive);
        let entries = stack.entries();
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[3], ([mv(10, 365)], CandidateSource::NONE));
    }

    #[test]
    fn mixtures_cross_rows_and_columns_of_every_list() {
        let block = MvBlockContext {
            mi_row: 0,
            mi_col: 0,
            bw4: 16,
            bh4: 16,
            sb_h4: 16,
            ref_frame0: 0,
            ref_frame1: Some(1),
            mi_rows: 16,
            mi_cols: 16,
        };
        let pairs = [[MotionVector::ZERO; 2], [mv(-8, 0), mv(-9, 1)]];
        let mut stack = stack_of(|tag| pairs[tag as usize], 2);
        stack.fill_mixtures(&block, &[MotionVector::ZERO; 2]);
        let mixed = [[mv(0, 0), mv(0, 1)], [mv(-8, 0), mv(-9, 0)]];
        assert_eq!(stack.mvs[2..4], mixed);
        assert_eq!(stack.len, 4);
    }

    #[test]
    fn the_earliest_of_the_heaviest_near_candidates_moves_to_the_front() {
        let mut stack = stack_of(|tag| [mv(0, tag)], 5);
        stack.weights[..5].copy_from_slice(&[1, 3, 3, 2, 9]);
        stack.move_heaviest_to_front(4);
        let mvs = stack.candidates().map(|mv| mv.col).collect::<Vec<_>>();
        assert_eq!(mvs, [1, 0, 2, 3, 4]);
    }
}
