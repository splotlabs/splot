// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Recursive rate-distortion partition search, independent of leaf coding.

use core::future::poll_fn;
use core::hash::Hash;
use core::task::{Context, Poll, Waker};

use std::sync::Arc;

use super::{Bits, Lambda, RdCost};
use crate::encoder_syntax::Samples;
use crate::fast_hash::FastMap;
use crate::fast_md::FastSplitMask;
use crate::hme::FrameMotion;
use crate::intrabc::BvSearch;
use crate::mode_decision::{Bound, Fork};
use crate::preset::{PresetContext, PresetParams};
use crate::tile_writer::{LeafChoice, Partition, PartitionTree, TileWriterError};
use crate::trace::{PartitionOutcome, PartitionPruning};

/// Scales syntax/leaf `rate` by `pct` percent (`100` leaves `rate` unchanged).
#[inline]
fn scale_chroma_rate(rate: Bits, pct: u16) -> Bits {
    if pct == 100 || rate == Bits::IMPOSSIBLE {
        rate
    } else {
        Bits(((u128::from(rate.0) * u128::from(pct) + 50) / 100) as u64)
    }
}

/// The luma child nodes and the chroma node of an `INTRA_REGION`.
pub(crate) type RegionNodes<N> = (Vec<N>, N);

/// The cost and decision of a leaf, with its end state when the leaf search
/// has saved it; the live state is then another one.
pub(crate) type SearchedLeaf<S> = (RdCost, LeafChoice, Option<S>);

/// What the partition search needs from a coder. Trials code into live state:
/// [`Self::evaluate_leaf`] leaves its leaf coded, and the search rolls back
/// through [`Self::save`] and [`Self::restore`].
pub(crate) trait PartitionSearch {
    /// One `decode_partition` call.
    type Node: Copy + Eq + Hash;
    /// A saved coder state.
    type Saved;
    /// The coder's error.
    type Error: From<TileWriterError>;

    /// Whether `node` starts inside the frame; nodes outside code nothing.
    fn in_frame(&self, node: Self::Node) -> bool;
    /// The luma and chroma roots that code `node` in turn when it is an SDP node.
    fn sdp_roots(&self, node: Self::Node) -> Option<(Self::Node, Self::Node)>;
    /// Limits the chroma tree to merges of the coded luma `tree` at `root`;
    /// `None` lifts the limit.
    fn follow_luma(
        &mut self,
        luma: Option<(Self::Node, &PartitionTree)>,
    ) -> Result<(), Self::Error>;
    /// The partitions `node` can code, each with its children: the implied one
    /// alone when the position implies one, else the allowed set.
    fn partitions(&self, node: Self::Node) -> Result<Candidates<Self::Node>, Self::Error>;
    /// The child nodes of a non-`NONE` partition, in syntax order.
    fn children(
        &self,
        node: Self::Node,
        partition: Partition,
    ) -> Result<Vec<Self::Node>, Self::Error>;
    /// Luma `(log2 width, log2 height)` of `node`.
    fn block_log2(&self, node: Self::Node) -> Result<(u32, u32), Self::Error>;
    /// The luma `(left, top)` sample of `node`.
    fn origin(&self, node: Self::Node) -> (usize, usize);
    /// Codes `node` as a leaf into the live state; returns its cost and decision.
    fn evaluate_leaf(&mut self, node: Self::Node) -> Result<(RdCost, LeafChoice), Self::Error>;
    /// [`Self::evaluate_leaf`] of a node with the live save `start`.
    fn evaluate_leaf_from(
        &mut self,
        node: Self::Node,
        _start: Option<&Self::Saved>,
    ) -> Result<SearchedLeaf<Self::Saved>, Self::Error> {
        let (cost, choice) = self.evaluate_leaf(node)?;
        Ok((cost, choice, None))
    }
    /// Codes `node` as a leaf with `choice` into the live state; returns its cost.
    fn code_leaf(&mut self, node: Self::Node, choice: LeafChoice) -> Result<RdCost, Self::Error>;
    /// [`Self::code_leaf`] as a trial of a choice made for another block;
    /// `None` when `node` cannot code it.
    fn try_code_leaf(
        &mut self,
        node: Self::Node,
        choice: LeafChoice,
    ) -> Result<Option<RdCost>, Self::Error>;
    /// Whether the leaf coded last codes a nonzero coefficient in any plane.
    fn leaf_coded(&self) -> bool {
        true
    }
    /// Whether a memoized `tree` can be coded in any order of the blocks before it.
    fn replays(&self, _tree: &PartitionTree) -> bool {
        true
    }
    /// Whether the search tries `partition` at `node`; a node with no such
    /// partition tries all of them.
    fn admits(&self, _node: Self::Node, _partition: Partition) -> bool {
        true
    }
    /// Whether `node` is a `CHROMA_PART` node under SDP.
    fn is_chroma_node(&self, _node: Self::Node) -> bool {
        false
    }
    /// Percentage scaling `CHROMA_PART` rates into chroma lambda units (`100` = unscaled).
    fn chroma_rate_pct(&self) -> u16 {
        100
    }
    /// Source samples for open-loop chroma variance and 1D projection pre-scoring.
    fn samples(&self) -> Option<&Samples> {
        None
    }
    /// Source-based pre-check before trying an extended 3-way or 4-way shape.
    fn allows_ext_shape(
        &self,
        _node: Self::Node,
        _partition: Partition,
    ) -> Result<bool, Self::Error> {
        Ok(true)
    }
    /// Extra rescue check for `extended_sdp == 1` beyond `all_intra` (e.g.
    /// mixed-chroma forced-inter leaves above an intra-rescue floor).
    fn region_rescue_candidate(
        &self,
        _node: Self::Node,
        _partition: Partition,
        _split: Option<(&PartitionTree, RdCost)>,
        _lambda: Lambda,
    ) -> bool {
        false
    }
    /// Whether `NONE` breakout (`breakout_area` / `cheap`) is permitted at `node`.
    fn allows_none_breakout(&self, _node: Self::Node) -> bool {
        true
    }
    /// The cost that stops a shape after another one of cost `best`.
    fn slack(&self, best: u128) -> u128 {
        best
    }
    /// The binary split of a screen node that its row or column variance clearly favors.
    fn preferred_nsq(&self, _node: Self::Node) -> Result<Option<Partition>, Self::Error> {
        Ok(None)
    }
    /// The rate of the partition symbols that select `partition` at `node`.
    fn partition_rate(
        &mut self,
        node: Self::Node,
        partition: Partition,
    ) -> Result<Bits, Self::Error>;
    /// The rate of the `region_type` that `node` codes after `partition`,
    /// `INTRA_REGION` when `intra`; `None` when it codes none.
    fn region_rate(
        &mut self,
        _node: Self::Node,
        _partition: Partition,
        _intra: bool,
    ) -> Result<Option<Bits>, Self::Error> {
        Ok(None)
    }
    /// The luma child nodes and the chroma node of an `INTRA_REGION` at
    /// `node` coded with `partition`.
    fn region_children(
        &self,
        _node: Self::Node,
        _partition: Partition,
    ) -> Result<RegionNodes<Self::Node>, Self::Error> {
        Err(TileWriterError::Shape("no extended SDP region").into())
    }
    /// Saves the state that coding `node` can change; with `start`, a live
    /// save of the same node, the state a trial reached from it.
    fn save(
        &mut self,
        node: Self::Node,
        start: Option<&Self::Saved>,
    ) -> Result<Self::Saved, Self::Error>;
    /// Restores a state saved for the same node.
    fn restore(&mut self, saved: &Self::Saved) -> Result<(), Self::Error>;
    /// The frame context of the preset's [`crate::preset::Levels`] fields.
    fn context(&self) -> PresetContext {
        PresetContext::default()
    }
    /// Records for the decision trace that the search of `node` considered
    /// `partition`, with its cost when it has one; returns the record.
    fn trace_partition(
        &mut self,
        _node: Self::Node,
        _partition: Partition,
        _cost: Option<RdCost>,
        _outcome: PartitionOutcome,
    ) -> Option<usize> {
        None
    }
    /// Marks the record `trial` as the shape the search of its node returned.
    fn trace_selected(&mut self, _trial: usize) {}
    /// Whether [`Self::trace_partition`] records anything.
    fn traces(&self) -> bool {
        false
    }
}

/// How a search shares its shapes with other threads; without these methods it runs alone.
pub(crate) trait ShapeHooks: PartitionSearch {
    /// Lets other threads search the shapes `candidates` of `node` after the first. All start from
    /// the live save `start`; `limits` are the extended mode and the budget of the node.
    fn fork(
        &mut self,
        _node: Self::Node,
        _candidates: &Candidates<Self::Node>,
        _start: &Self::Saved,
        _limits: (bool, Option<u128>),
    ) -> Result<Option<Arc<Fork>>, Self::Error> {
        Ok(None)
    }
    /// What another thread found for a shape of a fork under `bound`, with its nodes in `memo`
    /// and its end state; `None` when the caller has to search it. Leaves the coder in the state
    /// `start`.
    fn join(
        &mut self,
        _shape: AtShape<'_>,
        _start: &Self::Saved,
        _bound: Option<u128>,
        _memo: &mut Memo<Self::Node>,
    ) -> Poll<Result<Joined<Self::Saved>, Self::Error>> {
        Poll::Ready(Ok(None))
    }
    /// Notes that a shape of a fork costs `cost`, or has no tree under its bound.
    fn end_shape(&mut self, _shape: AtShape<'_>, _cost: Option<u128>) {}
    /// Stops the threads that still search shapes of a fork.
    fn close(&mut self, _fork: &Fork) {}
    /// Whether other threads take part in the search.
    fn shared(&mut self) -> bool {
        false
    }
    /// Enters the child `child` of a shape that costs `spent` without it and the children after it.
    fn enter(&mut self, _shape: usize, _child: usize, _spent: u128) {}
    /// Goes back to the node above.
    fn leave(&mut self) {}
    /// Suspends the search before `node` when another one needs this thread, or until the first
    /// search has left the node.
    fn pause(&mut self, _node: Self::Node) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }
    /// Whether a fork of the superblock waits for this search, with all shapes that its first node
    /// has. [`Self::fork`] then goes on with it, and at least its first split is admitted.
    fn begun(&mut self) -> bool {
        false
    }
    /// What another thread found at the last visit of `node`, when that visit ends.
    fn earlier(
        &mut self,
        _node: Self::Node,
        _extended: bool,
    ) -> Poll<Result<Option<Arc<Seen>>, Self::Error>> {
        Poll::Ready(Ok(None))
    }
    /// Gives the other threads what this visit of `node` found.
    fn share(&mut self, _node: Self::Node, _extended: bool, _seen: &Arc<Seen>) {}
    /// Whether a cost of `spent` in the node is under the costs that other threads found so far.
    fn affords(&mut self, _spent: u128) -> bool {
        true
    }
    /// The budget of a node under which this search found no tree, from its own part `budget`,
    /// when the other threads tell whether the node has one.
    fn bound(&mut self, budget: Option<u128>) -> Poll<Result<Option<Bound>, Self::Error>> {
        Poll::Ready(Ok(budget.map(Bound::new)))
    }
    /// Whether the budget of a node, with the own part `budget`, is over `bound`, when the other
    /// threads tell.
    fn exceeds(&mut self, budget: Option<u128>, bound: &Bound) -> Poll<Result<bool, Self::Error>> {
        Poll::Ready(Ok(bound.is_under(budget)))
    }
}

