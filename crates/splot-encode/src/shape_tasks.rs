// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Searches of partition shapes on other threads.
//!
//! The shapes of a node all start from one state. While the search is in one of them, an idle
//! thread searches a later one on its own facade. Such a task waits where it needs what an earlier
//! shape finds: a tree of a node that both reach, or the cost that ends the task. It notes what it
//! read from other searches, and the owner of the node takes its result only when all of that
//! still stands. So each search decides as in one thread. The owner searches a shape again when what
//! its task read does not stand.

use core::pin::Pin;
use core::task::{Context, Poll, Waker};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering, fence};
use std::sync::{Arc, Mutex};

use super::leaf_reuse::{SearchedLeaves, SharedLeaves, usable};
use super::par_md::{TrialWorker, TrialWorkers};
use super::shape_guide::Guide;
use super::shape_search::{
    Above, Bound, Fork, Link, NO_LIMIT, Need, Place, ShapeResult, ShapeSearch, SharedSearch, Stage,
    Visit, levels, lock,
};
use super::{Result, TrialCoder, TrialScratch, replays};
use crate::encoder_syntax::{IntraTileSyntax, Partition, PartitionNode, SyntaxSnapshot};
use crate::fast_hash::FastMap;
use crate::fast_md::{FastPartitionCoder, ShapeCosts};
use crate::intra_frame::SourceResidualCoder;
use crate::preset::PresetParams;
use crate::rd::Lambda;
use crate::rd::partition::{
    AtShape, CHROMA_TREE, Candidates, Joined, Levels, Memo, PartitionSearch, Seen, ShapeHooks,
    alone, lower, search_split,
};
use crate::tile_writer::TileWriterError;
use crate::tx_choice::TypeMemo;

/// A task that waits for a thread or for another search.
pub(super) struct Task<'a> {
    at: Above,
    shared: Arc<SharedSearch>,
    link: Arc<Link>,
    work: Work<'a>,
}

enum Work<'a> {
    Offered(Box<Offer<'a>>),
    Started(Pin<Box<dyn Future<Output = ()> + Send + 'a>>),
}

/// The facade and the state for a task.
struct Offer<'a> {
    worker: Box<TrialWorker<'a>>,
    start: SyntaxSnapshot,
    luma: FastMap<u64, Partition>,
}

impl Task<'_> {
    /// Searches that began before the end of the first search last, then larger nodes first, then
    /// in the order of the search.
    fn rank(&self) -> (bool, usize, core::cmp::Reverse<u128>) {
        let fork = &self.at.fork;
        let order = core::cmp::Reverse(fork.at.order);
        (!self.shared.is_early(), fork.area(), order)
    }
}

impl<'a> TrialWorkers<'a> {
    /// Whether a thread stays without a task when another one takes the next.
    fn lacks_tasks(&self) -> bool {
        self.pool.idle() > self.ready.0.load(Ordering::Relaxed) + 1
    }

    /// How many shapes of `fork` to offer: each thread that gets free finds a task of its size.
    fn wanted(&self, fork: &Fork, shared: &SharedSearch) -> usize {
        let ready = lock(&self.ready.1);
        let own = (!shared.is_early(), fork.area());
        let large = ready.iter().map(Task::rank);
        let large = large.filter(|&(certain, area, _)| (certain, area) >= own);
        self.pool.threads().get().saturating_sub(large.count())
    }

