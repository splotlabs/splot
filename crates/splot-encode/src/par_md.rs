// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Leaf trials of one search on the idle workers of the pool.
//!
//! The trials of a leaf start from one state, so workers run them in any
//! order. A trial reads the type memo that the trials before it write. Each
//! worker notes what its trial read from the memo and adds to it, and the owner
//! merges the notes in candidate order. It runs a trial again when the memo no
//! longer has what that trial read, so the costs and the memo are those of the
//! trials in order.

use core::ops::Range;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex, OnceLock};

use splot_parallel::{Tasks, WorkerPool};

use super::shape_search::{Need, lock};
use super::shape_tasks::Task;
use super::{Result, TrialCoder, TrialScratch};
use crate::encoder_syntax::{IntraTileSyntax, LeafBlock, Saved, SearchState, SyntaxSnapshot};
use crate::fast_md::{FastMdInputs, guide_coder};
use crate::intra_frame::SourceResidualCoder;
use crate::preset::PresetParams;
use crate::tile_writer::LeafChoice;

/// A facade of the tile and a coder for it.
pub(super) struct TrialWorker<'a> {
    pub(super) syntax: IntraTileSyntax,
    pub(super) coder: SourceResidualCoder<'a>,
    /// The coder for the first search of a superblock, made when first needed.
    guide: Option<SourceResidualCoder<'a>>,
    /// Which [`TrialWorkers::sources`] the facade has.
    sources: Vec<bool>,
}

impl<'a> TrialWorker<'a> {
    /// The facade with the coder for searches of the preset `guide`, or for the others.
    pub(super) fn parts(
        &mut self,
        guide: Option<&'a PresetParams>,
    ) -> (&mut IntraTileSyntax, &mut SourceResidualCoder<'a>) {
        let coder = match guide {
            Some(guide) => self
                .guide
                .get_or_insert_with(|| guide_coder(&self.coder, guide, self.coder.lambda)),
            None => &mut self.coder,
        };
        (&mut self.syntax, coder)
    }
}

/// Makes the facade and the coder of a [`TrialWorker`] before the first leaf of the tile.
type NewWorker<'a> = dyn Fn() -> Result<(IntraTileSyntax, SourceResidualCoder<'a>)> + Sync + 'a;

/// Tasks and their number.
pub(super) struct Counted<T>(pub(super) AtomicUsize, pub(super) Mutex<Vec<T>>);

impl<T> Default for Counted<T> {
    fn default() -> Self {
        Self(AtomicUsize::new(0), Mutex::default())
    }
}

/// The workers that run leaf trials and shape tasks of one tile, made when first needed.
pub(crate) struct TrialWorkers<'a> {
    pub(super) pool: &'a WorkerPool,
    new: &'a NewWorker<'a>,
    /// The unused workers of each thread of the pool, then those of other threads.
    spare: Vec<Mutex<Vec<Box<TrialWorker<'a>>>>>,
    pub(super) inputs: &'a FastMdInputs<'a>,
    /// The inputs of the first search of a superblock.
    pub(super) guide: Option<FastMdInputs<'a>>,
    /// Starts a thread on [`Self::run_next`].
    pub(super) tasks: OnceLock<Tasks>,
    /// The shape tasks that wait for a thread and those that wait for another search, each with
    /// their number.
    pub(super) ready: Counted<Task<'a>>,
    pub(super) parked: Counted<(Need, Task<'a>)>,
    /// The reconstruction of each superblock that IntraBC leaves of later ones copy from.
    sources: Vec<OnceLock<Saved>>,
}