/// A shape by its fork and its number there.
pub(crate) type AtShape<'a> = (&'a Arc<Fork>, usize);

/// What a shape has from another thread: its tree with the cost, and the end state.
pub(crate) type Joined<Saved> = Option<(Found, Option<Saved>)>;

/// Runs `search`, which no other thread helps, to its end.
pub(crate) fn alone<T>(search: impl Future<Output = T>) -> T {
    let mut search = core::pin::pin!(search);
    loop {
        if let Poll::Ready(found) = search
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            return found;
        }
    }
}

/// Finds the partition tree of `node` with the lowest `J = D + lambda * R` and
/// leaves the coder in the state of that tree.
///
/// A leaf is tried only up to `max_block_log2` per side, a split only when every
/// child keeps both sides at least `min_block_log2`; when the limits leave no
/// candidate, every codable partition is tried. `NONE` is tried first and
/// `SPLIT` second, then the binary shape that halves the longer side; with
/// `partition_early_exit`, the search stops once a split is coded and the
/// unsplit cost does not exceed the best split cost, so a wide block decides
/// the exit on `VERT`. A
/// tolerance that also stops when the split wins by a margin compounds over the
/// levels of the tree: 10% cost 20 points of BD-rate on CIF content.
///
/// An SDP node searches its luma tree on luma alone, then its chroma tree
/// over the coded luma, where each node tries `NONE` and the luma partition
/// at the same node only: the chroma tree merges luma leaves and never splits
/// deeper.
///
/// Partition paths reach many nodes more than once. A node keeps the tree its
/// first search chose, and a later visit codes that tree again in the new
/// context instead of searching it again.
///
/// Under `fast_partition` level 2 without screen tools, the binary shapes come
/// from the coded quadrants: each half of `HORZ` codes its two quadrants
/// first and `NONE` last, then `VERT` codes each half as one leaf, unless the
/// square's `NONE` costs less. Such a leaf tries the choices of the quadrants
/// it covers and searches only when it can code neither. With the cuts of a first
/// pass, level 3 does the same for one of the two shapes: the cut of the square,
/// or else `HORZ`.
///
/// With the preset's `none_breakout` level, a node whose `NONE` leaf codes
/// no coefficient and whose log2 area is at most `breakout_area`, or whose
/// `NONE` distortion and rate per sample are under the level's thresholds
/// ([`cheap`]), tries no other shape.
///
/// Each shape after the first searches under a budget, the lower of the best
/// cost so far and the node's own budget: its children search under what the
/// budget leaves, and the shape stops once its cost reaches the budget. A node
/// with no tree under its budget reports none and keeps the budget as a
/// bound: a later visit under a budget not above it reports none at once, a
/// later visit under a larger budget searches again and codes the `NONE`
/// choice found before. The shape whose cost decides the early exit searches
/// under the best cost alone, and three-way shapes without a budget, as the
/// exit and the four-way gate read their exact costs.
///
/// A three-way shape is tried only when the `NONE` cost is within the
/// preset's margin of the best cost so far, an uneven four-way shape only
/// when the three-way shape of its axis is; the early exit skips the other
/// remaining partitions but leaves extended shapes to these margins. The children of an extended shape
/// search without extended shapes, and a node keeps one tree per mode.
///
/// # Errors
/// Returns the coder's errors.
#[cfg(test)]
pub(crate) fn search_partition<S: ShapeHooks + ?Sized>(
    coder: &mut S,
    node: S::Node,
    preset: &PresetParams,
    lambda: Lambda,
) -> Result<(PartitionTree, RdCost), S::Error> {
    search_guided(coder, node, preset, lambda, None)
}

/// [`search_partition`] limited to the partitions `levels` allows, when
/// given.
///
/// # Errors
/// Returns the coder's errors.
#[cfg(test)]
pub(crate) fn search_guided<S: ShapeHooks + ?Sized>(
    coder: &mut S,
    node: S::Node,
    preset: &PresetParams,
    lambda: Lambda,
    levels: Option<&Levels>,
) -> Result<(PartitionTree, RdCost), S::Error> {
    let mut memo = PartitionMemo::default();
    alone(search_guided_with_memo(
        coder, node, preset, lambda, levels, &mut memo,
    ))
}

/// [`search_guided`] reusing `memo` across superblocks (cleared before search).
///
/// # Errors
/// Returns the coder's errors.
pub(crate) async fn search_guided_with_memo<S: ShapeHooks + ?Sized>(
    coder: &mut S,
    node: S::Node,
    preset: &PresetParams,
    lambda: Lambda,
    levels: Option<&Levels>,
    memo: &mut PartitionMemo<S::Node>,
) -> Result<(PartitionTree, RdCost), S::Error> {
    memo.clear();
    let found = search(
        coder,
        node,
        preset,
        lambda,
        (&mut memo.0, levels, None),
        (true, None, false),
        None,
    )
    .await?;
    Ok(found.unwrap_or((PartitionTree::Leaf(LeafChoice::DC), RdCost::default())))
}

/// Searches `node` once per budget of `budgets` over one memo; `None` for a
/// visit that found no tree under its budget.
///
/// # Errors
/// Returns the coder's errors.
#[cfg(test)]
pub(crate) fn search_visits<S: ShapeHooks + ?Sized>(
    coder: &mut S,
    node: S::Node,
    preset: &PresetParams,
    lambda: Lambda,
    budgets: &[Option<u128>],
) -> Result<Vec<Option<RdCost>>, S::Error> {
    let mut memo = Memo::default();
    let mut out = Vec::with_capacity(budgets.len());
    for &budget in budgets {
        let found = alone(search(
            coder,
            node,
            preset,
            lambda,
            (&mut memo, None, None),
            (true, budget, true),
            None,
        ))?;
        out.push(found.map(|(_, cost)| cost));
    }
    Ok(out)
}

/// The partition levels of a first pass (PD0) over a superblock: each 8x8
/// luma cell holds twice the log2 side of the square that covers it, or one less
/// in a half of that square that stays whole. A guided search tries a block of
/// `log2 width + log2 height` level `l` only when `l` is within `window` of the
/// levels of its cells, and splits it only while a deeper block can be.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Levels {
    /// The luma sample of cell 0.
    pub(crate) origin: (usize, usize),
    /// Cells per row.
    pub(crate) stride: usize,
    /// One level per cell, row-major.
    pub(crate) cells: Vec<u8>,
    /// Optional per-cell minimum level floor, from open-loop uniformity or from
    /// the flat squares of a mask (`0` = none).
    pub(crate) floors: Vec<u8>,
    /// The binary partition levels tried around the cell levels.
    pub(crate) window: u8,
    /// The squares that a first pass with transforms cuts in two.
    pub(crate) cuts: Option<FastSplitMask>,
}

impl Levels {
    /// Allocates empty level and optional depth-floor grids for `(left, top, side)`.
    fn new((left, top, side): (usize, usize, usize), window: u8, has_floor: bool) -> Self {
        let stride = side / 8;
        Self {
            origin: (left, top),
            stride,
            cells: vec![0; stride * stride],
            floors: if has_floor {
                vec![0; stride * stride]
            } else {
                Vec::new()
            },
            window,
            cuts: None,
        }
    }

    /// The levels of the leaves of `mask`; a flat square is a floor with `floor`.
    pub(crate) fn of_mask(
        mask: &FastSplitMask,
        rect: (usize, usize, usize),
        window: u8,
        floor: bool,
    ) -> Self {
        let mut levels = Self::new(rect, window, floor);
        levels.fill_mask(mask, rect);
        levels.cuts = Some(*mask);
        levels
    }

    /// Whether the search at the level `fast_part` of `fast_partition` merges coded
    /// quadrants into halves.
    fn merges(&self, fast_part: u8) -> bool {
        fast_part == 2 || fast_part == 3 && self.cuts.is_some()
    }

    /// Writes the leaves of `mask` in the square `(x, y, s)`.
    fn fill_mask(&mut self, mask: &FastSplitMask, (x, y, s): (usize, usize, usize)) {
        let level = 2 * s.ilog2() as u8;
        if mask.split((x, y, s)).is_none() {
            let floored = !self.floors.is_empty() && mask.is_flat((x, y, s));
            return self.fill_square((x, y, s), level, floored);
        }
        let (half, log2) = (s / 2, s.ilog2());
        for (dx, dy) in [(0, 0), (half, 0), (0, half), (half, half)] {
            let quadrant = (x + dx, y + dy, half);
            if mask.keeps_half((x, y + dy), (log2, log2 - 1))
                || mask.keeps_half((x + dx, y), (log2 - 1, log2))
            {
                self.fill_square(quadrant, level - 1, false);
            } else {
                self.fill_mask(mask, quadrant);
            }
        }
    }

    /// Writes `level` into the 8x8 cells of the square `(x, y, s)`, and into
    /// their floors when `floored`.
    fn fill_square(&mut self, (x, y, s): (usize, usize, usize), level: u8, floored: bool) {
        for row in (y - self.origin.1) / 8..(y - self.origin.1 + s) / 8 {
            for col in (x - self.origin.0) / 8..(x - self.origin.0 + s) / 8 {
                let idx = row * self.stride + col;
                self.cells[idx] = level;
                if floored {
                    self.floors[idx] = level;
                }
            }
        }
        #[cfg(test)]
        if floored {
            DEPTH_FLOORS.set(DEPTH_FLOORS.get() + 1);
        }
    }

    /// Cell column and row ranges covered by a block at `(x, y)` of log2 size
    /// `(w, h)`; `None` when the block starts before the grid origin.
    fn cell_range(
        &self,
        (x, y): (usize, usize),
        (w, h): (u32, u32),
    ) -> Option<(core::ops::Range<usize>, core::ops::Range<usize>)> {
        let left = x.checked_sub(self.origin.0)?;
        let top = y.checked_sub(self.origin.1)?;
        let rows = self.cells.len() / self.stride.max(1);
        Some((
            (left >> 3)..((left + (1 << w)).div_ceil(8)).min(self.stride),
            (top >> 3)..((top + (1 << h)).div_ceil(8)).min(rows),
        ))
    }