    /// The preset of a first search.
    fn guide_of(&self, shared: &SharedSearch) -> Option<&'a PresetParams> {
        let guide = self.guide.as_ref().filter(|_| shared.margin.is_some());
        guide.map(|guide| guide.preset)
    }

    fn make_ready(&self, task: Task<'a>) {
        let mut ready = lock(&self.ready.1);
        ready.push(task);
        self.ready.0.store(ready.len(), Ordering::Relaxed);
        drop(ready);
        if let Some(tasks) = self.tasks.get() {
            tasks.push();
        }
    }

    fn take_ready(&self, best: impl Fn(&[Task<'a>]) -> Option<usize>) -> Option<Task<'a>> {
        let mut ready = lock(&self.ready.1);
        let at = best(&ready)?;
        let task = ready.swap_remove(at);
        self.ready.0.store(ready.len(), Ordering::Relaxed);
        Some(task)
    }

    /// Suspends `task` until its need is met.
    fn park(&self, task: Task<'a>, need: Need) {
        self.parked.0.fetch_add(1, Ordering::Relaxed);
        fence(Ordering::SeqCst);
        let mut parked = lock(&self.parked.1);
        if !need.met() && !task.shared.over.load(Ordering::Relaxed) {
            parked.push((need, task));
            return;
        }
        drop(parked);
        self.parked.0.fetch_sub(1, Ordering::Relaxed);
        self.make_ready(task);
    }

    /// Lets the tasks go on whose need `changed` names and is met.
    fn wake(&self, changed: impl Fn(&Need, &Task<'a>) -> bool) {
        self.pool.wake_waiting();
        if self.parked.0.load(Ordering::Relaxed) == 0 {
            return;
        }
        let mut parked = lock(&self.parked.1);
        let woken: Vec<_> = parked
            .extract_if(.., |(need, task)| changed(need, task))
            .collect();
        drop(parked);
        self.parked.0.fetch_sub(woken.len(), Ordering::Relaxed);
        for (_, task) in woken {
            self.make_ready(task);
        }
    }

    fn wake_fork(&self, fork: &Fork) {
        let of_fork = |at: &Above| core::ptr::eq(Arc::as_ptr(&at.fork), fork);
        self.wake(|need, _| need.above().is_some_and(of_fork) && need.met());
    }

    /// Runs the first ready task, for the search on this thread that waits for `host`.
    pub(super) fn run_next(self: &Arc<Self>, host: Option<&Need>) -> bool {
        let first = |ready: &[Task<'a>]| (0..ready.len()).max_by_key(|&at| ready[at].rank());
        let Some(mut task) = self.take_ready(first) else {
            return false;
        };
        let mut search = match task.work {
            Work::Started(search) => search,
            Work::Offered(offer) => {
                let Above { fork, shape } = &task.at;
                let stage = &mut lock(&fork.states)[*shape].stage;
                if *stage != Stage::Offered {
                    self.put(offer.worker);
                    return true;
                }
                *stage = Stage::Running;
                let own = (Arc::clone(&task.shared), Arc::clone(&task.link));
                Box::pin(search_shape(Arc::clone(self), task.at.clone(), own, *offer))
            }
        };
        *lock(&task.link.host) = host.cloned();
        let mut context = Context::from_waker(Waker::noop());
        if search.as_mut().poll(&mut context).is_pending() {
            let need = lock(&task.link.need).take();
            task.work = Work::Started(search);
            match need {
                Some(need) => self.park(task, need),
                None => self.make_ready(task),
            }
        }
        true
    }

    /// Runs the `search` of a superblock and other tasks where it waits for one.
    fn drive<T>(self: &Arc<Self>, link: &Link, search: impl Future<Output = T>) -> T {
        let mut search = core::pin::pin!(search);
        let mut context = Context::from_waker(Waker::noop());
        loop {
            if let Poll::Ready(found) = search.as_mut().poll(&mut context) {
                return found;
            }
            let need = lock(&link.need).take();
            while let Some(need) = need.as_ref().filter(|need| !need.met()) {
                if !self.run_next(Some(need)) {
                    let ready = || self.ready.0.load(Ordering::Relaxed) > 0;
                    self.pool.help_urgent_until(|| need.met() || ready());
                }
            }
        }
    }

    /// Ends all tasks of a superblock whose search is done.
    fn end(&self, shared: &Arc<SharedSearch>) {
        shared.over.store(true, Ordering::Relaxed);
        self.wake(|_, task| Arc::ptr_eq(&task.shared, shared));
        let own = |task: &Task<'a>| Arc::ptr_eq(&task.shared, shared);
        while let Some(task) = self.take_ready(|ready| ready.iter().position(own)) {
            if let Work::Offered(offer) = task.work {
                self.put(offer.worker);
            }
        }
    }
}

/// The threads that take part in the search of a superblock, and what that search waits for.
pub(crate) struct Helped<'a>(Arc<TrialWorkers<'a>>, Arc<Link>);

/// Runs `search` with the threads of `helped`, or alone.
pub(crate) fn run_search<T>(helped: Option<&Helped<'_>>, search: impl Future<Output = T>) -> T {
    match helped {
        Some(Helped(workers, link)) => workers.drive(link, search),
        None => alone(search),
    }
}

/// Searches a shape on the facade of `offer` and leaves the result in its fork.
async fn search_shape<'a>(
    workers: Arc<TrialWorkers<'a>>,
    above: Above,
    (shared, link): (Arc<SharedSearch>, Arc<Link>),
    offer: Offer<'a>,
) {
    let Offer {
        mut worker,
        start,
        luma,
    } = offer;
    let mut ending = Ending {
        workers: Arc::clone(&workers),
        at: above.clone(),
        result: None,
    };
    let sources = workers.take_sources(&mut worker);
    let (syntax, coder) = worker.parts(workers.guide_of(&shared));
    coder.workers = Some(Arc::clone(&workers));
    let (lambda, inputs) = (shared.lambda, workers.inputs);
    let own = (&above, &shared, &link);
    let result = match (sources, shared.margin, &workers.guide) {
        (Err(error), ..) => Err(error),
        (_, Some(margin), Some(guide)) => {
            let mut costs = ShapeCosts::new(margin);
            let mut trial =
                FastPartitionCoder::new(syntax, coder, (guide, lambda), Some(&mut costs));
            trial.luma_tree = luma;
            let result = search_again(&mut trial, own, (&workers, guide.preset), &start).await;
            result.map(|mut result| {
                result.costs = costs;
                result
            })
        }
        _ if inputs.level > 0 => {
            let mut trial = FastPartitionCoder::new(syntax, coder, (inputs, lambda), None);
            trial.luma_tree = luma;
            search_again(&mut trial, own, (&workers, inputs.preset), &start).await
        }
        _ => {
            let scratch = TrialScratch {
                luma,
                ..TrialScratch::default()
            };
            let (preset, motion) = (inputs.preset, inputs.motion);
            let mut trial =
                TrialCoder::with_scratch(syntax, coder, preset, lambda, motion, scratch);
            trial.reference_intra = inputs.reference_intra;
            trial.guide = Arc::clone(&shared.guide);
            search_again(&mut trial, own, (&workers, preset), &start).await
        }
    };
    coder.workers = None;
    if worker.syntax.restore(&start).is_ok() {
        workers.put(worker);
    }
    ending.result = result.ok();
}

/// Ends the shape of a task when that ends in any way, so no search waits for a task that is gone.
struct Ending<'a> {
    workers: Arc<TrialWorkers<'a>>,
    at: Above,
    result: Option<Box<ShapeResult>>,
}

impl Drop for Ending<'_> {
    fn drop(&mut self) {
        let Above { fork, shape } = &self.at;
        let mut states = lock(&fork.states);
        let state = &mut states[*shape];
        state.stage = Stage::Done;
        if !fork.is_closed() {
            state.cost = self.result.as_ref().and_then(|result| result.cost);
            state.result = self.result.take();
        }
        drop(states);
        self.workers.wake_fork(fork);
    }
}

