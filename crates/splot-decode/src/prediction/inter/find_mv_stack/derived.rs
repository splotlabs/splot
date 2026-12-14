// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{
    CWP_EQUAL, CompoundMvCandidate, CompoundMvStackEntry, FixedStack, MAX_PR_NUM,
    MAX_REF_MV_STACK_SIZE, MotionVector, MvBlockContext, MvStackEntry, NeighbourFlags,
    OrderHintMvContext, TIP_REF_FRAME, TemporalMvView, insert_compound_mv_stack_entry,
};

const MAX_DR_STACK_SIZE: usize = 4;
const MAX_DR_PR_NUM: usize = 2;
const COMPOUND_PENDING_SOURCES: usize = 9;
const PENDING_SOURCES: usize = 8;

fms_structs! {
    #[derive(Clone, Copy, Default, Eq, PartialEq)]
    struct SingleMvCandidate { ref_frame: i8, mv: MotionVector }
    #[derive(Clone, Copy, Default)]
    struct CompoundDerivedSource { candidates: [Option<(i8, MotionVector)>; 2], global_mv: [bool; 2] }
    pub(super) struct CompoundDerivedMvState {
        entries: FixedStack<[MotionVector; 2], MAX_DR_STACK_SIZE>,
        singles: FixedStack<SingleMvCandidate, MAX_DR_STACK_SIZE>,
        prune_count: usize, single_prune_count: usize,
        pending: FixedStack<CompoundDerivedSource, COMPOUND_PENDING_SOURCES>,
    }
    pub(super) struct CompoundScanState {
        pub(super) entries: FixedStack<CompoundMvStackEntry, MAX_REF_MV_STACK_SIZE>,
        pub(super) prune_count: usize, pub(super) derived: CompoundDerivedMvState,
        pub(super) global_mvs: [MotionVector; 2],
    }
    #[derive(Clone, Copy)]
    struct DerivedSource { refs: [i8; 2], mvs: [MotionVector; 2] }
    pub(super) struct DerivedMvState['a] {
        temporal: Option<&'a TemporalMvView<'a>>, order_hints: Option<OrderHintMvContext<'a>>,
        entries: FixedStack<MotionVector, MAX_DR_STACK_SIZE>, prune_count: usize,
        global_mv: MotionVector, pending: [DerivedSource; PENDING_SOURCES], pending_len: usize,
    }
}

fms_fns! {
    fn push_bounded_unique[T: Eq](entries: &mut FixedStack<T, MAX_DR_STACK_SIZE>, prune_count: &mut usize, candidate: T) => {
        if *prune_count < MAX_DR_PR_NUM {
            for e in entries.iter() { *prune_count += 1; if e == &candidate { return; } }
        }
        if entries.len() < MAX_DR_STACK_SIZE { let _ = entries.try_push(candidate); }
    };
}

impl CompoundScanState {
    pub(super) fn new(global_mvs: [MotionVector; 2]) -> Self {
        Self {
            entries: FixedStack::new(),
            prune_count: 0,
            derived: CompoundDerivedMvState::new(),
            global_mvs,
        }
    }
}

