// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! What the searches of one superblock share, and what each of them read from the others.
//!
//! A place gives the position of a search in the order of one thread. A search reads only what the
//! places before its own found.

use core::ops::Range;
use core::task::Poll;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::Result;
use super::leaf_reuse::{SearchedLeaves, SharedLeaves, usable};
use super::shape_guide::Guide;
use crate::encoder_syntax::{Block, PartitionNode, SyntaxSnapshot};
use crate::fast_md::ShapeCosts;
use crate::placed::Placed;
use crate::rd::Lambda;
use crate::rd::partition::{Candidates, Found, Levels, Memo, Seen, lower};
use crate::tile_writer::{LeafChoice, TileWriterError};
use crate::tx_choice::{SharedTypes, TypeLog};

/// The bits of a place for the child of a shape and for one level of the tree.
pub(super) const CHILD_BITS: u32 = 4;
pub(super) const LEVEL_BITS: u32 = CHILD_BITS + 4;

/// The limit of a shape that no cost and no budget ends.
pub(super) const NO_LIMIT: u128 = u128::MAX;

/// A node, the extended-shape mode and the chroma tree that it is in.
pub(super) type NodeKey = (PartitionNode, bool, u128);

/// What all searches of one superblock share.
pub(super) struct SharedSearch {
    pub(super) lambda: Lambda,
    pub(super) levels: Option<Levels>,
    /// What limits the shapes, or what a first search tells the next one.
    pub(super) guide: Arc<Guide>,
    /// The margin of a first search ([`ShapeCosts::new`]).
    pub(super) margin: Option<u8>,
    pub(super) types: Arc<SharedTypes>,
    /// What the visits of each node found, each with the place where it ended.
    pub(super) visits: Mutex<Placed<NodeKey, Arc<Seen>>>,
    pub(super) leaves: SharedLeaves,
    /// How many shapes were searched again.
    pub(super) repeated: AtomicUsize,
    pub(super) over: AtomicBool,
}

impl SharedSearch {
    /// Whether the first search before this one still runs.
    pub(super) fn is_early(&self) -> bool {
        self.margin.is_none() && !self.guide.has_ended()
    }

    /// What the last visit of a node before `place` found.
    pub(super) fn seen(&self, (node, place): Visit) -> Option<Arc<Seen>> {
        lock(&self.visits).last_before(place, node).cloned()
    }

    /// Drops what a search with the places `range` found.
    pub(super) fn drop_places(&self, range: &Range<u128>) {
        self.types.drop_places(range);
        lock(&self.visits).drop_places(range);
        self.leaves.drop_places(range);
    }
}

/// Locks `mutex`. No thread can panic in the middle of a change under one of these locks.
pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The shapes of one node that all start from one state.
pub(crate) struct Fork {
    pub(super) node: PartitionNode,
    pub(super) candidates: Candidates<PartitionNode>,
    pub(super) extended: bool,
    /// The budget of the node as its owner knows it.
    pub(super) budget: Option<u128>,
    /// The cost of the owner before the node, its place there and the shape that it searches.
    pub(super) spent: u128,
    pub(super) at: Place,
    pub(super) above: Option<Above>,
    pub(super) states: Mutex<Vec<ShapeState>>,
    pub(super) closed: AtomicBool,
}

/// The shape of a fork that a task searches.
#[derive(Clone)]
pub(super) struct Above {
    pub(super) fork: Arc<Fork>,
    pub(super) shape: usize,
}

impl PartialEq for Above {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.fork, &other.fork) && self.shape == other.shape
    }
}

/// The shape of each fork from `above` up, with the cost in it before a node that has `spent`
/// before it in the first one.
pub(super) fn levels(above: Option<&Above>, spent: u128) -> impl Iterator<Item = (&Above, u128)> {
    core::iter::successors(above.map(|at| (at, spent)), |(at, cost)| {
        let up = at.fork.above.as_ref()?;
        Some((up, cost.saturating_add(at.fork.spent)))
    })
}

/// The budget under which a search found no tree for a node.
pub(crate) struct Bound {
    /// The part that the search itself knew.
    pub(super) own: Option<u128>,
    /// The shape that the search was a task for, whose limits are the other parts, and the cost
    /// before the node in it.
    pub(super) above: Option<Above>,
    pub(super) spent: u128,
}

impl Bound {
    /// The bound of a search without other threads.
    pub(crate) const fn new(own: u128) -> Self {
        Self {
            own: Some(own),
            above: None,
            spent: 0,
        }
    }