/// Searches the shape `above` from `start`, once more each time that another search changed what
/// this one read.
async fn search_again<'a>(
    trial: &mut dyn SharesShapes<'a>,
    (above, shared, link): (&Above, &Arc<SharedSearch>, &Arc<Link>),
    (workers, preset): (&TrialWorkers<'a>, &PresetParams),
    start: &SyntaxSnapshot,
) -> Result<Box<ShapeResult>> {
    let Above { fork, shape } = above;
    let (partition, children) = &fork.candidates[*shape];
    let places = fork.at.places(*shape);
    let mut memo = Memo::default();
    let mut repeats = 0;
    let found = loop {
        let parts = trial.parts();
        let own = ShapeSearch::new(Arc::clone(shared), Some(above), Arc::clone(link), repeats);
        *parts.search = Some(own);
        if let Some(types) = &mut parts.coder.types {
            *types = TypeMemo::for_task(Arc::clone(&shared.types), places.start);
        }
        let found = search_split(
            trial,
            (fork.node, *partition, children),
            (preset, shared.lambda),
            (&mut memo, shared.levels.as_ref()),
            (fork.extended, None),
            None,
            (Some(start), *shape),
        )
        .await;
        let Err(error) = found else {
            break found?;
        };
        let parts = trial.parts();
        let stale = parts.search.take().is_some_and(|own| own.stale);
        shared.drop_places(&places);
        workers.wake(|need, _| need.met());
        if !stale {
            return Err(error);
        }
        memo.clear();
        parts.leaves.clear();
        if let Some(costs) = parts.costs {
            costs.clear();
        }
        repeats = 1;
        parts.syntax.restore(start)?;
    };
    if repeats > 0 {
        shared.repeated.fetch_add(1, Ordering::Release);
    }
    let cost = found.as_ref().map(|(_, cost)| cost.cost(shared.lambda));
    let cost = cost.map(|cost| trial.slack(cost));
    let parts = trial.parts();
    let end = match &found {
        Some(_) => Some(parts.syntax.snapshot_since(start, fork.node)?),
        None => None,
    };
    let mut own = parts.search.take();
    let reads = own.as_mut().map(|own| core::mem::take(&mut own.reads));
    Ok(Box::new(ShapeResult {
        found,
        cost,
        end,
        memo,
        leaves: core::mem::take(parts.leaves),
        types: parts.coder.types.as_mut().map(TypeMemo::take_log),
        costs: ShapeCosts::default(),
        reads: reads.unwrap_or_default(),
    }))
}

