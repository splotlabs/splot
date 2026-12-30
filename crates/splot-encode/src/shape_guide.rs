// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The search of a superblock that begins while the first search still runs.

use std::sync::{Arc, Mutex, OnceLock};

use super::shape_search::{inside, lock};
use super::shape_tasks::run_search;
use super::{Result, SharesShapes, TrialCoder};
use crate::encoder_syntax::{Partition, PartitionNode};
use crate::fast_md::{FastMdInputs, ShapeCosts, guide_costs};
use crate::rd::RdCost;
use crate::rd::partition::{
    Levels, PartitionMemo, PartitionSearch, candidates, search_guided_with_memo,
};
use crate::tile_writer::PartitionTree;

/// What a first search found, which limits the shapes of the next one. That one can begin while
/// the first still runs and waits at each block until the first has searched it. The shapes that it
/// took or left before the end stand only when the final costs admit the same ones.
pub(crate) struct Guide {
    early: Mutex<Early>,
    end: OnceLock<ShapeCosts>,
}

/// What a [`Guide`] knows before its end.
#[derive(Default)]
struct Early {
    /// The blocks that a search waits for, and the costs when the first search left each.
    blocks: Vec<(PartitionNode, Option<ShapeCosts>)>,
    /// Which shapes a search took or left.
    taken: Vec<(PartitionNode, Partition, bool)>,
}

/// The guide of a search without one before it, which admits every shape.
impl Default for Guide {
    fn default() -> Self {
        Self {
            early: Mutex::default(),
            end: ShapeCosts::default().into(),
        }
    }
}

impl Guide {
    /// The guide of a first search that has not ended.
    fn open() -> Self {
        Self {
            early: Mutex::default(),
            end: OnceLock::new(),
        }
    }

    /// Expects a search of the shape `partition` of `node` with the nodes `children` before the
    /// end.
    pub(super) fn expect(
        &self,
        node: PartitionNode,
        (partition, children): &(Partition, Vec<PartitionNode>),
    ) {
        let mut early = lock(&self.early);
        early.taken.push((node, *partition, true));
        early.blocks = children.iter().map(|&child| (child, None)).collect();
    }

    /// Notes that the first search with the `costs` so far left `node`; returns whether a search
    /// can wait for that.
    pub(super) fn leave(&self, node: PartitionNode, costs: &ShapeCosts) -> bool {
        let mut early = lock(&self.early);
        let block = early.blocks.iter_mut().find(|(block, _)| *block == node);
        let open = block.filter(|(_, costs)| costs.is_none());
        open.map(|(_, known)| *known = Some(costs.clone()))
            .is_some()
    }

    /// Ends the first search with its `costs`; returns whether they tell the same as before.
    fn finish(&self, costs: ShapeCosts) -> bool {
        let early = lock(&self.early);
        let mut taken = early.taken.iter();
        let stands = taken.all(|&(node, shape, admits)| costs.admits(node, shape) == admits);
        let _ = self.end.set(costs);
        stands
    }

    pub(super) fn has_ended(&self) -> bool {
        self.end.get().is_some()
    }

    /// Whether the first search has left the block of `node`.
    pub(super) fn knows(&self, node: PartitionNode) -> bool {
        let known = |(block, costs): &(_, Option<_>)| costs.is_some() && inside(node, *block);
        self.has_ended() || lock(&self.early).blocks.iter().any(known)
    }

    /// [`ShapeCosts::admits`] with what is known.
    pub(super) fn admits(&self, node: PartitionNode, shape: Partition) -> bool {
        if let Some(costs) = self.end.get() {
            return costs.admits(node, shape);
        }
        let mut early = lock(&self.early);
        let mut blocks = early.blocks.iter();
        let block = blocks.find(|(block, _)| inside(node, *block));
        let costs = self
            .end
            .get()
            .or(block.and_then(|(_, costs)| costs.as_ref()));
        let admits = costs.is_none_or(|costs| costs.admits(node, shape));
        early.taken.push((node, shape, admits));
        admits
    }
}

