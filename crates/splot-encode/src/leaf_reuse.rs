// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Reuse of what earlier searches found for a leaf.
//!
//! A partition path that reaches a block again can code the choice of the path before it
//! (`preset.leaf_reuse`). A shape that is searched again after its task has read what no longer
//! stands codes the leaves whose inputs did not change without a search.

use core::ops::Range;
use std::sync::{Arc, Mutex};

use super::shape_search::lock;
use super::{Result, ShapeParts, SharesShapes, TrialCoder};
use crate::encoder_syntax::{EncoderSyntaxError, LeafBlock, PartitionNode, StateId};
use crate::fast_hash::FastMap;
use crate::placed::Placed;
use crate::rd::RdCost;
use crate::rd::partition::PartitionSearch;
use crate::tile_writer::{LeafChoice, TileWriterError};
use crate::tx_choice::{TypeLog, TypeMemo};

/// The position and the size of a leaf.
type BlockKey = (usize, usize, usize);

fn block_key(leaf: &LeafBlock) -> BlockKey {
    (leaf.row4(), leaf.col4(), leaf.block_size())
}

/// The choice of each leaf searched so far.
#[derive(Default)]
pub(crate) struct SearchedLeaves(FastMap<BlockKey, Vec<(LeafBlock, LeafChoice)>>);

impl SearchedLeaves {
    pub(super) fn clear(&mut self) {
        self.0.clear();
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &(LeafBlock, LeafChoice)> {
        self.0.values().flatten()
    }

    pub(super) fn get(&self, leaf: &LeafBlock) -> Option<LeafChoice> {
        let seen = self.0.get(&block_key(leaf))?.iter();
        let mut known = seen.filter(|(block, _)| block.same_block(leaf));
        known.next().map(|&(_, choice)| choice)
    }

    pub(super) fn insert(&mut self, leaf: LeafBlock, choice: LeafChoice) {
        let seen = self.0.entry(block_key(&leaf)).or_default();
        match seen.iter_mut().find(|(block, _)| block.same_block(&leaf)) {
            Some(entry) => entry.1 = choice,
            None => seen.push((leaf, choice)),
        }
    }
}

/// The known `choice` of a block when the level `reuse` of `preset.leaf_reuse` codes it again.
pub(super) fn usable(choice: LeafChoice, reuse: u8) -> Option<LeafChoice> {
    (reuse > 1 || choice.inter.is_some()).then_some(choice)
}

/// The leaves of all searches of one superblock.
#[derive(Default)]
pub(super) struct SharedLeaves {
    /// The choices by block, each with the place of its search.
    searched: Mutex<Placed<BlockKey, (LeafBlock, LeafChoice)>>,
    /// The leaves that tasks coded, by the version of the state before them.
    coded: Mutex<FastMap<u64, Vec<Arc<CodedLeaf>>>>,
}

/// What a leaf codes.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum LeafInput {
    /// What a search finds, with the choice that an earlier path found.
    Search(Option<LeafChoice>),
    /// This choice.
    Choice(LeafChoice),
}

/// A leaf that a task coded, with all that it read.
struct CodedLeaf {
    start: StateId,
    node: PartitionNode,
    input: LeafInput,
    types: Option<TypeLog>,
    result: (RdCost, LeafChoice),
    /// Whether the choice is that of a search, not the known one.
    searched: bool,
    /// The version of the state after the leaf.
    end: u64,
}

impl SharedLeaves {
    pub(super) fn drop_places(&self, range: &Range<u128>) {
        lock(&self.searched).drop_places(range);
    }

    /// The choice of the last search of `leaf` before `place`.
    pub(super) fn choice(&self, leaf: &LeafBlock, place: u128) -> Option<LeafChoice> {
        let leaves = lock(&self.searched);
        let same = |(block, _): &(LeafBlock, _)| block.same_block(leaf);
        let last = leaves.last_before(place, block_key(leaf), same);
        last.map(|&(_, choice)| choice)
    }

    /// Whether a task searched `node` from the state `start`.
    pub(super) fn has(&self, start: StateId, node: PartitionNode) -> bool {
        self.coded(start, |leaf| leaf.node == node).is_some()
    }

    fn coded(&self, start: StateId, same: impl Fn(&CodedLeaf) -> bool) -> Option<Arc<CodedLeaf>> {
        let coded = lock(&self.coded);
        let mut coded = coded.get(&start.0)?.iter().rev();
        let leaf = coded.find(|leaf| leaf.start == start && same(leaf));
        leaf.map(Arc::clone)
    }
}