/// A search that shares its shapes with other threads.
pub(crate) trait SharesShapes<'b>:
    PartitionSearch<Node = PartitionNode, Saved = SyntaxSnapshot, Error = TileWriterError> + Send
{
    fn parts(&mut self) -> ShapeParts<'_, 'b>;
}

/// What a search shares with other threads.
pub(crate) struct ShapeParts<'t, 'b> {
    pub(crate) syntax: &'t mut IntraTileSyntax,
    pub(crate) coder: &'t mut SourceResidualCoder<'b>,
    pub(crate) leaves: &'t mut SearchedLeaves,
    /// The luma tree under a chroma tree.
    pub(crate) luma: &'t FastMap<u64, Partition>,
    /// The costs of the shapes that a first search keeps.
    pub(crate) costs: Option<&'t mut ShapeCosts>,
    /// Which choices the search codes again, as `preset.leaf_reuse`.
    pub(crate) reuse: u8,
    /// The least area of a node that always offers its shapes. The trials of a smaller one take
    /// less time than a task, so it offers them only while threads lack tasks.
    pub(crate) least: usize,
    pub(crate) search: &'t mut Option<ShapeSearch>,
}

impl<'b> ShapeParts<'_, 'b> {
    /// Lets other threads take part in the search of a superblock, which [`run_search`] then runs,
    /// when that decides as in one thread: each leaf reads only the state before it, the types and
    /// the known choice of its block, and each shape one limit. `guide` limits the shapes; a first
    /// search with a `margin` ([`ShapeCosts::new`]) tells it what it found.
    pub(crate) fn share_search(
        &mut self,
        preset: &PresetParams,
        (lambda, levels): (Lambda, Option<&Levels>),
        (guide, margin): (Arc<Guide>, Option<u8>),
    ) -> Option<Helped<'b>> {
        let context = self.coder.context;
        let alike = !preset.partition_early_exit.at(context)
            && preset.fast_partition.at(context) == 0
            && preset.ext_partitions == 0
            && self.coder.trace.is_none();
        let workers = self.coder.workers.clone().filter(|_| alike)?;
        let (link, shared) = (
            Arc::<Link>::default(),
            SharedSearch {
                lambda,
                levels: levels.cloned(),
                guide,
                margin,
                types: Arc::default(),
                visits: Mutex::default(),
                leaves: SharedLeaves::default(),
                repeated: AtomicUsize::new(0),
                over: AtomicBool::new(false),
            },
        );
        if let Some(types) = &mut self.coder.types {
            types.share(&shared.types, 0);
        }
        let own = ShapeSearch::new(Arc::new(shared), None, Arc::clone(&link), 0);
        *self.search = Some(own);
        Some(Helped(workers, link))
    }

    /// Ends the search of a superblock.
    pub(crate) fn end_tasks(&mut self) {
        if let (Some(own), Some(workers)) = (self.search.take(), &self.coder.workers) {
            workers.end(&own.shared);
        }
    }

    /// Offers the first split of the superblock `node` with the shapes `candidates`, which start
    /// from `start`, before the first search has ended.
    pub(super) fn begin(
        &mut self,
        node: PartitionNode,
        candidates: Candidates<PartitionNode>,
        start: &SyntaxSnapshot,
    ) -> Result<()> {
        let splits = |(shape, _): &(Partition, _)| *shape != Partition::None;
        let first = candidates.iter().position(splits);
        let first = first.filter(|_| self.syntax.can_share(start));
        let (Some(first), Some(own)) = (first, &mut *self.search) else {
            return Ok(());
        };
        own.shared.guide.expect(node, &candidates[first]);
        let fork = Arc::new(Fork::new(node, candidates, (true, None), own));
        own.begun = Some(Arc::clone(&fork));
        self.offer_shapes((&fork, first), start, Some(1))
    }

    /// The fork that [`Self::begin`] made, after the first search and without the shapes that this
    /// one does not admit.
    fn take_begun(&mut self) -> Option<Arc<Fork>> {
        let own = self.search.as_mut()?;
        let begun = own.begun.take()?;
        for (state, (shape, _)) in lock(&begun.states).iter_mut().zip(&begun.candidates) {
            if !own.shared.guide.admits(begun.node, *shape) {
                state.stage = Stage::Done;
            }
        }
        if let Some(workers) = &self.coder.workers {
            workers.wake(|need, _| need.met());
        }
        Some(begun)
    }

    /// The fork for the shapes `candidates` of `node`, when other threads can search them.
    fn new_fork(
        &mut self,
        node: PartitionNode,
        candidates: &Candidates<PartitionNode>,
        start: &SyntaxSnapshot,
        limits: (bool, Option<u128>),
    ) -> Result<Option<Arc<Fork>>> {
        let (Some(own), Some(workers)) = (&self.search, &self.coder.workers) else {
            return Ok(None);
        };
        if own.repeats > 0 {
            let start = self.syntax.state_id()?;
            if own.shared.leaves.has(start, node) {
                return Ok(None);
            }
        }
        let (w, h) = node.dimensions()?;
        let later = candidates.iter().skip(1);
        if later.len() == 0
            || w * h < self.least && !workers.lacks_tasks()
            || later.clone().any(|(shape, _)| *shape == Partition::None)
            || !self.syntax.can_share(start)
        {
            return Ok(None);
        }
        let candidates = candidates.clone();
        Ok(Some(Arc::new(Fork::new(node, candidates, limits, own))))
    }

    fn fork(
        &mut self,
        node: PartitionNode,
        candidates: &Candidates<PartitionNode>,
        start: &SyntaxSnapshot,
        limits: (bool, Option<u128>),
    ) -> Result<Option<Arc<Fork>>> {
        let fork = match self.take_begun() {
            None => self.new_fork(node, candidates, start, limits)?,
            begun => begun,
        };
        if let Some(fork) = &fork {
            self.offer_shapes((fork, 1), start, None)?;
        }
        if let Some(own) = self.search {
            own.forks.extend(fork.clone());
        }
        Ok(fork)
    }

    /// Offers `most` of the free shapes from `first` on to other threads, or as many as get free.
    fn offer_shapes(
        &mut self,
        (fork, first): AtShape<'_>,
        start: &SyntaxSnapshot,
        most: Option<usize>,
    ) -> Result<()> {
        let (Some(own), Some(workers)) = (&self.search, self.coder.workers.clone()) else {
            return Ok(());
        };
        let wanted = most.unwrap_or_else(|| workers.wanted(fork, &own.shared));
        let mut free = Vec::new();
        if wanted > 0 {
            let mut states = lock(&fork.states);
            let later = states.iter_mut().enumerate().skip(first);
            let later = later.filter(|(_, state)| state.stage == Stage::Free);
            free.extend(later.take(wanted).map(|(shape, state)| {
                state.stage = Stage::Offered;
                shape
            }));
        }
        if free.is_empty() {
            return Ok(());
        }
        let state = self.syntax.search_state(start)?;
        for shape in free {
            let (mut worker, start) = workers.take_at(&state)?;
            let (_, coder) = worker.parts(workers.guide_of(&own.shared));
            coder.follow(self.coder);
            coder.types = self.coder.types.as_ref().map(|_| TypeMemo::default());
            workers.make_ready(Task {
                at: Above {
                    fork: Arc::clone(fork),
                    shape,
                },
                shared: Arc::clone(&own.shared),
                link: Arc::default(),
                work: Work::Offered(Box::new(Offer {
                    worker,
                    start,
                    luma: self.luma.clone(),
                })),
            });
        }
        Ok(())
    }

    fn join(
        &mut self,
        at: AtShape<'_>,
        start: &SyntaxSnapshot,
        bound: Option<u128>,
        memo: &mut Memo<PartitionNode>,
    ) -> Poll<Result<Joined<SyntaxSnapshot>>> {
        self.check_reads()?;
        let (fork, shape) = at;
        let later = (fork, shape + 1);
        let mut states = lock(&fork.states);
        let state = &mut states[shape];
        let (stage, result) = (state.stage, state.result.take());
        if stage == Stage::Offered {
            state.stage = Stage::Free;
        }
        drop(states);
        match stage {
            Stage::Running => {
                self.offer_shapes(later, start, Some(usize::MAX))?;
                let above = Above {
                    fork: Arc::clone(fork),
                    shape,
                };
                if let Some(own) = &self.search {
                    return own.wait(Need::Shape(above));
                }
            }
            Stage::Offered => {
                if let Some(workers) = &self.coder.workers {
                    let same = |task: &Task<'b>| {
                        Arc::ptr_eq(&task.at.fork, fork) && task.at.shape == shape
                    };
                    let task = workers.take_ready(|ready| ready.iter().position(same));
                    if let Some(Work::Offered(offer)) = task.map(|task| task.work) {
                        workers.put(offer.worker);
                    }
                }
            }
            Stage::Done => {
                if let Some(result) = result
                    && self.adopt_reads(&result, bound, memo)?
                {
                    let end = result.end.map(|end| self.syntax.adopt_end(&end));
                    return Poll::Ready(Ok(Some((result.found, end))));
                }
                if let Some(own) = self.search {
                    own.shared.drop_places(&fork.at.places(shape));
                    own.repeats += 1;
                }
                lock(&fork.states)[shape].stage = Stage::Repeated;
            }
            Stage::Free | Stage::Repeated => {}
        }
        self.offer_shapes(later, start, None)?;
        Poll::Ready(Ok(None))
    }

    /// Takes over what the task of `result` read and wrote, if all that it read stands.
    fn adopt_reads(
        &mut self,
        result: &ShapeResult,
        bound: Option<u128>,
        memo: &mut Memo<PartitionNode>,
    ) -> Result<bool> {
        let reuse = self.reuse;
        let own_leaves = &self.leaves;
        let Some(own) = self.search else {
            return Ok(false);
        };
        let (task, outside) = (own.above.is_some(), own.reads_outside());
        let reads = &result.reads;
        let [limit, above @ ..] = &*reads.limits else {
            return Ok(false);
        };
        let visits = reads.visits.iter().all(|(((node, extended, _), _), seen)| {
            memo.get(&(*node, *extended))
                .map_or(outside || seen.is_none(), |own| seen.as_ref() == Some(own))
        });
        let leaves = reads.leaves.iter().all(|(leaf, _, choice)| {
            let known = own_leaves.get(leaf).map(|choice| usable(*choice, reuse));
            known.map_or(task || choice.is_none(), |known| *choice == known)
        });
        if !limit.holds(bound) || !reads.settled_stand() || !visits || !leaves {
            return Ok(false);
        }
        if let (Some(types), Some(log)) = (&mut self.coder.types, &result.types)
            && !types.merge(log, false)?
        {
            return Ok(false);
        }
        for (own, above) in own.reads.limits.iter_mut().zip(above) {
            own.merge(above);
        }
        if task {
            own.reads.settled.extend(reads.settled.iter().cloned());
            if outside {
                let new =
                    |((node, extended, _), _): &Visit| !memo.contains_key(&(*node, *extended));
                let visits = reads.visits.iter().filter(|(visit, _)| new(visit));
                own.reads.visits.extend(visits.cloned());
            }
            let new = reads.leaves.iter();
            let new = new.filter(|(leaf, ..)| !self.leaves.contains_key(leaf));
            own.reads.leaves.extend(new.copied());
        }
        memo.extend(result.memo.iter().map(|(at, seen)| (*at, Arc::clone(seen))));
        if let Some(costs) = &mut self.costs {
            costs.extend(&result.costs);
        }
        self.leaves.extend(&result.leaves);
        Ok(true)
    }

    fn end_shape(&mut self, (fork, shape): AtShape<'_>, cost: Option<u128>) {
        let repeated = fork.end_shape(shape, cost) == Stage::Repeated;
        if let Some(own) = self.search.as_mut().filter(|_| repeated) {
            own.repeats -= 1;
            own.shared.repeated.fetch_add(1, Ordering::Release);
        }
        if let Some(workers) = &self.coder.workers {
            workers.wake_fork(fork);
        }
    }

    fn close(&mut self, fork: &Fork) {
        if let Some(own) = self.search {
            own.forks.pop();
            fork.close(&own.shared);
        }
        if let Some(workers) = &self.coder.workers {
            workers.wake_fork(fork);
        }
    }

    fn enter(&mut self, shape: usize, child: usize, spent: u128) {
        let Some(own) = self.search else {
            return;
        };
        own.outer.push((own.at, own.spent));
        if let Some((order, _)) = own.at.child(shape, child) {
            own.at.order = order;
        }
        own.at.depth += 1;
        own.spent = own.spent.saturating_add(spent);
        if child == CHROMA_TREE {
            own.at.chroma = own.at.order;
        }
        if let Some(types) = &mut self.coder.types {
            types.share(&own.shared.types, own.at.order);
        }
    }

    /// Goes back to the node above; the place stays behind what is done in the child.
    fn leave(&mut self) {
        if let Some(own) = self.search
            && let Some((at, spent)) = own.outer.pop()
        {
            let order = own.at.order;
            (own.at, own.spent) = (Place { order, ..at }, spent);
        }
    }

    fn pause(&mut self, node: PartitionNode) -> Poll<Result<()>> {
        self.check_reads()?;
        let own = self.search.as_ref();
        if let Some(own) = own.filter(|own| own.shared.is_early())
            && !own.shared.guide.knows(node)
        {
            return own.wait(Need::Guide(Arc::clone(&own.shared.guide), node));
        }
        match own.and_then(|own| lock(&own.link.host).take_if(|need| need.met())) {
            Some(_) => Poll::Pending,
            None => Poll::Ready(Ok(())),
        }
    }

    /// Stops a task when its result cannot stand.
    fn check_reads(&mut self) -> Result<()> {
        let reuse = self.reuse;
        let own = self.search.as_mut();
        let Some(own) = own.filter(|own| own.above.is_some()) else {
            return Ok(());
        };
        let types = self.coder.types.as_mut();
        own.stale = types.is_some_and(TypeMemo::disputed) || !own.reads_stand(reuse);
        if own.stale || own.useless() {
            return Err(TileWriterError::Cancelled);
        }
        Ok(())
    }

    fn earlier(&mut self, node: PartitionNode, extended: bool) -> Poll<Result<Option<Arc<Seen>>>> {
        let own = self.search.as_ref();
        let Some(own) = own.filter(|own| own.reads_outside()) else {
            return Poll::Ready(Ok(None));
        };
        let visit = ((node, extended, own.at.chroma), own.at.order);
        let mut seen = own.shared.seen(visit);
        let replays = match seen.as_deref() {
            Some(Seen::Tree(tree)) => Some(replays(self.syntax, tree)),
            _ => None,
        };
        if replays != Some(true) {
            if let Some(first) = own.first_visit(&visit) {
                return own.wait(match replays {
                    None => Need::Tree(first, visit, Arc::clone(&own.shared)),
                    Some(_) => Need::Shape(first),
                });
            }
            seen = own.shared.seen(visit);
        }
        if let Some(own) = self.search {
            own.reads.visits.push((visit, seen.clone()));
        }
        Poll::Ready(Ok(seen))
    }

    fn share(&self, node: PartitionNode, extended: bool, seen: &Arc<Seen>) {
        let (Some(own), Some(workers)) = (&self.search, &self.coder.workers) else {
            return;
        };
        if let Some(costs) = &self.costs
            && own.shared.guide.leave(node, costs)
        {
            workers.wake(|need, _| matches!(need, Need::Guide(..)) && need.met());
        }
        let key = (node, extended, own.at.chroma);
        let mut visits = lock(&own.shared.visits);
        if own.above().any(|at| at.fork.is_closed()) {
            return;
        }
        visits.insert(own.at.order, key, Arc::clone(seen));
        drop(visits);
        workers.wake(|need, _| {
            matches!(need, Need::Tree(_, ((at, ..), _), _) if *at == node) && need.met()
        });
    }

    /// Whether `spent` in the node is under the limits that are known. The search that takes the
    /// result checks the others.
    fn affords(&mut self, spent: u128) -> bool {
        let Some(own) = self.search else {
            return true;
        };
        let levels = levels(own.above.as_ref(), own.spent.saturating_add(spent));
        for (limit, (at, cost)) in own.reads.limits.iter_mut().zip(levels) {
            if !at.fork.affords(at.shape, cost) {
                limit.over = lower(limit.over, Some(cost));
                return false;
            }
            limit.under = limit.under.max(Some(cost));
        }
        true
    }

    fn bound(&mut self, budget: Option<u128>) -> Poll<Result<Option<Bound>>> {
        let Some(own) = &self.search else {
            return Poll::Ready(Ok(budget.map(Bound::new)));
        };
        let limits = |at: &Above| !at.fork.affords(at.shape, NO_LIMIT);
        if budget.is_none() && !own.above().any(limits) {
            let open = own.above().find(|at| at.fork.limit(at.shape).is_none());
            return match open {
                Some(at) => own.wait(Need::Before(at.clone())),
                None => Poll::Ready(Ok(None)),
            };
        }
        Poll::Ready(Ok(Some(Bound {
            own: budget,
            above: own.above.clone(),
            spent: own.spent,
        })))
    }

    /// The budget and `bound` are each the least of some limits less a cost before the node. A
    /// limit that is not known yet and that both have decides nothing where the costs do.
    fn exceeds(&mut self, budget: Option<u128>, bound: &Bound) -> Poll<Result<bool>> {
        let Some(own) = self.search else {
            return Poll::Ready(Ok(bound.is_under(budget)));
        };
        let mut known = bound.own.unwrap_or(NO_LIMIT);
        let mut open = Vec::new();
        let mut settled = Vec::new();
        for (at, before) in levels(bound.above.as_ref(), bound.spent) {
            match at.fork.limit(at.shape) {
                Some(limit) => {
                    known = known.min(limit.saturating_sub(before));
                    settled.push((at.clone(), limit));
                }
                None if at.fork.is_closed() => {
                    own.stale = true;
                    return Poll::Ready(Err(TileWriterError::Cancelled));
                }
                None => open.push((at, before)),
            }
        }
        let mut over = budget.is_none_or(|budget| known < budget);
        let levels = levels(own.above.as_ref(), own.spent);
        for (limit, (at, before)) in own.reads.limits.iter_mut().zip(levels) {
            if let Some(same) = open.iter().position(|(other, _)| *other == at) {
                if before < open[same].1 {
                    continue;
                }
                open.swap_remove(same);
            }
            if !over {
                continue;
            }
            let cost = before.saturating_add(known);
            if at.fork.affords(at.shape, cost) {
                limit.under = limit.under.max(Some(cost));
            } else {
                limit.over = lower(limit.over, Some(cost));
                over = false;
            }
        }
        if let Some((at, _)) = open.first().filter(|_| !over) {
            return own.wait(Need::Before((*at).clone()));
        }
        if own.above.is_some() {
            settled.retain(|(at, _)| !at.fork.is_closed());
            own.reads.settled.append(&mut settled);
        }
        Poll::Ready(Ok(over))
    }
}