impl<'a> TrialWorkers<'a> {
    pub(crate) fn new(
        pool: &'a WorkerPool,
        new: &'a NewWorker<'a>,
        (inputs, guide): (&'a FastMdInputs<'a>, Option<&'a PresetParams>),
        superblocks: usize,
    ) -> Arc<Self> {
        let threads = 0..=pool.threads().get();
        Arc::new(Self {
            pool,
            new,
            spare: threads.map(|_| Mutex::default()).collect(),
            inputs,
            guide: guide.map(|guide| inputs.for_guide(guide)),
            tasks: OnceLock::new(),
            ready: Counted::default(),
            parked: Counted::default(),
            sources: (0..superblocks).map(|_| OnceLock::new()).collect(),
        })
    }

    /// Runs `code` while the threads without another item run its shape tasks.
    pub(crate) fn serve<R>(self: &Arc<Self>, code: impl FnOnce() -> R) -> R {
        let coded = self.pool.with_tasks(
            || {
                self.run_next(None);
            },
            |tasks| {
                let _ = self.tasks.set(tasks.clone());
                code()
            },
        );
        self.clear();
        coded
    }

    /// Keeps what IntraBC leaves of the superblock of `syntax` can copy from.
    pub(crate) fn share_sources(&self, syntax: &IntraTileSyntax) -> Result<()> {
        for (index, area) in syntax.copy_sources() {
            if let Some(source) = self.sources.get(index)
                && source.get().is_none()
            {
                let _ = source.set(syntax.save_samples(area)?);
            }
        }
        Ok(())
    }

    /// Gives `worker` the superblocks that IntraBC leaves of its superblock can copy from.
    pub(super) fn take_sources(&self, worker: &mut TrialWorker<'a>) -> Result<()> {
        for (index, _) in worker.syntax.copy_sources() {
            if let (Some(taken), Some(Some(source))) = (
                worker.sources.get_mut(index),
                self.sources.get(index).map(OnceLock::get),
            ) && !core::mem::replace(taken, true)
            {
                worker.syntax.import_samples(source)?;
            }
        }
        Ok(())
    }

    /// A worker in the search state `from`, and the snapshot of it.
    pub(super) fn take_at(
        &self,
        from: &SearchState<'_>,
    ) -> Result<(Box<TrialWorker<'a>>, SyntaxSnapshot)> {
        let mut worker = self.take(from)?;
        let start = worker.syntax.copy_search_state(from)?;
        if let Some(own) = worker.sources.get_mut(worker.syntax.superblock_index()) {
            *own = false;
        }
        Ok((worker, start))
    }

    /// An unused worker: one that has a state of the superblock of `from`, whose copy is short, or
    /// the one that was not used for the longest time.
    fn take(&self, from: &SearchState<'_>) -> Result<Box<TrialWorker<'a>>> {
        let lists = || self.of_thread().into_iter().chain(&self.spare);
        let near = lists().find_map(|spare| {
            let mut spare = lock(spare);
            let at = spare.iter().rposition(|worker| worker.syntax.is_in(from));
            at.map(|at| spare.remove(at))
        });
        let last = || {
            lists().find_map(|spare| {
                let mut spare = lock(spare);
                (!spare.is_empty()).then(|| spare.remove(0))
            })
        };
        if let Some(worker) = near.or_else(last) {
            return Ok(worker);
        }
        let (syntax, coder) = (self.new)()?;
        let sources = vec![false; self.sources.len()];
        Ok(Box::new(TrialWorker {
            syntax,
            coder,
            guide: None,
            sources,
        }))
    }

    pub(super) fn put(&self, worker: Box<TrialWorker<'a>>) {
        if let Some(spare) = self.of_thread() {
            lock(spare).push(worker);
        }
    }

    /// Drops the tasks that nothing waits for, which hold these workers.
    fn clear(&self) {
        let ready = core::mem::take(&mut *lock(&self.ready.1));
        let parked = core::mem::take(&mut *lock(&self.parked.1));
        drop((ready, parked));
    }

    fn of_thread(&self) -> Option<&Mutex<Vec<Box<TrialWorker<'a>>>>> {
        let outside = self.pool.threads().get();
        self.spare
            .get(WorkerPool::worker_index().unwrap_or(outside))
    }
}

impl<'b> TrialCoder<'_, 'b> {
    /// The [`Self::staged_trial_cost`] of each candidate in order; idle
    /// workers take part, and the state is that of any trial after.
    pub(super) fn trial_costs(
        &mut self,
        leaf: &LeafBlock,
        candidates: &[LeafChoice],
        planes: &Range<usize>,
        start: &SyntaxSnapshot,
        candidate: bool,
    ) -> Result<Vec<u128>> {
        let mut costs = Vec::with_capacity(candidates.len());
        let workers = self.coder.workers.clone().filter(|_| {
            !self.estimate && self.coder.trace.is_none() && self.syntax.can_share(start)
        });
        while let Some((&choice, rest)) = candidates[costs.len()..].split_first() {
            if let Some(workers) = &workers
                && !rest.is_empty()
                && workers.pool.idle() > 0
            {
                let left = &candidates[costs.len()..];
                self.shared_trials(workers, leaf, left, planes, start, candidate, &mut costs)?;
                break;
            }
            costs.push(self.staged_trial_cost(leaf, choice, planes.clone(), start, candidate)?);
        }
        Ok(costs)
    }