    pub(crate) fn is_under(&self, budget: Option<u128>) -> bool {
        budget.is_none_or(|budget| self.own.is_some_and(|own| own < budget))
    }

    /// The budget, when all its parts are known.
    pub(super) fn value(&self) -> Option<u128> {
        let mut parts = levels(self.above.as_ref(), self.spent);
        parts.try_fold(self.own.unwrap_or(NO_LIMIT), |least, (at, before)| {
            let limit = at.fork.limit(at.shape)?;
            Some(least.min(limit.saturating_sub(before)))
        })
    }
}

/// Two searches can find one budget from other parts.
impl PartialEq for Bound {
    fn eq(&self, other: &Self) -> bool {
        (self.own, &self.above, self.spent) == (other.own, &other.above, other.spent)
            || self
                .value()
                .is_some_and(|value| other.value() == Some(value))
    }
}

#[derive(Default)]
pub(super) struct ShapeState {
    pub(super) stage: Stage,
    pub(super) cost: Option<u128>,
    pub(super) result: Option<Box<ShapeResult>>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Stage {
    #[default]
    Free,
    /// A task has it that no thread has started.
    Offered,
    Running,
    Done,
    /// The owner searches it after a task whose result does not stand.
    Repeated,
}

/// What a task found, and what it read from other searches.
pub(super) struct ShapeResult {
    pub(super) found: Found,
    /// The most that a later shape may cost.
    pub(super) cost: Option<u128>,
    pub(super) end: Option<SyntaxSnapshot>,
    pub(super) memo: Memo<PartitionNode>,
    pub(super) leaves: SearchedLeaves,
    pub(super) types: Option<TypeLog>,
    pub(super) costs: ShapeCosts,
    pub(super) reads: Reads,
}

#[derive(Default)]
pub(super) struct Reads {
    pub(super) visits: Vec<(Visit, Option<Arc<Seen>>)>,
    pub(super) leaves: Vec<(Block, u128, Option<LeafChoice>)>,
    /// What the task took of the limit of each fork above, from the nearest one.
    pub(super) limits: Vec<Limit>,
    /// The shapes whose limits decided about a [`Bound`].
    pub(super) settled: Vec<(Above, u128)>,
}

impl Reads {
    /// Whether no limit that decided about a [`Bound`] is known to be another one now. The search
    /// of its fork takes the result only when it is known.
    pub(super) fn settled_stand(&self) -> bool {
        self.settled.iter().all(|(at, limit)| {
            let now = at.fork.limit(at.shape);
            now.is_none_or(|now| now == *limit)
        })
    }
}

/// What a task took of the cost that ends a shape.
#[derive(Clone, Copy, Default)]
pub(super) struct Limit {
    /// The largest cost under the limit and the smallest one that is not.
    pub(super) under: Option<u128>,
    pub(super) over: Option<u128>,
}

impl Limit {
    pub(super) fn holds(&self, limit: Option<u128>) -> bool {
        let under = |cost: u128| limit.is_none_or(|limit| cost < limit);
        self.under.is_none_or(under) && !self.over.is_some_and(under)
    }

    /// Adds what another task took.
    pub(super) fn merge(&mut self, other: &Self) {
        self.under = self.under.max(other.under);
        self.over = lower(self.over, other.over);
    }
}

impl Fork {
    /// The shapes `candidates` of the current node of `own` in the extended mode and under the
    /// budget of `limits`.
    pub(super) fn new(
        node: PartitionNode,
        candidates: Candidates<PartitionNode>,
        (extended, budget): (bool, Option<u128>),
        own: &ShapeSearch,
    ) -> Self {
        let states = candidates.iter().map(|_| ShapeState::default()).collect();
        Self {
            node,
            candidates,
            extended,
            budget,
            spent: own.spent,
            at: own.at,
            above: own.above.clone(),
            states: Mutex::new(states),
            closed: AtomicBool::new(false),
        }
    }

    pub(super) fn area(&self) -> usize {
        let (w, h) = self.node.dimensions().unwrap_or_default();
        w * h
    }

    /// Whether `spent` is under the budget of the node and the known costs of the shapes before
    /// `shape`.
    pub(super) fn affords(&self, shape: usize, spent: u128) -> bool {
        self.budget.is_none_or(|budget| spent < budget)
            && lock(&self.states)[..shape]
                .iter()
                .all(|state| state.cost.is_none_or(|cost| spent < cost))
    }

    pub(super) fn ended(&self, shape: usize) -> bool {
        lock(&self.states)[shape].stage == Stage::Done
    }