impl<'b, T: SharesShapes<'b> + ?Sized> ShapeHooks for T {
    fn fork(
        &mut self,
        node: PartitionNode,
        candidates: &Candidates<PartitionNode>,
        start: &SyntaxSnapshot,
        limits: (bool, Option<u128>),
    ) -> Result<Option<Arc<Fork>>> {
        self.parts().fork(node, candidates, start, limits)
    }

    fn join(
        &mut self,
        shape: AtShape<'_>,
        start: &SyntaxSnapshot,
        bound: Option<u128>,
        memo: &mut Memo<PartitionNode>,
    ) -> Poll<Result<Joined<SyntaxSnapshot>>> {
        self.parts().join(shape, start, bound, memo)
    }

    fn end_shape(&mut self, shape: AtShape<'_>, cost: Option<u128>) {
        let cost = cost.map(|cost| self.slack(cost));
        self.parts().end_shape(shape, cost);
    }

    fn close(&mut self, fork: &Fork) {
        self.parts().close(fork);
    }

    fn shared(&mut self) -> bool {
        self.parts().search.is_some()
    }

    fn enter(&mut self, shape: usize, child: usize, spent: u128) {
        self.parts().enter(shape, child, spent);
    }

    fn leave(&mut self) {
        self.parts().leave();
    }

    fn pause(&mut self, node: PartitionNode) -> Poll<Result<()>> {
        self.parts().pause(node)
    }

    fn begun(&mut self) -> bool {
        self.parts()
            .search
            .as_ref()
            .is_some_and(|own| own.begun.is_some())
    }

    fn earlier(&mut self, node: PartitionNode, extended: bool) -> Poll<Result<Option<Arc<Seen>>>> {
        self.parts().earlier(node, extended)
    }

    fn share(&mut self, node: PartitionNode, extended: bool, seen: &Arc<Seen>) {
        self.parts().share(node, extended, seen);
    }

    fn affords(&mut self, spent: u128) -> bool {
        self.parts().affords(spent)
    }

    fn bound(&mut self, budget: Option<u128>) -> Poll<Result<Option<Bound>>> {
        self.parts().bound(budget)
    }

    fn exceeds(&mut self, budget: Option<u128>, bound: &Bound) -> Poll<Result<bool>> {
        self.parts().exceeds(budget, bound)
    }
}