    #[inline(never)]
    #[expect(clippy::too_many_arguments, reason = "the arguments of one trial")]
    fn shared_trials(
        &mut self,
        workers: &TrialWorkers<'b>,
        leaf: &LeafBlock,
        candidates: &[LeafChoice],
        planes: &Range<usize>,
        start: &SyntaxSnapshot,
        candidate: bool,
        costs: &mut Vec<u128>,
    ) -> Result<()> {
        let state = self.syntax.search_state(start)?;
        let (from, preset, lambda, motion) = (&*self.coder, self.preset, self.lambda, self.motion);
        let trial = |index: usize| -> Result<_> {
            let (mut worker, start) = workers.take_at(&state)?;
            if candidates[index].intrabc_modes().is_some() {
                workers.take_sources(&mut worker)?;
            }
            let TrialWorker { syntax, coder, .. } = &mut *worker;
            coder.follow(from);
            coder.workers = None;
            let scratch = TrialScratch::default();
            let mut coder =
                TrialCoder::with_scratch(syntax, coder, preset, lambda, motion, scratch);
            let choice = candidates[index];
            let cost = coder.staged_trial_cost(leaf, choice, planes.clone(), &start, candidate)?;
            let types = coder.coder.types.take();
            coder.coder.ist_mode_trial = false;
            coder.syntax.restore(&start)?;
            workers.put(worker);
            Ok((cost, types.map(|mut types| types.take_log())))
        };
        let pool = workers.pool.own_items();
        let trials = WorkerPool::urgent(true, || pool.try_map_range(candidates.len(), trial))?;
        for (&choice, (cost, trial)) in candidates.iter().zip(trials) {
            let stands = match self.coder.types.as_mut().zip(trial) {
                Some((types, trial)) => types.merge(&trial, true)?,
                None => true,
            };
            costs.push(if stands {
                cost
            } else {
                self.staged_trial_cost(leaf, choice, planes.clone(), start, candidate)?
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use core::num::NonZeroU32;
    use std::sync::atomic::Ordering;

    use splot_parallel::ThreadCount;
    use splot_recon::BitDepth;

    use super::super::shape_guide::DROPPED;
    use crate::Encoder;
    use crate::config::{Config, RateControlMode};
    use crate::frame::SourceFrame;
    use crate::preset::Preset;

    /// The stream of `frames` pictures of `w`x`h` with samples up to `contrast` above 0, at preset 0
    /// with a short list of modes and `overrides`.
    fn encode(
        (w, h, frames, contrast): (u32, u32, u32, u32),
        bit_depth: BitDepth,
        overrides: &[(&str, &str)],
        threads: usize,
    ) -> Vec<u8> {
        let max_v = (1u32 << bit_depth.bits()) - 1;
        let mut config = Config::new(w, h);
        config.preset = Preset::new(0).unwrap();
        config.preset_overrides = [
            ("min_block_log2", "4"),
            ("pd_window", "0"),
            ("full_trials", "3"),
            ("intra_modes", "5"),
            ("mini_gop_size", "2"),
            ("bitrate_mini_gop_size", "2"),
            ("global_motion", "0"),
            ("ccso_candidates", "0"),
            ("wiener_ns", "0"),
            ("gdf_candidates", "0"),
        ]
        .iter()
        .chain(overrides)
        .map(|&(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
        config.bit_depth = bit_depth;
        config.rate_control = RateControlMode::ConstantQp { qp: 128 };
        config.threads = ThreadCount::Fixed(threads.try_into().unwrap());
        config.keyint = NonZeroU32::new(10).unwrap();
        let mut encoder = Encoder::new(config.clone()).unwrap();
        let mut out = Vec::new();
        for f in 0..frames {
            let y: Vec<u16> = (0..w * h)
                .map(|i| (((i * 37 + f * 29 + (i / w) * 19) % (contrast + 1)) * max_v / 255) as u16)
                .collect();
            let uv = vec![(max_v / 2) as u16; y.len() / 4];
            let frame = SourceFrame::new(&config, u64::from(f), [y, uv.clone(), uv]).unwrap();
            encoder.send_frame(frame).unwrap();
            while let Some(pkt) = encoder.receive_packet().unwrap() {
                out.extend_from_slice(&pkt.data);
            }
        }
        encoder.flush().unwrap();
        while let Some(pkt) = encoder.receive_packet().unwrap() {
            out.extend_from_slice(&pkt.data);
        }
        out
    }

    #[test]
    fn parallel_mode_trials_match_single_thread_byte_for_byte() {
        for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
            let encode = |threads| {
                encode(
                    (96, 64, 2, 255),
                    bit_depth,
                    &[("max_block_log2", "5")],
                    threads,
                )
            };
            assert_eq!(encode(1), encode(4), "bit_depth={bit_depth:?}");
        }
    }

    /// Superblocks above 64x64 have shape tasks with separate luma and chroma trees inside, and
    /// the picture between the key and the base frame searches them in one pass. In a flat picture
    /// the first search leaves out the first split, so what began before its end is dropped. The
    /// facades of other threads have no segments.
    #[test]
    fn parallel_partition_shapes_match_single_thread_byte_for_byte() {
        let dropped = || DROPPED.load(Ordering::Relaxed);
        let before = dropped();
        for (contrast, segmentation) in [(255, "0"), (0, "0"), (255, "1")] {
            let overrides = [("max_block_log2", "7"), ("segmentation", segmentation)];
            let encode = |threads| {
                encode(
                    (128, 128, 3, contrast),
                    BitDepth::Eight,
                    &overrides,
                    threads,
                )
            };
            let alone = encode(1);
            for threads in [2, 4, 12] {
                let case = (contrast, segmentation, threads);
                assert!(encode(threads) == alone, "{case:?}");
            }
        }
        assert!(dropped() > before);
    }
}