    /// The limit of `shape`, [`NO_LIMIT`] without one; `None` before all shapes before it end.
    pub(super) fn limit(&self, shape: usize) -> Option<u128> {
        let states = lock(&self.states);
        let before = &states[..shape];
        before.iter().all(|at| at.stage == Stage::Done).then(|| {
            let costs = before.iter().filter_map(|at| at.cost);
            costs.chain(self.budget).min().unwrap_or(NO_LIMIT)
        })
    }

    /// The first shape before `shape` that reaches `node` and has not ended.
    pub(super) fn first_visit(&self, node: PartitionNode, shape: usize) -> Option<usize> {
        let states = lock(&self.states);
        (0..shape).find(|&at| {
            let children = &self.candidates[at].1;
            states[at].stage != Stage::Done && children.iter().any(|&child| inside(node, child))
        })
    }

    /// Ends `shape` with its `cost`; returns its stage before.
    pub(super) fn end_shape(&self, shape: usize, cost: Option<u128>) -> Stage {
        let state = &mut lock(&self.states)[shape];
        state.cost = cost;
        core::mem::replace(&mut state.stage, Stage::Done)
    }

    pub(super) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    /// Ends the tasks of the fork. Drops what those found whose results the owner did not take:
    /// one thread would not have searched these shapes, or not like that.
    pub(super) fn close(&self, shared: &SharedSearch) {
        self.closed.store(true, Ordering::Relaxed);
        for (shape, state) in lock(&self.states).iter_mut().enumerate() {
            let ran = matches!(state.stage, Stage::Running | Stage::Repeated);
            if state.result.take().is_some() || ran {
                shared.drop_places(&self.at.places(shape));
            }
        }
    }
}

/// Whether the block of `node` is in that of `outer`.
pub(super) fn inside(node: PartitionNode, outer: PartitionNode) -> bool {
    let end = |at: PartitionNode| {
        let (w, h) = at.dimensions().unwrap_or_default();
        (at.row4() + h / 4, at.col4() + w / 4)
    };
    let (from, to) = (end(outer), end(node));
    outer.row4() <= node.row4() && outer.col4() <= node.col4() && to.0 <= from.0 && to.1 <= from.1
}

/// A node and the place that visits it.
pub(super) type Visit = (NodeKey, u128);

/// What a search waits for.
#[derive(Clone)]
pub(super) enum Need {
    /// The end of a shape.
    Shape(Above),
    /// The end of all shapes before one.
    Before(Above),
    /// The end of a shape or a tree of the node.
    Tree(Box<(Above, Visit, Arc<SharedSearch>)>),
    /// The first search of the block of the node.
    Guide(Arc<Guide>, PartitionNode),
}

impl Need {
    pub(super) fn above(&self) -> Option<&Above> {
        match self {
            Self::Shape(at) | Self::Before(at) => Some(at),
            Self::Tree(tree) => Some(&tree.0),
            Self::Guide(..) => None,
        }
    }

    pub(super) fn met(&self) -> bool {
        self.above().is_some_and(|at| at.fork.is_closed())
            || match self {
                Self::Shape(Above { fork, shape }) => fork.ended(*shape),
                Self::Before(Above { fork, shape }) => fork.limit(*shape).is_some(),
                Self::Tree(tree) => {
                    tree.0.fork.ended(tree.0.shape)
                        || matches!(tree.2.seen(tree.1).as_deref(), Some(Seen::Tree(_)))
                }
                Self::Guide(guide, node) => guide.knows(*node),
            }
    }
}

/// What a suspended search waits for, and what the search needs whose thread runs this one.
#[derive(Default)]
pub(super) struct Link {
    pub(super) need: Mutex<Option<Need>>,
    pub(super) host: Mutex<Option<Need>>,
}

/// The place of a search in the order of one thread.
#[derive(Clone, Copy, Default)]
pub(super) struct Place {
    /// The shape and the child at each level from the highest bits.
    pub(super) order: u128,
    pub(super) depth: u32,
    /// The place of the chroma tree that the node is in, 0 in a tree with luma.
    pub(super) chroma: u128,
}

impl Place {
    /// The place of the child `child` of a shape of this node; `None` below the last level.
    pub(super) fn child(self, shape: usize, child: usize) -> Option<(u128, u32)> {
        let shift = u128::BITS.checked_sub(LEVEL_BITS * (self.depth + 1))?;
        let above = u128::MAX.checked_shl(shift + LEVEL_BITS).unwrap_or(0);
        let digit = (shape << CHILD_BITS | child) as u128;
        Some((self.order & above | digit << shift, shift))
    }