    /// Minimum and maximum cell levels covered by a block at `origin` of log2 size `size`.
    pub(crate) fn cell_bounds(&self, origin: (usize, usize), size: (u32, u32)) -> Option<(u8, u8)> {
        let (cols, rows) = self.cell_range(origin, size)?;
        let mut range: Option<(u8, u8)> = None;
        for row in rows {
            for col in cols.clone() {
                let level = self.cells[row * self.stride + col];
                range =
                    Some(range.map_or((level, level), |(lo, hi)| (lo.min(level), hi.max(level))));
            }
        }
        range
    }

    /// Whether a block at `origin` of luma log2 size `(w, h)` may code
    /// `NONE` (`children` is `None`), or a split whose largest child has
    /// level `children`; a block over no cell may code any.
    fn allows(&self, origin: (usize, usize), (w, h): (u32, u32), children: Option<u8>) -> bool {
        let Some((lo, hi)) = self.cell_bounds(origin, (w, h)) else {
            return true;
        };
        let level = (w + h) as u8;
        match children {
            None => {
                level <= hi.saturating_add(self.window) && level.saturating_add(self.window) >= lo
            }
            Some(child) => child.saturating_add(self.window) >= lo,
        }
    }

    /// Whether a child block at `origin` of luma log2 size `(w, h)` stays at
    /// or above the open-loop depth floor of every 8x8 cell it covers.
    pub(crate) fn allows_floor(&self, origin: (usize, usize), (w, h): (u32, u32)) -> bool {
        if self.floors.len() != self.cells.len() {
            return true;
        }
        let Some((cols, rows)) = self.cell_range(origin, (w, h)) else {
            return true;
        };
        let min_side_level = (w.min(h) * 2) as u8;
        for row in rows {
            for col in cols.clone() {
                if min_side_level < self.floors[row * self.stride + col] {
                    return false;
                }
            }
        }
        true
    }

    /// Whether a `128x128` / `256x256` node is homogeneous enough in `levels`
    /// (`cell_bounds` and `floors`) to permit early `NONE` breakout.
    pub(crate) fn allows_breakout(&self, origin: (usize, usize), (w, h): (u32, u32)) -> bool {
        if w.max(h) < 7 {
            return true;
        }
        let level = (w + h) as u8;
        if self
            .cell_bounds(origin, (w, h))
            .is_some_and(|(lo, _)| lo < level)
        {
            return false;
        }
        self.floors.len() != self.cells.len()
            || self.cell_range(origin, (w, h)).is_none_or(|(cols, rows)| {
                rows.into_iter().all(|row| {
                    cols.clone()
                        .all(|col| self.floors[row * self.stride + col] >= level)
                })
            })
    }
}

#[cfg(test)]
thread_local! {
    /// Nodes on this thread that the `NONE` breakout ended.
    pub(crate) static BREAKOUTS: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
    /// Memoized trees on this thread that a later visit could not code.
    pub(crate) static REFUSED_REPLAYS: core::cell::Cell<usize> =
        const { core::cell::Cell::new(0) };
    /// `INTRA_REGION` trials on this thread that beat their shared tree.
    pub(crate) static REGIONS: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
    /// Squares on this thread clamped by the open-loop adaptive depth floor.
    pub(crate) static DEPTH_FLOORS: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
}

/// What a searched node found: its tree, or a budget it found no tree under
/// and the choice of its `NONE` leaf when it tried one.
#[derive(PartialEq)]
pub(crate) enum Seen {
    Tree(PartitionTree),
    Bound(Bound, Option<LeafChoice>),
}

/// What the last visit of each node found, by node and extended-shape mode. A chroma
/// tree has its own: its luma tree limits it, so no other visit reuses it.
pub(crate) type Memo<N> = FastMap<(N, bool), Arc<Seen>>;
type Guide<'a, N> = (
    &'a mut Memo<N>,
    Option<&'a Levels>,
    Option<(&'a PartitionTree, (usize, usize))>,
);

/// Reusable memo table for [`search_guided_with_memo`].
pub(crate) struct PartitionMemo<N>(Memo<N>);

impl<N> Default for PartitionMemo<N> {
    fn default() -> Self {
        Self(FastMap::default())
    }
}

impl<N> PartitionMemo<N> {
    pub(crate) fn clear(&mut self) {
        self.0.clear();
    }
}

/// The choices that a merged leaf tries, one for each part it covers.
type Merge = [Option<LeafChoice>; 2];

/// The tree of a search and its cost; `None` when no tree costs less than
/// the search's budget.
pub(crate) type Found = Option<(PartitionTree, RdCost)>;

/// The first child of an `INTRA_REGION` among the children of its shape, and the chroma tree of a
/// node with two trees.
pub(crate) const REGION_CHILD: usize = 8;
pub(crate) const CHROMA_TREE: usize = 15;

/// Whether `spent` in the node is under `bound` and under the costs that other threads found.
fn affords<S: ShapeHooks + ?Sized>(coder: &mut S, bound: Option<u128>, spent: u128) -> bool {
    bound.is_none_or(|bound| spent < bound) && coder.affords(spent)
}

/// The lower of two optional bounds; `None` is no bound.
pub(crate) fn lower(a: Option<u128>, b: Option<u128>) -> Option<u128> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// Looks up the luma partition chosen at `target` inside `tree` (rooted at `cur`).
fn luma_partition_at(
    tree: &PartitionTree,
    cur: (usize, usize, usize, usize),
    target: (usize, usize, usize, usize),
) -> Option<Partition> {
    if cur == target {
        return Some(tree.root_partition().unwrap_or(Partition::None));
    }
    let PartitionTree::Split { kind, children } = tree else {
        return None;
    };
    let (x, y, w, h) = cur;
    let contains = |(cx, cy, cw, ch): (usize, usize, usize, usize)| {
        target.0 >= cx
            && target.1 >= cy
            && target.0 + target.2 <= cx + cw
            && target.1 + target.3 <= cy + ch
    };
    let subs: &[(usize, usize, usize, usize)] = match kind {
        Partition::Split => &[
            (x, y, w / 2, h / 2),
            (x + w / 2, y, w / 2, h / 2),
            (x, y + h / 2, w / 2, h / 2),
            (x + w / 2, y + h / 2, w / 2, h / 2),
        ],
        Partition::Horz => &[(x, y, w, h / 2), (x, y + h / 2, w, h / 2)],
        Partition::Vert => &[(x, y, w / 2, h), (x + w / 2, y, w / 2, h)],
        Partition::Horz3 => &[
            (x, y, w, h / 4),
            (x, y + h / 4, w, h / 2),
            (x, y + 3 * h / 4, w, h / 4),
        ],
        Partition::Vert3 => &[
            (x, y, w / 4, h),
            (x + w / 4, y, w / 2, h),
            (x + 3 * w / 4, y, w / 4, h),
        ],
        Partition::Horz4A => &[
            (x, y, w, h / 8),
            (x, y + h / 8, w, h / 4),
            (x, y + 3 * h / 8, w, h / 2),
            (x, y + 7 * h / 8, w, h / 8),
        ],
        Partition::Horz4B => &[
            (x, y, w, h / 8),
            (x, y + h / 8, w, h / 2),
            (x, y + 5 * h / 8, w, h / 4),
            (x, y + 7 * h / 8, w, h / 8),
        ],
        Partition::Vert4A => &[
            (x, y, w / 8, h),
            (x + w / 8, y, w / 4, h),
            (x + 3 * w / 8, y, w / 2, h),
            (x + 7 * w / 8, y, w / 8, h),
        ],
        Partition::Vert4B => &[
            (x, y, w / 8, h),
            (x + w / 8, y, w / 2, h),
            (x + 5 * w / 8, y, w / 4, h),
            (x + 7 * w / 8, y, w / 8, h),
        ],
        Partition::None => return None,
    };
    subs.iter()
        .zip(children)
        .find(|&(sub, _)| contains(*sub))
        .and_then(|(sub, child)| luma_partition_at(child, *sub, target))
}

fn dominant_chroma_split(
    levels: &Levels,
    (x, y): (usize, usize),
    (w, h): (u32, u32),
) -> Option<Partition> {
    if w < 4 || h < 4 {
        return None;
    }
    let (half_w, half_h) = (1usize << (w - 1), 1usize << (h - 1));
    let span = |ox: usize, oy: usize, sw: u32, sh: u32| -> u32 {
        levels
            .cell_bounds((ox, oy), (sw, sh))
            .map_or(0, |(lo, hi)| u32::from(hi - lo) + 1)
    };
    let h_diff = span(x, y, w, h - 1).abs_diff(span(x, y + half_h, w, h - 1));
    let v_diff = span(x, y, w - 1, h).abs_diff(span(x + half_w, y, w - 1, h));
    match h_diff.cmp(&v_diff) {
        core::cmp::Ordering::Greater => Some(Partition::Horz),
        core::cmp::Ordering::Less => Some(Partition::Vert),
        core::cmp::Ordering::Equal => levels
            .cell_bounds((x, y), (w, h))
            .is_some_and(|(lo, _)| lo < (w + h) as u8)
            .then_some(if w > h {
                Partition::Vert
            } else {
                Partition::Horz
            }),
    }
}

fn ext_shape_allowed<S: PartitionSearch + ?Sized>(
    coder: &S,
    node: S::Node,
    partition: Partition,
    margin: u8,
) -> Result<bool, S::Error> {
    if margin == u8::MAX || coder.is_chroma_node(node) {
        return Ok(true);
    }
    if !coder.allows_ext_shape(node, partition)? {
        return Ok(false);
    }
    let Some(samples) = coder.samples() else {
        return Ok(true);
    };
    let (x, y) = coder.origin(node);
    let (w_log2, h_log2) = coder.block_log2(node)?;
    let Some(proj) = samples.luma_projection_scores((x, y, 1 << w_log2, 1 << h_log2)) else {
        return Ok(true);
    };
    let Some((axis, uneven)) = extended_shape(partition) else {
        return Ok(true);
    };
    let (two, three) = (proj.two_way[axis], proj.three_way[axis]);
    Ok(if !uneven {
        three > two
    } else {
        let (a, b) = (proj.four_a[axis], proj.four_b[axis]);
        let selected = match partition {
            Partition::Horz4A | Partition::Vert4A => a >= b,
            Partition::Horz4B | Partition::Vert4B => b > a,
            _ => false,
        };
        selected && a.max(b) > two && a.max(b) > three
    })
}