impl TrialCoder<'_, '_> {
    /// Codes `node` as one leaf: with what a task found for it from the same state, with the
    /// choice of an earlier path when `preset.leaf_reuse` keeps that and it codes here, or with
    /// that of a search.
    pub(super) fn find_leaf(&mut self, node: PartitionNode) -> Result<(RdCost, LeafChoice)> {
        let leaf = self.syntax.leaf(node)?;
        let reuse = self.preset.leaf_reuse.at(self.coder.context);
        let known = self.parts().known_leaf(&leaf);
        let search = |this: &mut Self| this.known_or_searched(node, &leaf, known);
        let (found, searched) = self.code_named(node, LeafInput::Search(known), search)?;
        if searched && reuse > 0 {
            self.parts().keep_leaf(leaf, found.1);
        }
        Ok(found)
    }

    /// Codes `node` with `code`, or as a task did from the same state with the same `input` and
    /// types. The state after it then has the name that the task gave it, so the leaves after it
    /// find theirs. Also returns whether the choice is that of a search.
    pub(super) fn code_named(
        &mut self,
        node: PartitionNode,
        input: LeafInput,
        code: impl FnOnce(&mut Self) -> Result<((RdCost, LeafChoice), bool)>,
    ) -> Result<((RdCost, LeafChoice), bool)> {
        let Some(own) = &self.shape_search else {
            return code(self);
        };
        let (shared, task) = (Arc::clone(&own.shared), own.above.is_some());
        let start = self.syntax.state_id()?;
        let same = |leaf: &CodedLeaf| leaf.node == node && leaf.input == input;
        if let Some(coded) = shared.leaves.coded(start, same)
            && match (&mut self.coder.types, &coded.types) {
                (Some(types), Some(log)) => types.merge(log, true)?,
                _ => true,
            }
        {
            self.code_choice(node, coded.result.1)?;
            self.syntax.name_state(coded.end)?;
            return Ok((coded.result, coded.searched));
        }
        if !task {
            return code(self);
        }
        if let Some(types) = &mut self.coder.types {
            types.start_leaf();
        }
        let coded = code(self);
        let types = self.coder.types.as_mut().and_then(TypeMemo::end_leaf);
        let (result, searched) = coded?;
        let coded = CodedLeaf {
            start,
            node,
            input,
            types,
            result,
            searched,
            end: self.syntax.state_id()?.0,
        };
        let mut leaves = lock(&shared.leaves.coded);
        leaves.entry(start.0).or_default().push(Arc::new(coded));
        Ok((result, searched))
    }

    /// Codes `node` with its `known` choice, or searches it; also returns whether it did.
    fn known_or_searched(
        &mut self,
        node: PartitionNode,
        leaf: &LeafBlock,
        known: Option<LeafChoice>,
    ) -> Result<((RdCost, LeafChoice), bool)> {
        if let Some(choice) = known {
            let start = self.save(node, None)?;
            match self.code_choice(node, choice) {
                Ok(cost) => {
                    #[cfg(test)]
                    super::REUSED_INTRA
                        .set(super::REUSED_INTRA.get() + usize::from(choice.inter.is_none()));
                    return Ok(((cost, choice), false));
                }
                Err(
                    TileWriterError::Unsupported(_)
                    | TileWriterError::Syntax(EncoderSyntaxError::Unsupported(_)),
                ) => {
                    self.restore(&start)?;
                }
                Err(error) => return Err(error),
            }
        }
        let found = self.at_leaf_lambda(leaf, |this| this.search_leaf(node), |(cost, _)| cost)?;
        Ok((found, true))
    }
}

impl ShapeParts<'_, '_> {
    /// The choice of an earlier partition path that `leaf` can code.
    pub(crate) fn known_leaf(&mut self, leaf: &LeafBlock) -> Option<LeafChoice> {
        let reuse = self.reuse;
        if reuse == 0 {
            return None;
        }
        let known = self.leaves.get(leaf).map(|choice| usable(choice, reuse));
        let task = self.search.as_mut().filter(|own| own.above.is_some());
        let Some(own) = task.filter(|_| known.is_none()) else {
            return known.flatten();
        };
        let known = own.shared.leaves.choice(leaf, own.at.order);
        let known = known.and_then(|choice| usable(choice, reuse));
        own.reads.leaves.push((*leaf, own.at.order, known));
        known
    }

    /// Keeps the searched `choice` of `leaf` for [`Self::known_leaf`].
    pub(crate) fn keep_leaf(&mut self, leaf: LeafBlock, choice: LeafChoice) {
        if let Some(own) = self.search {
            let mut leaves = lock(&own.shared.leaves.searched);
            leaves.insert(own.at.order, block_key(&leaf), (leaf, choice));
        }
        self.leaves.insert(leaf, choice);
    }
}