    /// The places in a shape of this node.
    pub(super) fn places(self, shape: usize) -> Range<u128> {
        self.child(shape, 0).map_or(0..0, |(from, shift)| {
            from..from.saturating_add(1 << (shift + CHILD_BITS))
        })
    }
}

/// One search among those of its superblock.
pub(crate) struct ShapeSearch {
    pub(super) shared: Arc<SharedSearch>,
    /// The shape that a task searches.
    pub(super) above: Option<Above>,
    pub(super) at: Place,
    /// The cost before the current node.
    pub(super) spent: u128,
    /// The place and the cost of the nodes above.
    pub(super) outer: Vec<(Place, u128)>,
    /// The forks of the nodes above.
    pub(super) forks: Vec<Arc<Fork>>,
    /// The fork of the superblock, when a task began with it before the end of the first search.
    pub(super) begun: Option<Arc<Fork>>,
    /// How many repeated shapes the search is in, and how many it knows.
    pub(super) repeats: usize,
    pub(super) repeated: usize,
    /// Whether another search changed what this one read.
    pub(super) stale: bool,
    pub(super) reads: Reads,
    pub(super) link: Arc<Link>,
}

impl ShapeSearch {
    /// The search of a superblock itself, or of a task for the shape `above`; with `repeats`, after
    /// it was stale.
    pub(super) fn new(
        shared: Arc<SharedSearch>,
        above: Option<&Above>,
        link: Arc<Link>,
        repeats: usize,
    ) -> Self {
        let mut own = Self {
            repeated: shared.repeated.load(Ordering::Acquire),
            shared,
            above: above.cloned(),
            at: above.map_or_else(Place::default, |above| above.fork.at),
            spent: 0,
            outer: Vec::new(),
            forks: Vec::new(),
            begun: None,
            repeats,
            stale: false,
            reads: Reads::default(),
            link,
        };
        own.reads.limits = own.above().map(|_| Limit::default()).collect();
        own
    }

    /// Whether the visits of the current node before this task count: a chroma tree starts without
    /// any.
    pub(super) fn reads_outside(&self) -> bool {
        let above = self.above.as_ref();
        above.is_some_and(|above| above.fork.at.chroma == self.at.chroma)
    }

    /// Whether what this search read from others stands, where they searched that again. What an
    /// earlier search can still find does not count yet.
    pub(super) fn reads_stand(&mut self, reuse: u8) -> bool {
        let repeated = self.shared.repeated.load(Ordering::Acquire);
        if core::mem::replace(&mut self.repeated, repeated) == repeated {
            return true;
        }
        let (shared, reads) = (&self.shared, &self.reads);
        let mut visits = reads.visits.iter();
        let mut leaves = reads.leaves.iter();
        reads.settled_stand()
            && visits.all(|(visit, seen)| match shared.seen(*visit) {
                None if seen.is_some() => self.first_visit(visit).is_some(),
                now => *seen == now,
            })
            && leaves.all(|(leaf, place, choice)| {
                let now = shared.leaves.choice(*leaf, *place);
                now.is_none_or(|now| *choice == usable(now, reuse))
            })
    }

    /// The first shape before this search that can still make the visit before `visit`.
    pub(super) fn first_visit(&self, &((node, _, chroma), _): &Visit) -> Option<Above> {
        let mut above = self.above().filter(|at| at.fork.at.chroma == chroma);
        above.find_map(|at| {
            let shape = at.fork.first_visit(node, at.shape)?;
            let fork = Arc::clone(&at.fork);
            Some(Above { fork, shape })
        })
    }

    pub(super) fn above(&self) -> impl Iterator<Item = &Above> {
        core::iter::successors(self.above.as_ref(), |at| at.fork.above.as_ref())
    }

    /// Whether no search takes the result of this one any more.
    pub(super) fn useless(&self) -> bool {
        self.shared.over.load(Ordering::Relaxed)
            || self.above().zip(&self.reads.limits).any(|(at, limit)| {
                let fails = |cost| !at.fork.affords(at.shape, cost);
                at.fork.is_closed() || limit.under.is_some_and(fails)
            })
    }

    pub(super) fn wait<T>(&self, need: Need) -> Poll<Result<T>> {
        if self.useless() {
            return Poll::Ready(Err(TileWriterError::Cancelled));
        }
        *lock(&self.link.need) = Some(need);
        Poll::Pending
    }
}

impl Drop for ShapeSearch {
    fn drop(&mut self) {
        for fork in self.forks.iter().chain(&self.begun) {
            fork.close(&self.shared);
        }
    }
}
