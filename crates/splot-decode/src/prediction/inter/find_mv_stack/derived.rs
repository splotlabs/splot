// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.12.2 candidates derived from neighbours that name other references than the block.

use super::candidates::SpatialScan;
use super::{FixedStack, MotionVector, OrderHintMvContext, TIP_REF_FRAME};

pub(super) const MAX_DR_STACK_SIZE: usize = 4;
const MAX_DR_PR_NUM: usize = 2;

#[derive(Clone, Copy, Default, Eq, PartialEq)]
struct SingleMvCandidate {
    ref_frame: i8,
    mv: MotionVector,
}

struct DerivedStack<T> {
    entries: FixedStack<T, MAX_DR_STACK_SIZE>,
    prune_count: usize,
}

impl<T: Copy + Default + Eq> DerivedStack<T> {
    fn new() -> Self {
        Self {
            entries: FixedStack::new(),
            prune_count: 0,
        }
    }

    fn push(&mut self, candidate: T) {
        if self.prune_count < MAX_DR_PR_NUM {
            for entry in self.entries.iter() {
                self.prune_count += 1;
                if *entry == candidate {
                    return;
                }
            }
        }
        self.entries.try_push(candidate);
    }
}

/// Derived candidates of a single-reference block.
pub(super) fn derived_singles(
    scan: &SpatialScan<'_>,
    order_hints: OrderHintMvContext<'_>,
) -> FixedStack<[MotionVector; 1], MAX_DR_STACK_SIZE> {
    let (block, temporal) = (scan.block, scan.temporal);
    let ref_frame0 = block.ref_frame0;
    if ref_frame0 == TIP_REF_FRAME {
        return tip_base_mvs(scan);
    }
    let (mut derived, at8) = (DerivedStack::new(), (block.mi_row >> 1, block.mi_col >> 1));
    let own = temporal.and_then(|t| t.trajectories([ref_frame0], at8));
    let derive =
        |derived: &mut DerivedStack<[MotionVector; 1]>, ref_frame: i8, mv: MotionVector| {
            if derived.entries.len() < MAX_DR_STACK_SIZE
                && let Some(mvs) = own
                    .and_then(|own| temporal?.follow_trajectories(own, ref_frame, mv, at8))
                    .or_else(|| Some([order_hints.derive_spatial_mv(ref_frame0, ref_frame, mv)?]))
            {
                derived.push(mvs);
            }
        };
    for (index, leaf, at) in scan.found() {
        if derived.entries.len() == MAX_DR_STACK_SIZE {
            break;
        }
        let refs = [Some(leaf.flags.ref_frame0()), leaf.flags.ref_frame1()];
        if refs == [Some(TIP_REF_FRAME), None] {
            let tip_refs = temporal.and_then(|t| t.tip_references());
            if let (Some(tip), Some(mvs)) = (tip_refs, scan.tip_mvs(index)) {
                for (ref_frame, mv) in [tip.past_ref, tip.future_ref].into_iter().zip(mvs) {
                    if ref_frame != ref_frame0 {
                        derive(&mut derived, ref_frame, mv);
                    }
                }
            }
        }
        for (list, ref_frame) in refs.into_iter().flatten().enumerate() {
            if ref_frame >= 0 && ref_frame != TIP_REF_FRAME && ref_frame != ref_frame0 {
                derive(&mut derived, ref_frame, scan.grid.sub_mv(leaf, list, at));
            }
        }
    }
    derived.entries
}

/// Base motion vectors a TIP block derives from neighbours that predict from both references of its TIP pair.
fn tip_base_mvs(scan: &SpatialScan<'_>) -> FixedStack<[MotionVector; 1], MAX_DR_STACK_SIZE> {
    let mut derived = DerivedStack::new();
    for (_, leaf, at) in scan.found() {
        if derived.entries.len() == MAX_DR_STACK_SIZE {
            break;
        }
        let refs = [leaf.flags.list_ref_frame(0), leaf.flags.list_ref_frame(1)];
        let mvs = scan.grid.sub_mvs(leaf, at);
        if let Some(mv) = scan.temporal.and_then(|t| t.derive_tip_base_mv(refs, mvs)) {
            derived.push([mv]);
        }
    }
    derived.entries
}

/// Derived candidates of a compound block.
pub(super) fn derived_pairs(
    scan: &SpatialScan<'_>,
    global_mvs: &[MotionVector; 2],
) -> FixedStack<[MotionVector; 2], MAX_DR_STACK_SIZE> {
    let (grid, block) = (scan.grid, scan.block);
    let (mut derived, mut singles) = (DerivedStack::new(), DerivedStack::new());
    let Some(ref_frame1) = block.ref_frame1 else {
        return derived.entries;
    };
    let targets = [block.ref_frame0, ref_frame1];
    let at8 = (block.mi_row >> 1, block.mi_col >> 1);
    let own = scan
        .temporal
        .filter(|_| targets[0] != targets[1])
        .and_then(|t| Some((t, t.trajectories(targets, at8)?)));
    for (_, leaf, at) in scan.found() {
        if derived.entries.len() == MAX_DR_STACK_SIZE {
            break;
        }
        let flags = leaf.flags;
        let refs = [Some(flags.ref_frame0()), flags.ref_frame1()];
        if !flags.is_inter() || refs[0] == Some(TIP_REF_FRAME) || refs == targets.map(Some) {
            continue;
        }
        let sub_mvs = grid.sub_mvs(leaf, at);
        if let Some((temporal, own)) = own {
            for (ref_frame, mv) in refs.into_iter().flatten().zip(sub_mvs) {
                if ref_frame >= 0
                    && ref_frame != TIP_REF_FRAME
                    && let Some(mvs) = temporal.follow_trajectories(own, ref_frame, mv, at8)
                {
                    derived.push(mvs);
                }
            }
        }
        let Some((target, list)) = [0, 1].into_iter().find_map(|target| {
            let list = refs
                .iter()
                .position(|&ref_frame| ref_frame == Some(targets[target]))?;
            Some((target, list))
        }) else {
            continue;
        };
        let mv = if leaf.is_global_mv(list) {
            global_mvs[target]
        } else {
            sub_mvs[list]
        };
        let other = |single: &&SingleMvCandidate| single.ref_frame == targets[1 - target];
        if let Some(single) = singles.entries.iter().find(other) {
            let mut mvs = [single.mv; 2];
            mvs[target] = mv;
            derived.push(mvs);
        }
        let ref_frame = targets[target];
        singles.push(SingleMvCandidate { ref_frame, mv });
    }
    derived.entries
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derived_stack_prunes_an_early_duplicate_and_keeps_the_first_four() {
        let mut derived = DerivedStack::new();
        for col in [0, 0, 1, 2, 3, 4] {
            derived.push(MotionVector { row: 0, col });
        }
        let cols: Vec<_> = derived.entries.iter().map(|mv| mv.col).collect();
        assert_eq!(cols, [0, 1, 2, 3]);
    }
}