impl CompoundDerivedMvState {
    fms_fns! {
        pub(super) fn new() -> Self => Self {
            entries: FixedStack::new(), singles: FixedStack::new(),
            prune_count: 0, single_prune_count: 0, pending: FixedStack::new(),
        };
        pub(super) fn add_spatial(&mut self, block: &MvBlockContext, candidates: [Option<(i8, MotionVector)>; 2], global_mv: [bool; 2], global_mvs: [MotionVector; 2], temporal: Option<&TemporalMvView<'_>>) => {
            if !self.pending.try_push(CompoundDerivedSource { candidates, global_mv }) {
                self.derive_pending(block, global_mvs, temporal);
                self.derive(block, candidates, global_mv, global_mvs, temporal);
            }
        };
        fn derive_pending(&mut self, block: &MvBlockContext, global_mvs: [MotionVector; 2], temporal: Option<&TemporalMvView<'_>>) => {
            for s in core::mem::take(&mut self.pending).iter() {
                self.derive(block, s.candidates, s.global_mv, global_mvs, temporal);
            }
        };
        fn derive(&mut self, block: &MvBlockContext, candidates: [Option<(i8, MotionVector)>; 2], global_mv: [bool; 2], global_mvs: [MotionVector; 2], temporal: Option<&TemporalMvView<'_>>) => {
            let Some(ref1) = block.ref_frame1 else { return; };
            let targets = [block.ref_frame0, ref1];
            if targets[0] != targets[1] {
                for &(cr, cmv) in candidates.iter().flatten() {
                    if cr >= 0 && cr != TIP_REF_FRAME && let Some(d) = temporal.and_then(|t| t.derive_compound_spatial_mvs(targets, cr, cmv, block.mi_row >> 1, block.mi_col >> 1)) {
                        push_bounded_unique(&mut self.entries, &mut self.prune_count, d);
                    }
                }
            }
            let target = if candidates.iter().flatten().any(|(r, _)| *r == targets[0]) { 0 }
                else if candidates.iter().flatten().any(|(r, _)| *r == targets[1]) { 1 }
                else { return; };
            let Some((list, &(_, sub_mv))) = candidates.iter().enumerate().filter_map(|(l, e)| e.as_ref().map(|e| (l, e))).find(|(_, (r, _))| *r == targets[target]) else { return; };
            let cmv = if global_mv[list] { global_mvs[target] } else { sub_mv };
            if let Some(s) = self.singles.iter().find(|s| s.ref_frame == targets[1 - target]) {
                let mut pair = [s.mv; 2];
                pair[target] = cmv;
                push_bounded_unique(&mut self.entries, &mut self.prune_count, pair);
            }
            push_bounded_unique(&mut self.singles, &mut self.single_prune_count, SingleMvCandidate { ref_frame: targets[target], mv: cmv });
        };
        pub(super) fn fill(&mut self, block: &MvBlockContext, global_mvs: [MotionVector; 2], temporal: Option<&TemporalMvView<'_>>, entries: &mut FixedStack<CompoundMvStackEntry, MAX_REF_MV_STACK_SIZE>, max_count: usize, prune_count: &mut usize) => {
            if entries.len() >= max_count { return; }
            self.derive_pending(block, global_mvs, temporal);
            for &mvs in self.entries.iter() {
                if entries.len() >= max_count { return; }
                insert_compound_mv_stack_entry(entries, prune_count, CompoundMvCandidate { mvs, cwp_weight: CWP_EQUAL }, 0);
            }
        };
    }
}

impl<'a> DerivedMvState<'a> {
    fms_fns! {
        pub(super) fn new(temporal: Option<&'a TemporalMvView<'a>>, order_hints: Option<OrderHintMvContext<'a>>, global_mv: MotionVector) -> Self => Self {
            temporal, order_hints, entries: FixedStack::new(), prune_count: 0, global_mv,
            pending: [DerivedSource { refs: [0; 2], mvs: [MotionVector::ZERO; 2] }; PENDING_SOURCES], pending_len: 0,
        };
        #[inline(always)]
        pub(super) fn add_spatial(&mut self, block: &MvBlockContext, cr: i8, cmv: MotionVector, flags: NeighbourFlags, sub_mvs: impl FnOnce() -> [MotionVector; 2]) => {
            let source = if block.ref_frame0 == TIP_REF_FRAME {
                let Some(ref1) = flags.ref_frame1() else { return; };
                if cr != flags.ref_frame0() || self.temporal.is_none() { return; }
                DerivedSource { refs: [flags.ref_frame0(), ref1], mvs: sub_mvs() }
            } else {
                if self.temporal.is_none() && self.order_hints.is_none() { return; }
                DerivedSource { refs: [cr, 0], mvs: [cmv, MotionVector::ZERO] }
            };
            if self.pending_len == PENDING_SOURCES { self.derive_pending(block); }
            self.pending[self.pending_len] = source;
            self.pending_len += 1;
        };
        fn derive_pending(&mut self, block: &MvBlockContext) => {
            let n = core::mem::take(&mut self.pending_len).min(PENDING_SOURCES);
            for i in 0..n {
                if self.entries.len() == MAX_DR_STACK_SIZE { return; }
                let s = self.pending[i];
                let cand = if block.ref_frame0 == TIP_REF_FRAME {
                    self.temporal.and_then(|t| t.derive_tip_base_mv(s.refs, s.mvs))
                } else {
                    self.temporal.and_then(|t| t.derive_spatial_mv(block.ref_frame0, s.refs[0], s.mvs[0], block.mi_row >> 1, block.mi_col >> 1))
                        .or_else(|| self.order_hints.and_then(|o| o.derive_spatial_mv(block.ref_frame0, s.refs[0], s.mvs[0])))
                };
                if let Some(c) = cand { self.push(c); }
            }
        };
        pub(super) const fn temporal(&self) -> Option<&'a TemporalMvView<'a>> => self.temporal;
        pub(super) const fn global_mv(&self) -> MotionVector => self.global_mv;
        fn push(&mut self, candidate: MotionVector) => { push_bounded_unique(&mut self.entries, &mut self.prune_count, candidate); };
        pub(super) fn fill(&mut self, block: &MvBlockContext, entries: &mut FixedStack<MvStackEntry, MAX_REF_MV_STACK_SIZE>, max_count: usize, prune_count: &mut usize) => {
            if entries.len() >= max_count { return; }
            self.derive_pending(block);
            for &mv in self.entries.iter() {
                if entries.len() >= max_count { return; }
                let mut dup = false;
                if *prune_count < MAX_PR_NUM {
                    for e in entries.iter() { *prune_count += 1; if e.mv == mv { dup = true; break; } }
                }
                if !dup && !entries.try_push(MvStackEntry { mv, weight: 0, offsets: (0, 0) }) { return; }
            }
        };
    }
}