impl TrialCoder<'_, '_> {
    /// Searches the superblock at `root` in the `levels` of a first pass, or after the guide of the
    /// coder searched `guided`. With `shares`, other threads take part and can begin before that
    /// one ends.
    pub(super) fn search_shapes(
        &mut self,
        root: PartitionNode,
        (levels, guided): (Option<&Levels>, Option<&FastMdInputs<'_>>),
        shares: bool,
        memo: &mut PartitionMemo<PartitionNode>,
    ) -> Result<(PartitionTree, RdCost)> {
        let (preset, lambda) = (self.preset, self.lambda);
        let first = guided.zip(self.coder.guide);
        let guide = Arc::new(first.map_or_else(Guide::default, |_| Guide::open()));
        self.guide = Arc::clone(&guide);
        let share = |trial: &mut Self| {
            if !shares {
                return None;
            }
            let limits = (Arc::clone(&guide), None);
            trial.parts().share_search(preset, (lambda, levels), limits)
        };
        let mut helped = share(self);
        if let Some(first) = first {
            if helped.is_some() && self.sdp_roots(root).is_none() {
                let shapes = candidates(self as &dyn SharesShapes<'_>, root, preset, true)?;
                let start = self.save(root, None)?;
                self.parts().begin(root, shapes, &start)?;
            }
            let costs = guide_costs(self.syntax, self.coder, lambda, first, (root, &guide))?;
            if !guide.finish(costs) {
                #[cfg(test)]
                DROPPED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                self.parts().end_tasks();
                helped = share(self);
            }
        }
        let search = search_guided_with_memo(
            self as &mut dyn SharesShapes<'_>,
            root,
            preset,
            lambda,
            levels,
            memo,
        );
        run_search(helped.as_ref(), search)
    }
}

/// How many searches that began early were dropped.
#[cfg(test)]
pub(super) static DROPPED: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
mod tests {
    use splot_core::headers::sequence::BitDepthIdc;

    use super::*;
    use crate::encoder_syntax::IntraTileSyntax;
    use crate::test_support::refs_for;

    /// A search that begins early keeps its result only when the end of the first search admits
    /// the same shapes as its state at each block did.
    #[test]
    fn early_decisions_stand_only_when_the_end_confirms_them() {
        let (seq, core) = crate::rd::tests::headers(64, 64, BitDepthIdc::Eight, 90);
        let syntax = IntraTileSyntax::new(&seq, &core, &refs_for(&seq), 0).unwrap();
        let root = syntax.superblock_root(0, 0);
        let children = syntax.children(root, Partition::Horz).unwrap();
        let split = (Partition::Horz, children);
        let node = split.1[0];
        for (later, stands) in [(100, true), (80, false)] {
            let guide = Guide::open();
            guide.expect(root, &split);
            assert!(!guide.knows(node));
            let mut costs = ShapeCosts::new(10);
            costs.record(node, Partition::None, 100);
            costs.record(node, Partition::Horz, 105);
            assert!(guide.leave(node, &costs) && !guide.leave(node, &costs));
            assert!(guide.knows(node) && !guide.knows(split.1[1]));
            assert!(guide.admits(node, Partition::Horz) && !guide.admits(node, Partition::Vert));
            costs.record(node, Partition::None, later);
            costs.record(root, Partition::Horz, 400);
            assert_eq!(guide.finish(costs), stands);
            assert_eq!(guide.admits(node, Partition::Horz), stands);
            assert!(guide.knows(split.1[1]));
        }
        let guide = Guide::open();
        guide.expect(root, &split);
        let mut costs = ShapeCosts::new(10);
        costs.record(root, Partition::None, 100);
        costs.record(root, Partition::Horz, 200);
        assert!(
            !guide.finish(costs),
            "a first split that the end does not admit"
        );
    }
}