/// Searches `node`; with `merge`, as one leaf that tries those choices.
async fn search<S: ShapeHooks + ?Sized>(
    coder: &mut S,
    node: S::Node,
    preset: &PresetParams,
    lambda: Lambda,
    (memo, levels, luma_hint): Guide<'_, S::Node>,
    (extended, budget, remember_tree): (bool, Option<u128>, bool),
    merge: Option<&Merge>,
) -> Result<Found, S::Error> {
    if !coder.in_frame(node) {
        return Ok(Some((
            PartitionTree::Leaf(LeafChoice::DC),
            RdCost::default(),
        )));
    }
    poll_fn(|_| coder.pause(node)).await?;
    let mut leaf = None;
    let seen = match memo.get(&(node, extended)) {
        Some(seen) => Some(Arc::clone(seen)),
        None => poll_fn(|_| coder.earlier(node, extended)).await?,
    };
    match seen.as_deref() {
        Some(Seen::Tree(tree)) => {
            let mut tree = tree.clone();
            let start = if coder.replays(&tree) {
                None
            } else {
                Some(coder.save(node, None)?)
            };
            let mut refused = false;
            let cost = recode(coder, node, &mut tree, &mut |coder, node, choice| {
                let mut cost = coder.try_code_leaf(node, *choice)?.ok_or_else(|| {
                    refused = true;
                    TileWriterError::Shape("a memoized choice that its node cannot code")
                })?;
                if coder.is_chroma_node(node) {
                    cost.rate = scale_chroma_rate(cost.rate, coder.chroma_rate_pct());
                }
                Ok(cost)
            });
            match (cost, start) {
                (Ok(cost), _) => {
                    if let Some(shape) = tree.root_partition() {
                        coder.trace_partition(node, shape, Some(cost), PartitionOutcome::Replayed);
                    }
                    return Ok(Some((tree, cost)));
                }
                (Err(_), Some(start)) if refused => {
                    #[cfg(test)]
                    REFUSED_REPLAYS.set(REFUSED_REPLAYS.get() + 1);
                    coder.restore(&start)?;
                }
                (Err(error), _) => return Err(error),
            }
        }
        Some(Seen::Bound(bound, known)) => {
            if !poll_fn(|_| coder.exceeds(budget, bound)).await? {
                return Ok(None);
            }
            leaf = known.filter(|choice| coder.replays(&PartitionTree::Leaf(*choice)));
        }
        None => {}
    }
    if let Some((luma_root, chroma_root)) = coder.sdp_roots(node) {
        let lumas = search_child(
            coder,
            (0, 0, 0),
            luma_root,
            (preset, lambda),
            (memo, levels, None),
            (extended, budget),
            None,
        )
        .await?;
        let Some((luma, luma_cost)) = lumas else {
            return Ok(None);
        };
        let spent = luma_cost.cost(lambda);
        if !affords(coder, budget, spent) {
            return Ok(None);
        }
        let rest = budget.map(|budget| budget - spent);
        let chroma_levels = if preset.sdp_chroma_search > 0 {
            coder.samples().and_then(|samples| {
                first_pass_chroma_levels(
                    samples,
                    coder.origin(chroma_root),
                    lambda,
                    preset,
                    coder.context(),
                )
                .ok()
                .flatten()
            })
        } else {
            None
        };
        let chroma_guide = if preset.sdp_chroma_search > 0 {
            chroma_levels.as_ref().or(levels)
        } else {
            levels
        };
        let luma_origin = coder.origin(luma_root);
        coder.follow_luma(Some((luma_root, &luma)))?;
        let chroma = search_child(
            coder,
            (0, CHROMA_TREE, spent),
            chroma_root,
            (preset, lambda),
            (
                &mut Memo::default(),
                chroma_guide,
                Some((&luma, luma_origin)),
            ),
            (extended, rest),
            None,
        )
        .await;
        coder.follow_luma(None)?;
        let Some((chroma, chroma_cost)) = chroma? else {
            return Ok(None);
        };
        let tree = PartitionTree::Sdp {
            luma: Box::new(luma),
            chroma: Box::new(chroma),
        };
        if remember_tree {
            let seen = Arc::new(Seen::Tree(tree.clone()));
            coder.share(node, extended, &seen);
            memo.insert((node, extended), seen);
        }
        return Ok(Some((tree, luma_cost + chroma_cost)));
    }
    let mut candidates = candidates(coder, node, preset, extended)?;
    let is_chroma = coder.is_chroma_node(node);
    let chroma_pct = if is_chroma {
        coder.chroma_rate_pct()
    } else {
        100
    };
    if is_chroma && preset.sdp_chroma_search == 1 {
        let (w_log2, h_log2) = coder.block_log2(node)?;
        let origin = coder.origin(node);
        let root_flat =
            (w_log2 + h_log2 == 12) && levels.is_some_and(|l| l.cells.iter().all(|&c| c >= 12));
        if root_flat && candidates.iter().any(|&(p, _)| p == Partition::None) {
            candidates.retain(|&(p, _)| p == Partition::None);
        } else {
            let luma_p = luma_hint.and_then(|(luma_tree, (lx, ly))| {
                luma_partition_at(
                    luma_tree,
                    (lx, ly, 64, 64),
                    (origin.0, origin.1, 1 << w_log2, 1 << h_log2),
                )
            });
            let dom = levels.and_then(|l| dominant_chroma_split(l, origin, (w_log2, h_log2)));
            let keep = |&(p, _): &(Partition, _)| {
                p == Partition::None || p == Partition::Split || Some(p) == luma_p || Some(p) == dom
            };
            if candidates.iter().any(keep) {
                candidates.retain(keep);
            }
        }
    }
    let begun = coder.begun();
    if !begun && candidates.iter().any(|&(p, _)| coder.admits(node, p)) {
        candidates.retain(|&(p, _)| coder.admits(node, p));
    }
    let fast_part = preset.fast_partition.at(coder.context());
    let screen = crate::mode_decision::md_cache::screen_tools_enabled(preset);
    let merges = levels.is_some_and(|levels| levels.merges(fast_part)) && !screen;
    if merge.is_some() && candidates.iter().any(|&(p, _)| p == Partition::None) {
        candidates.retain(|&(p, _)| p == Partition::None);
    }
    if let Some(levels) = levels {
        let direct = fast_part >= 2
            && filter_fast_candidates(coder, node, levels, fast_part, screen, &mut candidates)?;
        if !direct {
            let (origin, size) = (coder.origin(node), coder.block_log2(node)?);
            let mut allowed_mask = 0u32;
            for (i, (partition, children)) in candidates.iter().enumerate() {
                let mut largest = None;
                let mut fits_floor = true;
                for &child in children {
                    let child_size = coder.block_log2(child)?;
                    largest = largest.max(Some((child_size.0 + child_size.1) as u8));
                    if fits_floor && coder.in_frame(child) {
                        fits_floor = levels.allows_floor(coder.origin(child), child_size);
                    }
                }
                if fits_floor
                    && levels.allows(
                        origin,
                        size,
                        largest.filter(|_| *partition != Partition::None),
                    )
                {
                    allowed_mask |= 1u32 << i;
                }
            }
            if allowed_mask == 0 {
                if candidates.iter().any(|&(p, _)| p == Partition::None) {
                    candidates.retain(|&(p, _)| p == Partition::None);
                }
            } else if allowed_mask != (1u32 << candidates.len()) - 1 {
                let mut idx = 0usize;
                candidates.retain(|_| {
                    let keep = (allowed_mask & (1u32 << idx)) != 0;
                    idx += 1;
                    keep
                });
            }
        }
    }
    let start = if candidates.len() > 1 || preset.extended_sdp > 0 || begun {
        Some(coder.save(node, None)?)
    } else {
        None
    };
    let fork = match &start {
        Some(start) => coder.fork(node, &candidates, start, (extended, budget))?,
        None => None,
    };
    let mut best: Option<(u128, PartitionTree, RdCost, Option<S::Saved>)> = None;
    let mut dirty_since_best = false;
    let mut best_trial = None;
    let mut unsplit = None;
    let mut best_split = None;
    let mut axis_2way = [None; 2];
    let mut three_way = [None; 2];
    let mut exited = false;
    let early_exit = preset.partition_early_exit.at(coder.context()) || fast_part >= 1;
    let breakout = preset.none_breakout.at(coder.context());
    let area = preset.breakout_area.at(coder.context());
    for (index, (partition, children)) in candidates.iter().enumerate() {
        if begun && !coder.admits(node, *partition) {
            continue;
        }
        let best_j = best.as_ref().map(|(j, ..)| *j);
        let slack = best_j.map(|j| coder.slack(j));
        let gate = match extended_shape(*partition) {
            Some((axis, false)) => Some((
                axis_2way[axis].or(best_split.filter(|_| !exited)),
                preset.ext_three_way_margin,
            )),
            Some((axis, true)) => Some((
                three_way[axis].or(axis_2way[axis]),
                preset.ext_four_way_margin,
            )),
            None => None,
        };
        let gated = match gate {
            Some((j, margin)) => Some(
                within_margin(j, best_j, margin)
                    && ext_shape_allowed(coder, node, *partition, margin)?,
            ),
            None => None,
        };
        let merging = merges && index > 0 && candidates[index - 1].0 != Partition::None;
        let quadrants = best.as_ref().map(|(_, tree, ..)| tree).filter(|_| merging);
        if merging && quadrants.is_none() || gated.map_or(exited, |accepted| !accepted) {
            let pruning = match gated {
                Some(_) => PartitionPruning::ExtendedMargin,
                None => PartitionPruning::EarlyExit,
            };
            coder.trace_partition(node, *partition, None, PartitionOutcome::Pruned(pruning));
            continue;
        }
        if index > 0
            && let Some(start) = &start
        {
            dirty_since_best = true;
            coder.restore(start)?;
        }
        let keep_three_way_exact = matches!(extended_shape(*partition), Some((_, false)))
            && preset.ext_partitions >= 2
            && preset.ext_four_way_margin > 0;
        let exits = early_exit && unsplit.is_some() && best_split.is_none();
        let bound = match (keep_three_way_exact, exits) {
            (true, _) => None,
            (false, true) => slack,
            (false, false) => lower(slack, budget),
        };
        let mut ends = false;
        let mut leaf_end = None;
        let shape = fork.as_ref().map(|fork| (fork, index));
        let found = if *partition == Partition::None {
            let rate = scale_chroma_rate(coder.partition_rate(node, *partition)?, chroma_pct);
            let choices = quadrants.map(parts);
            let merged = match choices.as_ref().or(merge).filter(|_| leaf.is_none()) {
                Some(choices) => merge_leaf(coder, node, lambda, choices)?,
                None => None,
            };
            let (mut cost, choice) = match (merged, leaf) {
                (Some(merged), _) => merged,
                (None, Some(choice)) => (coder.code_leaf(node, choice)?, choice),
                (None, None) => {
                    let (cost, choice, end) = coder.evaluate_leaf_from(node, start.as_ref())?;
                    leaf_end = end;
                    (cost, choice)
                }
            };
            leaf = Some(choice);
            cost.rate = scale_chroma_rate(cost.rate, chroma_pct) + rate;
            let (w, h) = coder.block_log2(node)?;
            let exact_zero_leaf = preset.full_trials.at(coder.context()) == 0
                && (breakout > 0 || screen)
                && !coder.leaf_coded()
                && cost.distortion == 0
                && choice.intra_modes().palette.is_none();
            let breakout_safe = coder.allows_none_breakout(node)
                && levels.is_none_or(|levels| levels.allows_breakout(coder.origin(node), (w, h)));
            ends = breakout_safe
                && (exact_zero_leaf
                    || (breakout > 0
                        && ((!coder.leaf_coded() && w + h <= u32::from(area))
                            || cheap(cost, (w, h), lambda, breakout))));
            if let Some(shape) = shape {
                coder.end_shape(shape, Some(cost.cost(lambda)));
            }
            Some((PartitionTree::Leaf(choice), cost))
        } else {
            let nested = extended && extended_shape(*partition).is_none();
            let halves = match quadrants {
                Some(PartitionTree::Split { children, .. }) => {
                    let rows = [0, 1].map(|row| children.get(row).map_or([None; 2], parts));
                    Some([0, 1].map(|column| rows.map(|row| row[column])))
                }
                _ => None,
            };
            let joined = match (shape, &start) {
                (Some(shape), Some(start)) if index > 0 || begun => {
                    poll_fn(|_| coder.join(shape, start, bound, memo)).await?
                }
                _ => None,
            };
            if let Some((found, end)) = joined {
                leaf_end = end;
                found
            } else {
                let found = search_split_guided(
                    coder,
                    (node, *partition, children),
                    (preset, lambda),
                    (memo, levels, luma_hint),
                    (nested, bound),
                    halves.as_ref(),
                    (start.as_ref(), index),
                )
                .await?;
                if let Some(shape) = shape {
                    let cost = found.as_ref().map(|(_, cost)| cost.cost(lambda));
                    coder.end_shape(shape, cost);
                }
                found
            }
        };
        let (cost, outcome) = match &found {
            Some((_, cost)) => (Some(*cost), PartitionOutcome::Rejected),
            None => (None, PartitionOutcome::OverBound),
        };
        let trial = coder.trace_partition(node, *partition, cost, outcome);
        let has_found = found.is_some();
        let j = match found {
            Some((tree, cost)) => {
                let j = cost.cost(lambda);
                if best_j.is_none_or(|best_j| j < best_j) {
                    best_trial = trial;
                    dirty_since_best = leaf_end.is_some();
                    let end = match leaf_end {
                        None if index + 1 < candidates.len() && !ends => {
                            Some(coder.save(node, start.as_ref())?)
                        }
                        end => end,
                    };
                    best = Some((j, tree, cost, end));
                }
                j
            }
            None => bound.unwrap_or(u128::MAX),
        };
        if *partition == Partition::None {
            unsplit = Some(j);
            if ends {
                #[cfg(test)]
                BREAKOUTS.set(BREAKOUTS.get() + 1);
                let breakout = PartitionOutcome::Pruned(PartitionPruning::NoneBreakout);
                let pruned = if coder.traces() {
                    index + 1
                } else {
                    candidates.len()
                };
                for (partition, _) in candidates.iter().skip(pruned) {
                    coder.trace_partition(node, *partition, None, breakout);
                }
                break;
            }
            continue;
        }
        if matches!(*partition, Partition::Horz | Partition::Vert) {
            let axis = usize::from(*partition == Partition::Vert);
            axis_2way[axis] = Some(if has_found {
                j
            } else {
                bound.map_or(u128::MAX, |b| b.saturating_add(1))
            });
        }
        if let Some((axis, false)) = extended_shape(*partition) {
            three_way[axis] = Some(j);
        }
        let split = best_split.map_or(j, |b: u128| b.min(j));
        best_split = Some(split);
        exited |= early_exit && unsplit.is_some_and(|none| none <= split);
    }
    if let Some(fork) = &fork {
        coder.close(fork);
    }
    let best = best.filter(|(j, ..)| affords(coder, budget, *j));
    let Some((_, tree, cost, end)) = best else {
        if let Some(bound) = poll_fn(|_| coder.bound(budget)).await? {
            let seen = Arc::new(Seen::Bound(bound, leaf));
            coder.share(node, extended, &seen);
            memo.insert((node, extended), seen);
            return Ok(None);
        }
        return Ok(Some((
            PartitionTree::Leaf(LeafChoice::DC),
            RdCost::default(),
        )));
    };
    if dirty_since_best && let Some(end) = &end {
        coder.restore(end)?;
    }
    if let Some(trial) = best_trial {
        coder.trace_selected(trial);
    }
    if remember_tree {
        let seen = Arc::new(Seen::Tree(tree.clone()));
        coder.share(node, extended, &seen);
        memo.insert((node, extended), seen);
    }
    Ok(Some((tree, cost)))
}