#[cfg(test)]
mod tests {
    use super::super::TemporalMvContext;
    use super::*;

    #[test]
    fn fill_preserves_order_and_honors_the_drl_limit() {
        let first = MotionVector { row: 10, col: 365 };
        let second = MotionVector { row: -6, col: 233 };
        let mut derived = DerivedMvState::new(None, None, MotionVector::ZERO);
        derived.push(first);
        derived.push(second);
        let mut entries = FixedStack::from_entries([
            MvStackEntry {
                mv: MotionVector { row: 17, col: -10 },
                weight: 1,
                offsets: (0, 0),
            },
            MvStackEntry {
                mv: MotionVector { row: 17, col: -8 },
                weight: 1,
                offsets: (0, 0),
            },
            MvStackEntry {
                mv: MotionVector { row: 7, col: 315 },
                weight: 1,
                offsets: (0, 0),
            },
        ]);
        let mut prune_count = MAX_PR_NUM;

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
        derived.fill(&block, &mut entries, 4, &mut prune_count);

        assert_eq!(entries.len(), 4);
        assert_eq!(entries[3].mv, first);
        assert_eq!(entries[3].offsets, (0, 0));
    }

    #[test]
    fn collection_prunes_an_early_duplicate() {
        let candidate = MotionVector { row: 10, col: 365 };
        let mut derived = DerivedMvState::new(None, None, MotionVector::ZERO);

        derived.push(candidate);
        derived.push(candidate);

        assert_eq!(&derived.entries[..], [candidate]);
    }

    #[test]
    fn derived_mv_storage_keeps_the_first_four_candidates() {
        let mut derived = DerivedMvState::new(None, None, MotionVector::ZERO);

        for col in 0..5 {
            derived.push(MotionVector { row: 0, col });
        }

        assert_eq!(derived.entries.len(), MAX_DR_STACK_SIZE);
        for (index, entry) in derived.entries.iter().enumerate() {
            assert_eq!(entry.col, index as i32);
        }
    }

    #[test]
    fn deferred_derivation_matches_eager_past_the_pending_capacity() {
        use super::super::temporal::TipReferencePair;
        use super::super::{BlockPrecisionRecord, NeighbourMvGrid};

        let references = TipReferencePair {
            past_ref: 0,
            future_ref: 1,
            past_offset: -1,
            future_offset: 1,
            ref_offset: 1,
        };
        let mut temporal =
            TemporalMvContext::with_tip_sample(16, 16, references, 0, 0, MotionVector::ZERO)
                .unwrap();
        temporal
            .set_trajectory_sample(0, 0, 0, MotionVector { row: 5, col: -3 })
            .unwrap();
        temporal
            .set_trajectory_sample(1, 0, 0, MotionVector { row: -2, col: 7 })
            .unwrap();
        let mut grid = NeighbourMvGrid::new(16, 16).unwrap();
        grid.record_block(
            0,
            0,
            4,
            4,
            true,
            1,
            None,
            false,
            MotionVector::ZERO,
            false,
            0,
            false,
            BlockPrecisionRecord::default(),
        );
        let cell = grid.get(0, 0).unwrap();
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
        let temporal_view = temporal.view();
        let mut deferred = DerivedMvState::new(Some(&temporal_view), None, MotionVector::ZERO);
        let mut eager = DerivedMvState::new(Some(&temporal_view), None, MotionVector::ZERO);
        let mvs = (0..PENDING_SOURCES as i32 + 3).map(|i| MotionVector {
            row: 1,
            col: (i - 1).max(0),
        });
        for mv in mvs {
            let sub_mvs = [cell.motion.sub_mv, cell.motion.sub_mv1];
            deferred.add_spatial(&block, 1, mv, cell.flags, || sub_mvs);
            eager.add_spatial(&block, 1, mv, cell.flags, || sub_mvs);
            eager.derive_pending(&block);
        }
        deferred.derive_pending(&block);

        assert_eq!(eager.entries.len(), MAX_DR_STACK_SIZE);
        assert_eq!(&deferred.entries[..], &eager.entries[..]);
    }
}