/// Searches `node`, the child `at.1` of the shape `at.0`, which costs `at.2` without it and the
/// children after it. Only a search that can wait for another thread needs its state on the heap.
async fn search_child<S: ShapeHooks + ?Sized>(
    coder: &mut S,
    at: (usize, usize, u128),
    node: S::Node,
    (preset, lambda): (&PresetParams, Lambda),
    memo: Guide<'_, S::Node>,
    (extended, budget): (bool, Option<u128>),
    merge: Option<&Merge>,
) -> Result<Found, S::Error> {
    coder.enter(at.0, at.1, at.2);
    let shared = coder.shared();
    let limits = (extended, budget, true);
    let child = search(coder, node, preset, lambda, memo, limits, merge);
    let found = if shared {
        Box::pin(child).await
    } else {
        alone(child)
    };
    coder.leave();
    found
}

/// Searches the shape `partition` of `node` with the nodes `children` under `bound`; `halves` are
/// the choices that its two leaves try.
pub(crate) async fn search_split<S: ShapeHooks + ?Sized>(
    coder: &mut S,
    (node, partition, children): (S::Node, Partition, &[S::Node]),
    (preset, lambda): (&PresetParams, Lambda),
    (memo, levels): (&mut Memo<S::Node>, Option<&Levels>),
    (nested, bound): (bool, Option<u128>),
    halves: Option<&[Merge; 2]>,
    (start, shape): (Option<&S::Saved>, usize),
) -> Result<Found, S::Error> {
    search_split_guided(
        coder,
        (node, partition, children),
        (preset, lambda),
        (memo, levels, None),
        (nested, bound),
        halves,
        (start, shape),
    )
    .await
}

async fn search_split_guided<S: ShapeHooks + ?Sized>(
    coder: &mut S,
    (node, partition, children): (S::Node, Partition, &[S::Node]),
    (preset, lambda): (&PresetParams, Lambda),
    (memo, levels, luma_hint): Guide<'_, S::Node>,
    (nested, bound): (bool, Option<u128>),
    halves: Option<&[Merge; 2]>,
    (start, shape): (Option<&S::Saved>, usize),
) -> Result<Found, S::Error> {
    let rate_pct = if coder.is_chroma_node(node) {
        coder.chroma_rate_pct()
    } else {
        100
    };
    let mut cost = RdCost {
        distortion: 0,
        rate: scale_chroma_rate(coder.partition_rate(node, partition)?, rate_pct),
    };
    cost.rate += scale_chroma_rate(
        coder
            .region_rate(node, partition, false)?
            .unwrap_or_default(),
        rate_pct,
    );
    let mut trees = Vec::with_capacity(children.len());
    for (i, &child) in children.iter().enumerate() {
        let spent = cost.cost(lambda);
        if !affords(coder, bound, spent) {
            break;
        }
        let rest = bound.map(|bound| bound - spent);
        let found = search_child(
            coder,
            (shape, i, spent),
            child,
            (preset, lambda),
            (memo, levels, luma_hint),
            (nested, rest),
            halves.and_then(|halves| halves.get(i)),
        )
        .await?;
        let Some((tree, child_cost)) = found else {
            break;
        };
        trees.push(tree);
        cost = cost + child_cost;
    }
    let split = (trees.len() == children.len()).then(|| {
        let tree = PartitionTree::Split {
            kind: partition,
            children: trees,
        };
        (tree, cost)
    });
    let all_intra = split
        .as_ref()
        .is_some_and(|(tree, _)| tree.count_leaves(&|choice| choice.inter_pred().is_some()) == 0);
    let skip_or_zero = split.as_ref().is_some_and(|(tree, cost)| {
        cost.distortion == 0
            || tree.count_leaves(&|choice| {
                !matches!(
                    choice.inter_pred(),
                    Some(crate::encoder_syntax::InterPrediction::SkipMode { .. })
                )
            }) == 0
    });
    let level = preset.extended_sdp;
    let try_region = match level {
        1 => {
            all_intra
                || coder.region_rescue_candidate(
                    node,
                    partition,
                    split.as_ref().map(|(tree, cost)| (tree, *cost)),
                    lambda,
                )
        }
        2.. => !skip_or_zero,
        _ => false,
    };
    match start {
        Some(start) if try_region => {
            better_region(
                coder,
                (node, partition),
                (preset, lambda),
                (memo, levels),
                (nested, bound),
                shape,
                (start, split),
            )
            .await
        }
        _ => Ok(split),
    }
}

/// The cheaper of the shared-tree result `split` of `partition` at `node`
/// and an `INTRA_REGION` coded from `start` with the luma children searched
/// as the shared children are, under `bound`; leaves the coder in the state
/// of the result. `split` when the node codes no `region_type`.
async fn better_region<S: ShapeHooks + ?Sized>(
    coder: &mut S,
    (node, partition): (S::Node, Partition),
    (preset, lambda): (&PresetParams, Lambda),
    (memo, levels): (&mut Memo<S::Node>, Option<&Levels>),
    (nested, bound): (bool, Option<u128>),
    shape: usize,
    (start, split): (&S::Saved, Found),
) -> Result<Found, S::Error> {
    let split_end = coder.save(node, Some(start))?;
    coder.restore(start)?;
    let rate = coder.partition_rate(node, partition)?;
    let Some(region_rate) = coder.region_rate(node, partition, true)? else {
        coder.restore(&split_end)?;
        return Ok(split);
    };
    let bound = lower(bound, split.as_ref().map(|(_, cost)| cost.cost(lambda)));
    let (children, chroma) = coder.region_children(node, partition)?;
    let mut cost = RdCost {
        distortion: 0,
        rate: rate + region_rate,
    };
    let mut luma = Vec::with_capacity(children.len());
    for (i, &child) in children.iter().enumerate() {
        let spent = cost.cost(lambda);
        if !affords(coder, bound, spent) {
            break;
        }
        let rest = bound.map(|bound| bound - spent);
        let found = search_child(
            coder,
            (shape, REGION_CHILD + i, spent),
            child,
            (preset, lambda),
            (memo, levels, None),
            (nested, rest),
            None,
        )
        .await?;
        let Some((tree, child_cost)) = found else {
            break;
        };
        luma.push(tree);
        cost = cost + child_cost;
    }
    let spent = cost.cost(lambda);
    if luma.len() == children.len() && affords(coder, bound, spent) {
        coder.enter(shape, REGION_CHILD + children.len(), spent);
        let (chroma_cost, choice) = coder.evaluate_leaf(chroma)?;
        coder.leave();
        cost = cost + chroma_cost;
        if affords(coder, bound, cost.cost(lambda)) {
            #[cfg(test)]
            REGIONS.set(REGIONS.get() + 1);
            let tree = PartitionTree::Region {
                kind: partition,
                luma,
                chroma: Box::new(choice),
            };
            return Ok(Some((tree, cost)));
        }
    }
    coder.restore(&split_end)?;
    Ok(split)
}

/// The choices of the first leaf of each of the two parts of a coded block; a
/// leaf counts for both.
fn parts(tree: &PartitionTree) -> Merge {
    match tree {
        PartitionTree::Leaf(choice) => [Some(*choice); 2],
        PartitionTree::Split { children, .. } => {
            [0, 1].map(|part| children.get(part).and_then(first_leaf))
        }
        _ => [None; 2],
    }
}

/// The choice of the first leaf of `tree`; `None` when luma and chroma have
/// their own trees.
fn first_leaf(tree: &PartitionTree) -> Option<LeafChoice> {
    match tree {
        PartitionTree::Leaf(choice) => Some(*choice),
        PartitionTree::Split { children, .. } => children.first().and_then(first_leaf),
        _ => None,
    }
}

/// Codes `node` as a leaf with the cheaper of `choices` into the live state;
/// `None` when it can code neither.
fn merge_leaf<S: PartitionSearch + ?Sized>(
    coder: &mut S,
    node: S::Node,
    lambda: Lambda,
    &[first, second]: &Merge,
) -> Result<Option<(RdCost, LeafChoice)>, S::Error> {
    let start = coder.save(node, None)?;
    let mut best: Option<(RdCost, LeafChoice, S::Saved)> = None;
    for choice in [first, second.filter(|_| second != first)]
        .into_iter()
        .flatten()
    {
        coder.restore(&start)?;
        if let Some(cost) = coder.try_code_leaf(node, choice)?
            && best
                .as_ref()
                .is_none_or(|(best, ..)| cost.cost(lambda) < best.cost(lambda))
        {
            best = Some((cost, choice, coder.save(node, Some(&start))?));
        }
    }
    coder.restore(best.as_ref().map_or(&start, |(.., end)| end))?;
    Ok(best.map(|(cost, choice, _)| (cost, choice)))
}

/// Whether the `NONE` cost `cost` of a block of luma log2 size `(w, h)` is
/// under the breakout thresholds of `level`: a distortion per luma sample of
/// at most `(level * sqrt(lambda) / 16)^2` and a rate per luma sample of at
/// most `level / 256` bits.
fn cheap(cost: RdCost, (w, h): (u32, u32), lambda: Lambda, level: u8) -> bool {
    let samples = 1u128 << (w + h);
    let scale = u128::from(lambda.qp_scaled(u64::from(level)));
    u128::from(cost.distortion) << 24 <= scale * scale * samples
        && u128::from(cost.rate.0) << 8 <= (u128::from(level) * samples) << Bits::FRAC_BITS
}

/// Codes `tree` at `node` into the live state, partition symbols before the
/// children as the bitstream orders them, each leaf with `leaf`, which may
/// change its choice; returns the cost.
pub(crate) fn recode<S: PartitionSearch + ?Sized>(
    coder: &mut S,
    node: S::Node,
    tree: &mut PartitionTree,
    leaf: &mut impl FnMut(&mut S, S::Node, &mut LeafChoice) -> Result<RdCost, S::Error>,
) -> Result<RdCost, S::Error> {
    if !coder.in_frame(node) {
        return Ok(RdCost::default());
    }
    let partition = match (&mut *tree, coder.sdp_roots(node)) {
        (PartitionTree::Sdp { luma, chroma }, Some((luma_root, chroma_root))) => {
            return Ok(
                recode(coder, luma_root, luma, leaf)? + recode(coder, chroma_root, chroma, leaf)?
            );
        }
        (PartitionTree::Sdp { .. }, None) | (_, Some(_)) => {
            return Err(TileWriterError::Shape("SDP tree at a shared node or none").into());
        }
        (PartitionTree::Leaf(_), None) => Partition::None,
        (PartitionTree::Split { kind, .. } | PartitionTree::Region { kind, .. }, None) => *kind,
    };
    let mut rate = scale_chroma_rate(
        coder.partition_rate(node, partition)?,
        if coder.is_chroma_node(node) {
            coder.chroma_rate_pct()
        } else {
            100
        },
    );
    if partition != Partition::None {
        let intra = matches!(tree, PartitionTree::Region { .. });
        match coder.region_rate(node, partition, intra)? {
            Some(region) => rate += region,
            None if intra => {
                return Err(
                    TileWriterError::Shape("a region at a node without region_type").into(),
                );
            }
            None => {}
        }
    }
    let mut cost = match tree {
        PartitionTree::Split { kind, children } => {
            let mut cost = RdCost::default();
            for (child, tree) in coder.children(node, *kind)?.into_iter().zip(children) {
                cost = cost + recode(coder, child, tree, leaf)?;
            }
            cost
        }
        PartitionTree::Leaf(choice) => leaf(coder, node, choice)?,
        PartitionTree::Region { kind, luma, chroma } => {
            let (children, chroma_node) = coder.region_children(node, *kind)?;
            let mut cost = RdCost::default();
            for (child, tree) in children.into_iter().zip(luma) {
                cost = cost + recode(coder, child, tree, leaf)?;
            }
            cost + leaf(coder, chroma_node, chroma)?
        }
        PartitionTree::Sdp { .. } => RdCost::default(),
    };
    cost.rate += rate;
    Ok(cost)
}

/// Parameters for the open-loop adaptive partition depth floor.
#[derive(Clone, Copy)]
struct DepthFloor {
    level: u8,
    sad_scale: u64,
    depth: u32,
}

impl DepthFloor {
    /// Builds the adaptive depth floor parameters when `hme_depth_floor` is active.
    fn new(
        preset: &PresetParams,
        context: PresetContext,
        lambda: Lambda,
        depth: u32,
    ) -> Option<Self> {
        let level = preset.hme_depth_floor.at(context);
        (level > 0).then(|| Self {
            level,
            sad_scale: lambda.qp_scaled(u64::from(level)),
            depth,
        })
    }

    /// Whether a square of side `side` with open-loop SAD `sad` and quadrant
    /// SAD bounds `(min_child_sad, max_child_sad)` satisfies both the
    /// QP-scaled normalized SAD threshold and the quadrant uniformity guard.
    fn accepts(self, sad: u64, min_child_sad: u64, max_child_sad: u64, side: usize) -> bool {
        let samples = u128::from((side * side) as u64);
        let thresh = (u128::from(self.sad_scale) * samples) >> (12 + self.depth);
        let spread = u128::from(max_child_sad.saturating_sub(min_child_sad));
        u128::from(sad) <= thresh
            && u128::from(max_child_sad) * 4 <= thresh
            && spread * 16 <= u128::from(min_child_sad) * u128::from(self.level) + thresh
    }
}

/// Returns the canonical quadtree split partition in `candidates` for a node of
/// log2 size `(w, h)`: `Split` when offered, else `Horz` (falling back to
/// `Vert`) on squares, and the longer-side binary split on rectangles.
fn quadtree_split<N>(candidates: &Candidates<N>, (w, h): (u32, u32)) -> Option<Partition> {
    let has = |target| candidates.iter().any(|&(p, _)| p == target);
    if w == h {
        [Partition::Split, Partition::Horz, Partition::Vert]
            .into_iter()
            .find(|&p| has(p))
    } else {
        let halves_long = if w > h {
            Partition::Vert
        } else {
            Partition::Horz
        };
        has(halves_long).then_some(halves_long)
    }
}

/// Applies `fast_partition` level 2 (a quadtree, then the shapes that merge its
/// coded quadrants), level 3 (a quadtree with one such shape per square) and
/// level 4 (the tree of the first pass) filtering to `candidates`. At level 2 a
/// square keeps `HORZ` and `VERT`: the memo replays the quadrants that both
/// reach. Above it a square reaches its quadrants through the cut of the first
/// pass, or else through `HORZ`. Returns `true` when `candidates` is already
/// finalized without normal window checks.
#[cold]
#[inline(never)]
fn filter_fast_candidates<S: PartitionSearch + ?Sized>(
    coder: &S,
    node: S::Node,
    levels: &Levels,
    fast_part: u8,
    screen: bool,
    candidates: &mut Candidates<S::Node>,
) -> Result<bool, S::Error> {
    if candidates.len() <= 1 {
        return Ok(false);
    }
    let (w, h) = coder.block_log2(node)?;
    let split = quadtree_split(candidates, (w, h));
    if screen && fast_part <= 3 {
        let split = split.or_else(|| {
            [Partition::Split, Partition::Horz, Partition::Vert]
                .into_iter()
                .find(|&p| candidates.iter().any(|&(c, _)| c == p))
        });
        let nsq = if fast_part == 2 && w == h && split == Some(Partition::Horz) {
            Some(Partition::Vert)
        } else {
            coder.preferred_nsq(node)?
        };
        if candidates
            .iter()
            .any(|&(p, _)| p == Partition::None || Some(p) == split || Some(p) == nsq)
        {
            candidates.retain(|&(p, _)| p == Partition::None || Some(p) == split || Some(p) == nsq);
        }
        return Ok(false);
    }
    let merges = levels.merges(fast_part);
    let cuts = levels.cuts.as_ref().filter(|_| fast_part > 2);
    let origin = coder.origin(node);
    if w != h {
        let Some(split_kind) = split else {
            return Ok(false);
        };
        let whole = !merges && cuts.is_some_and(|cuts| cuts.keeps_half(origin, (w, h)));
        candidates.retain(|&(p, _)| match p {
            Partition::None => whole || merges,
            _ => p == split_kind && !whole,
        });
        if merges {
            candidates.reverse();
        }
        return Ok(true);
    }
    let split = cuts
        .and_then(|cuts| cuts.split((origin.0, origin.1, 1 << w)))
        .filter(|&cut| candidates.iter().any(|&(p, _)| p == cut))
        .or(split);
    let has_none = candidates.iter().any(|&(p, _)| p == Partition::None);
    if has_none || split.is_some() {
        let vert = fast_part == 2 && split == Some(Partition::Horz);
        candidates.retain(|&(p, _)| {
            p == Partition::None || Some(p) == split || vert && p == Partition::Vert
        });
    }
    if fast_part < 4 {
        return Ok(false);
    }
    let Some((lo, _)) = levels.cell_bounds(origin, (w, h)) else {
        return Ok(false);
    };
    let level = (w + h) as u8;
    let mut split_allowed = false;
    if lo < level
        && let Some(split_kind) = split
        && let Some((_, children)) = candidates.iter().find(|&&(p, _)| p == split_kind)
    {
        split_allowed = true;
        for &child in children.iter().filter(|&&c| coder.in_frame(c)) {
            let child_size = coder.block_log2(child)?;
            if !levels.allows_floor(coder.origin(child), child_size) {
                split_allowed = false;
                break;
            }
        }
    }
    if split_allowed && let Some(split_kind) = split {
        candidates.retain(|&(p, _)| p == split_kind);
    } else if has_none {
        candidates.retain(|&(p, _)| p == Partition::None);
    }
    Ok(true)
}

/// Default PD0 window used when `fast_partition > 0` activates guidance with
/// `pd_window == u8::MAX`.
const DEFAULT_FAST_PD_WINDOW: u8 = 2;

/// Effective PD0 level window for `preset` in `context`; `u8::MAX` without
/// guidance.
pub(crate) fn effective_pd_window(preset: &PresetParams, context: PresetContext) -> u8 {
    let window = preset.pd_window.at(context);
    if window == u8::MAX && preset.fast_partition.at(context) > 0 {
        DEFAULT_FAST_PD_WINDOW
    } else {
        window
    }
}

/// Selects first-pass PD0 partition levels for a superblock at `rect`: uses
/// open-loop motion when available, falling back to intra spatial variance
/// when `fast_partition > 0`. Returns `None` when both `pd_window == u8::MAX`
/// and `fast_partition == 0`.
pub(crate) fn select_first_pass_levels(
    open_loop: Option<&[Option<Arc<FrameMotion>>]>,
    source: (&Samples, Option<&BvSearch>),
    rect: Option<(usize, usize, usize)>,
    (lambda, depth): (Lambda, u32),
    (preset, context): (&PresetParams, PresetContext),
) -> crate::encoder_syntax::Result<Option<Levels>> {
    let fast_part = preset.fast_partition.at(context);
    if preset.pd_window.at(context) == u8::MAX && fast_part == 0 {
        return Ok(None);
    }
    let Some(rect) = rect else {
        return Ok(None);
    };
    let in_frame = |x: usize, y: usize| source.0.stores_luma((x, y, 1, 1)).unwrap_or(false);
    let inter = open_loop.and_then(|fields| {
        first_pass_levels_in_frame(fields, &in_frame, rect, (lambda, depth), (preset, context))
    });
    if inter.is_some() || fast_part == 0 {
        return Ok(inter);
    }
    first_pass_intra_levels(source, rect, (lambda, depth), (preset, context))
}

/// Rate-cost scale applied to `pd0_leaf_bits` in [`first_pass_intra_levels`],
/// accounting for directional/smooth intra prediction and transform compaction
/// absorbing most raw DC variance.
const INTRA_PD0_RATE_SCALE: u128 = 4;

fn intra_leaf_cost(lambda: Lambda, leaf_bits: u16) -> u64 {
    u64::try_from(
        (u128::from(lambda.sse_per_bit_q16()) * u128::from(leaf_bits) * INTRA_PD0_RATE_SCALE) >> 16,
    )
    .unwrap_or(u64::MAX)
}

struct ChromaGrid<'a> {
    cb: &'a [(u64, u64); 64],
    cr: &'a [(u64, u64); 64],
    cw: usize,
    sx: u8,
    sy: u8,
}

fn chroma_region_energy(grid: &ChromaGrid<'_>, (dx, dy, s): (usize, usize, usize)) -> (u64, u128) {
    let (mut cbs, mut cbsq, mut crs, mut crsq) = (0u64, 0u64, 0u64, 0u64);
    let (c0, r0) = ((dx >> grid.sx) / 8, (dy >> grid.sy) / 8);
    let (nc, nr) = ((s >> grid.sx) / 8, (s >> grid.sy) / 8);
    for r in r0..r0 + nr {
        for c in c0..c0 + nc {
            let idx = r * grid.cw + c;
            cbs += grid.cb[idx].0;
            cbsq += grid.cb[idx].1;
            crs += grid.cr[idx].0;
            crsq += grid.cr[idx].1;
        }
    }
    let n = u128::from(((s >> grid.sx) * (s >> grid.sy)) as u64).max(1);
    let eb = cbsq.saturating_sub((u128::from(cbs) * u128::from(cbs) / n) as u64);
    let er = crsq.saturating_sub((u128::from(crs) * u128::from(crs) / n) as u64);
    (eb.saturating_add(er), n)
}

fn fold_chroma(
    grid: &ChromaGrid<'_>,
    (left, top): (usize, usize),
    (dx, dy, s): (usize, usize, usize),
    (min_side, leaf_cost, depth, floor): (usize, u64, u32, Option<DepthFloor>),
    levels: &mut Levels,
) -> (u64, u64, u64, bool) {
    let (energy, n) = chroma_region_energy(grid, (dx, dy, s));
    let sad_equiv = ((u128::from(energy) * n).isqrt() >> depth) as u64;
    let leaf = leaf_cost.saturating_add(energy);
    if s <= min_side {
        levels.fill_square((left + dx, top + dy, s), 2 * s.ilog2() as u8, false);
        return (energy, leaf, sad_equiv, true);
    }
    let half = s / 2;
    let (mut split, mut min_sad, mut max_sad, mut all_uni) = (0u64, u64::MAX, 0u64, true);
    for (qx, qy) in [(0, 0), (half, 0), (0, half), (half, half)] {
        let (_, ccost, csad, cuni) = fold_chroma(
            grid,
            (left, top),
            (dx + qx, dy + qy, half),
            (min_side, leaf_cost, depth, floor),
            levels,
        );
        split = split.saturating_add(ccost);
        min_sad = min_sad.min(csad);
        max_sad = max_sad.max(csad);
        all_uni &= cuni;
    }
    let floored = all_uni
        && floor.is_some_and(|f| f.accepts(sad_equiv, min_sad, max_sad, (s >> grid.sx).max(8)));
    if !floored && split < leaf {
        return (energy, split, sad_equiv, false);
    }
    levels.fill_square((left + dx, top + dy, s), 2 * s.ilog2() as u8, floored);
    (energy, leaf, sad_equiv, floored)
}

/// Chroma variance-guided PD0 [`Levels`] over the `64x64` luma `SDP` root at
/// `(left, top)`, folding `Cb + Cr` `8x8` energy against `Lambda::for_chroma`.
pub(crate) fn first_pass_chroma_levels(
    samples: &Samples,
    (left, top): (usize, usize),
    lambda: Lambda,
    preset: &PresetParams,
    context: PresetContext,
) -> crate::encoder_syntax::Result<Option<Levels>> {
    let Some(([cb, cr], (sx, sy))) = samples.chroma_moments((left, top, 64))? else {
        return Ok(None);
    };
    let chroma_lambda = lambda.for_chroma(preset.chroma_lambda_pct, sx, sy);
    let depth = u32::from(samples.bit_depth().bits()).saturating_sub(8);
    let leaf_cost = intra_leaf_cost(chroma_lambda, preset.pd0_leaf_bits.into());
    let floor = DepthFloor::new(preset, context, chroma_lambda, depth);
    let mut levels = Levels::new(
        (left, top, 64),
        effective_pd_window(preset, context),
        floor.is_some(),
    );
    let cw = (64 >> sx) / 8;
    let min_side = (8usize << sx.max(sy)).max(1 << preset.min_block_log2.at(context));
    let grid = ChromaGrid {
        cb: &cb,
        cr: &cr,
        cw,
        sx,
        sy,
    };
    fold_chroma(
        &grid,
        (left, top),
        (0, 0, 64),
        (min_side, leaf_cost, depth, floor),
        &mut levels,
    );
    Ok(Some(levels))
}

/// Open-loop spatial-variance first-pass (PD0) partition levels of the square
/// superblock `(left, top, side)` from the luma source of `samples`:
/// precomputes 8x8 `(sum, sum_sq)` cells and folds squares of side 8 up to
/// `side` bottom-up in `O(1)` per square, enforcing partial-boundary `whole`
/// rules above `64`.
#[cold]
#[inline(never)]
pub(crate) fn first_pass_intra_levels(
    (samples, copies): (&Samples, Option<&BvSearch>),
    (left, top, side): (usize, usize, usize),
    (lambda, depth): (Lambda, u32),
    (preset, context): (&PresetParams, PresetContext),
) -> crate::encoder_syntax::Result<Option<Levels>> {
    if side < 8 || !side.is_multiple_of(8) || !side.is_power_of_two() || side > 256 {
        return Ok(None);
    }
    let leaf_cost = intra_leaf_cost(lambda, preset.pd0_leaf_bits.into());
    let floor = DepthFloor::new(preset, context, lambda, depth);
    let mut levels = Levels::new(
        (left, top, side),
        effective_pd_window(preset, context),
        floor.is_some(),
    );
    let in_frame = |x: usize, y: usize| samples.stores_luma((x, y, 1, 1)).unwrap_or(false);
    first_pass_intra_root(
        (samples, copies, &in_frame),
        (left, top, side),
        (leaf_cost, depth, floor),
        &mut levels,
    )?;
    Ok(Some(levels))
}

fn first_pass_intra_root(
    (samples, copies, in_frame): (&Samples, Option<&BvSearch>, &dyn Fn(usize, usize) -> bool),
    (x, y, s): (usize, usize, usize),
    (leaf_cost, depth, floor): (u64, u32, Option<DepthFloor>),
    levels: &mut Levels,
) -> crate::encoder_syntax::Result<(u64, u64, u64, u64, bool)> {
    if !in_frame(x, y) {
        return Ok((0, 0, 0, 0, true));
    }
    if s <= 64 {
        let sums = samples.luma_moments((x, y, s))?;
        return Ok(first_pass_intra_square(
            (&sums, s / 8, copies),
            (x, y),
            (0, 0, s),
            (leaf_cost, depth, floor),
            levels,
        ));
    }
    let half = s / 2;
    let (mut sum, mut sum_sq, mut split, mut min_sad, mut max_sad, mut all_uniform) =
        (0u64, 0u64, 0u64, u64::MAX, 0u64, true);
    for (qx, qy) in [(0, 0), (half, 0), (0, half), (half, half)] {
        let (csum, csq, ccost, csad, cuni) = first_pass_intra_root(
            (samples, copies, in_frame),
            (x + qx, y + qy, half),
            (leaf_cost, depth, floor),
            levels,
        )?;
        sum += csum;
        sum_sq += csq;
        split = split.saturating_add(ccost);
        min_sad = min_sad.min(csad);
        max_sad = max_sad.max(csad);
        all_uniform &= cuni;
    }
    let whole = in_frame(x + half, y + half);
    let shift = 2 * s.ilog2();
    let energy = sum_sq.saturating_sub(((u128::from(sum) * u128::from(sum)) >> shift) as u64);
    let sad_equiv = ((u128::from(energy) * u128::from((s * s) as u64)).isqrt() >> depth) as u64;
    if !whole {
        return Ok((sum, sum_sq, split, sad_equiv, false));
    }
    let leaf = leaf_cost.saturating_add(energy);
    let floored =
        all_uniform && floor.is_some_and(|floor| floor.accepts(sad_equiv, min_sad, max_sad, s));
    if !floored && split < leaf {
        return Ok((sum, sum_sq, split, sad_equiv, false));
    }
    levels.fill_square((x, y, s), 2 * s.ilog2() as u8, floored);
    Ok((sum, sum_sq, leaf, sad_equiv, floored))
}

/// Bottom-up spatial-variance PD0 cost, `(sum, sum_sq)`, 8-bit SAD-equivalent
/// spread, and uniformity flag for the square `(ox + dx, oy + dy, s)`.
fn first_pass_intra_square(
    (sums, q_cells, copies): (&[(u64, u64); 64], usize, Option<&BvSearch>),
    (ox, oy): (usize, usize),
    (dx, dy, s): (usize, usize, usize),
    (leaf_cost, depth, floor): (u64, u32, Option<DepthFloor>),
    levels: &mut Levels,
) -> (u64, u64, u64, u64, bool) {
    let (sum, sum_sq, split, min_child_sad, max_child_sad, all_uniform) = if s == 8 {
        let (sum, sum_sq) = sums[(dy / 8) * q_cells + (dx / 8)];
        (sum, sum_sq, u64::MAX, 0, 0, true)
    } else {
        let half = s / 2;
        let mut sum = 0u64;
        let mut sum_sq = 0u64;
        let mut split = 0u64;
        let mut min_child_sad = u64::MAX;
        let mut max_child_sad = 0u64;
        let mut all_uniform = true;
        for (qx, qy) in [(0, 0), (half, 0), (0, half), (half, half)] {
            let (csum, csq, ccost, csad, cuni) = first_pass_intra_square(
                (sums, q_cells, copies),
                (ox, oy),
                (dx + qx, dy + qy, half),
                (leaf_cost, depth, floor),
                levels,
            );
            sum += csum;
            sum_sq += csq;
            split = split.saturating_add(ccost);
            min_child_sad = min_child_sad.min(csad);
            max_child_sad = max_child_sad.max(csad);
            all_uniform &= cuni;
        }
        (
            sum,
            sum_sq,
            split,
            min_child_sad,
            max_child_sad,
            all_uniform,
        )
    };
    let shift = 2 * s.ilog2();
    let energy = sum_sq.saturating_sub((sum * sum) >> shift);
    let sad_equiv = ((u128::from(energy) * u128::from((s * s) as u64)).isqrt() >> depth) as u64;
    let copied = s == 8 && copies.is_some_and(|copies| copies.has_copy(ox + dx, oy + dy));
    let leaf = leaf_cost.saturating_add(if copied { 0 } else { energy });
    let floored = s > 8
        && all_uniform
        && floor.is_some_and(|floor| floor.accepts(sad_equiv, min_child_sad, max_child_sad, s));
    if s > 8 && !floored && split < leaf {
        return (sum, sum_sq, split, sad_equiv, false);
    }
    levels.fill_square((ox + dx, oy + dy, s), 2 * s.ilog2() as u8, floored);
    (sum, sum_sq, leaf, sad_equiv, s == 8 || floored)
}

/// The first-pass (PD0) partition levels of the square superblock `(left,
/// top, side)` from the lookahead motion `fields` alone: each square of side
/// 64 down to 8 costs its least open-loop SAD over the references plus
/// `preset.pd0_leaf_bits` at the SAD-domain `lambda` (scaled to 8-bit SAD by
/// `depth` bits), and splits when its four quadrants cost less. When
/// `preset.hme_depth_floor` is nonzero, uniform low-SAD squares of side at
/// least 16 clamp their cell floor so [`Levels::allows`] forbids deeper
/// splits. `None` when a reference lacks motion for a square.
#[cfg(test)]
pub(crate) fn first_pass_levels(
    fields: &[Option<Arc<FrameMotion>>],
    rect: (usize, usize, usize),
    lambda_depth: (Lambda, u32),
    presets: (&PresetParams, PresetContext),
) -> Option<Levels> {
    first_pass_levels_in_frame(fields, &|_, _| true, rect, lambda_depth, presets)
}

fn first_pass_levels_in_frame(
    fields: &[Option<Arc<FrameMotion>>],
    in_frame: &dyn Fn(usize, usize) -> bool,
    (left, top, side): (usize, usize, usize),
    (lambda, depth): (Lambda, u32),
    (preset, context): (&PresetParams, PresetContext),
) -> Option<Levels> {
    if fields.iter().all(Option::is_none) {
        return None;
    }
    let leaf_cost = lambda.qp_scaled(u64::from(preset.pd0_leaf_bits)) >> (8 + depth);
    let floor = DepthFloor::new(preset, context, lambda, depth);
    let mut levels = Levels::new(
        (left, top, side),
        effective_pd_window(preset, context),
        floor.is_some(),
    );
    first_pass_square(
        fields,
        in_frame,
        (left, top, side),
        leaf_cost,
        floor,
        &mut levels,
    )?;
    Some(levels)
}

/// The first-pass cost, best open-loop SAD, and quadrant uniformity of the
/// square `(x, y, s)`, writing its subdivision levels (and any adaptive depth
/// floor) into `levels`; `None` when a reference lacks motion for a square.
fn first_pass_square(
    fields: &[Option<Arc<FrameMotion>>],
    in_frame: &dyn Fn(usize, usize) -> bool,
    (x, y, s): (usize, usize, usize),
    leaf_cost: u64,
    floor: Option<DepthFloor>,
    levels: &mut Levels,
) -> Option<(u64, u64, bool)> {
    if !in_frame(x, y) {
        return Some((0, 0, true));
    }
    let half = s / 2;
    let whole = s <= 64 || in_frame(x + half, y + half);
    let (sad, spread_ok, leaf) = if !whole {
        (0, false, None)
    } else if s > 64 {
        let region = fields
            .iter()
            .flatten()
            .filter_map(|field| field.region_stats((x, y, s)))
            .min_by_key(|region| region.sum_sad)?;
        (
            region.sum_sad,
            region.max_mv_l1_spread <= 4,
            Some(region.sum_sad.saturating_add(leaf_cost)),
        )
    } else {
        let size = s.ilog2() as usize - 3;
        let mut sad = u64::MAX;
        for field in fields.iter().flatten() {
            let (stride, blocks) = field.blocks(size);
            let found = blocks
                .get((y / s) * stride + x / s)
                .filter(|_| x / s < stride)?;
            if found.sad != u32::MAX {
                sad = sad.min(u64::from(found.sad));
            }
        }
        (sad, true, sad.checked_add(leaf_cost))
    };
    let mut floored = false;
    if s > 8 {
        let mut split = 0u64;
        let mut min_child_sad = u64::MAX;
        let mut max_child_sad = 0u64;
        let mut all_uniform = true;
        for (dx, dy) in [(0, 0), (half, 0), (0, half), (half, half)] {
            let (child_cost, child_sad, child_uniform) = first_pass_square(
                fields,
                in_frame,
                (x + dx, y + dy, half),
                leaf_cost,
                floor,
                levels,
            )?;
            split = split.saturating_add(child_cost);
            min_child_sad = min_child_sad.min(child_sad);
            max_child_sad = max_child_sad.max(child_sad);
            all_uniform &= child_uniform;
        }
        floored = whole
            && spread_ok
            && leaf.is_some()
            && all_uniform
            && floor.is_some_and(|floor| floor.accepts(sad, min_child_sad, max_child_sad, s));
        if !floored && leaf.is_none_or(|leaf| split < leaf) {
            return Some((split, sad, false));
        }
    }
    let leaf = leaf?;
    levels.fill_square((x, y, s), 2 * s.ilog2() as u8, floored);
    Some((leaf, sad, s == 8 || floored))
}

pub(crate) type Candidates<N> = Vec<(Partition, Vec<N>)>;

/// The codable partitions of `node` inside the preset's block limits, `NONE`
/// first and `SPLIT` second, with their children; extended shapes only when
/// `extended`.
pub(crate) fn candidates<S: PartitionSearch + ?Sized>(
    coder: &S,
    node: S::Node,
    preset: &PresetParams,
    extended: bool,
) -> Result<Candidates<S::Node>, S::Error> {
    let mut all = coder.partitions(node)?;
    let (w, h) = coder.block_log2(node)?;
    order_candidates(
        &mut all,
        if w > h {
            Partition::Vert
        } else {
            Partition::Horz
        },
    );
    if !extended {
        all.retain(|(partition, _)| extended_shape(*partition).is_none());
    }
    let min_log2 = u32::from(preset.min_block_log2.at(coder.context()));
    let max_log2 = u32::from(preset.max_block_log2);
    let mut fit_mask = 0u32;
    for (i, (partition, children)) in all.iter().enumerate() {
        let fits = if *partition == Partition::None {
            w.max(h) <= max_log2
        } else {
            let mut fits = true;
            for &child in children.iter().filter(|&&child| coder.in_frame(child)) {
                let (cw, ch) = coder.block_log2(child)?;
                fits &= cw.min(ch) >= min_log2;
            }
            fits
        };
        if fits {
            fit_mask |= 1u32 << i;
        }
    }
    if fit_mask != 0 && fit_mask != (1u32 << all.len()) - 1 {
        let mut idx = 0usize;
        all.retain(|_| {
            let keep = (fit_mask & (1u32 << idx)) != 0;
            idx += 1;
            keep
        });
    }
    Ok(all)
}

/// Puts `NONE` first, then `SPLIT`, then `halves_long_side`. Not generic over
/// the coder, so the coders share one copy of the sort.
fn order_candidates<N>(candidates: &mut Candidates<N>, halves_long_side: Partition) {
    crate::sort_small_by_key(candidates, |&(partition, _)| match partition {
        Partition::None => 0,
        Partition::Split => 1,
        _ if partition == halves_long_side => 2,
        _ => 3,
    });
}

/// The axis (`0` rows, `1` columns) of an extended shape, and whether it is
/// an uneven four-way shape.
fn extended_shape(partition: Partition) -> Option<(usize, bool)> {
    Some(match partition {
        Partition::Horz3 => (0, false),
        Partition::Vert3 => (1, false),
        Partition::Horz4A | Partition::Horz4B => (0, true),
        Partition::Vert4A | Partition::Vert4B => (1, true),
        _ => return None,
    })
}

/// Whether cost `j` is within `margin`/256 of `best`; `u8::MAX` accepts any
/// cost, and a missing cost passes only while nothing is coded yet.
fn within_margin(j: Option<u128>, best: Option<u128>, margin: u8) -> bool {
    match (j, best) {
        _ if margin == u8::MAX => true,
        (Some(j), Some(best)) => j * 256 <= best * (256 + u128::from(margin)),
        (_, None) => true,
        (None, Some(_)) => false,
    }
}
