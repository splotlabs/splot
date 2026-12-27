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
use std::sync::Mutex;

use splot_parallel::WorkerPool;

use super::{Result, TrialCoder, TrialScratch};
use crate::encoder_syntax::{IntraTileSyntax, LeafBlock, SyntaxSnapshot};
use crate::intra_frame::SourceResidualCoder;
use crate::tile_writer::LeafChoice;

/// A facade of the tile and a coder for it.
type TrialWorker<'a> = (IntraTileSyntax, SourceResidualCoder<'a>);

/// Makes a [`TrialWorker`] before the first leaf of the tile.
type NewWorker<'a> = dyn Fn() -> Result<TrialWorker<'a>> + Sync + 'a;

/// The workers that run leaf trials of one tile, made when first needed.
pub(crate) struct TrialWorkers<'a> {
    pool: &'a WorkerPool,
    new: &'a NewWorker<'a>,
    /// The unused workers of each thread of the pool, then those of other threads.
    spare: Vec<Mutex<Vec<Box<TrialWorker<'a>>>>>,
}

impl<'a> TrialWorkers<'a> {
    pub(crate) fn new(pool: &'a WorkerPool, new: &'a NewWorker<'a>) -> Self {
        let threads = 0..=pool.threads().get();
        Self {
            pool,
            new,
            spare: threads.map(|_| Mutex::default()).collect(),
        }
    }

    fn take(&self) -> Result<Box<TrialWorker<'a>>> {
        let spare = self.of_thread().and_then(|spare| spare.lock().ok()?.pop());
        spare.map_or_else(|| (self.new)().map(Box::new), Ok)
    }

    fn put(&self, worker: Box<TrialWorker<'a>>) {
        if let Some(Ok(mut spare)) = self.of_thread().map(Mutex::lock) {
            spare.push(worker);
        }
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
        let workers = self.coder.workers.filter(|_| {
            !self.estimate && self.coder.trace.is_none() && self.syntax.can_share(start)
        });
        while let Some((&choice, rest)) = candidates[costs.len()..].split_first() {
            if let Some(workers) = workers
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
            let mut worker = workers.take()?;
            let (syntax, coder) = &mut *worker;
            let start = syntax.copy_search_state(&state)?;
            coder.follow(from);
            let scratch = TrialScratch::default();
            let mut coder =
                TrialCoder::with_scratch(syntax, coder, preset, lambda, motion, scratch);
            let choice = candidates[index];
            if let Some(copy) = choice.intrabc {
                coder.syntax.copy_reference(&state, leaf, copy.bv)?;
            }
            let cost = coder.staged_trial_cost(leaf, choice, planes.clone(), &start, candidate)?;
            let types = coder.coder.types.take();
            coder.syntax.restore(&start)?;
            workers.put(worker);
            Ok((cost, types.map(|mut types| types.take_trial())))
        };
        let pool = workers.pool.own_items();
        let trials = WorkerPool::urgent(true, || pool.try_map_range(candidates.len(), trial))?;
        for (&choice, (cost, trial)) in candidates.iter().zip(trials) {
            let stands = match self.coder.types.as_mut().zip(trial) {
                Some((types, trial)) => types.merge(trial)?,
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
    use splot_parallel::ThreadCount;
    use splot_recon::BitDepth;

    use crate::Encoder;
    use crate::config::{Config, RateControlMode};
    use crate::frame::SourceFrame;
    use crate::preset::Preset;

    #[test]
    fn parallel_mode_trials_match_single_thread_byte_for_byte() {
        for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
            let max_v = (1u32 << bit_depth.bits()) - 1;
            let encode = |threads: usize| -> Vec<u8> {
                let mut config = Config::new(96, 64);
                config.preset = Preset::new(0).unwrap();
                config.preset_overrides = [
                    ("max_block_log2", "5"),
                    ("min_block_log2", "4"),
                    ("pd_window", "0"),
                    ("full_trials", "3"),
                    ("intra_modes", "5"),
                    ("mini_gop_size", "1"),
                    ("bitrate_mini_gop_size", "1"),
                    ("global_motion", "0"),
                    ("ccso_candidates", "0"),
                    ("wiener_ns", "0"),
                    ("gdf_candidates", "0"),
                ]
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect();
                config.bit_depth = bit_depth;
                config.rate_control = RateControlMode::ConstantQp { qp: 128 };
                config.threads = ThreadCount::Fixed(threads.try_into().unwrap());
                config.keyint = NonZeroU32::new(10).unwrap();
                let mut encoder = Encoder::new(config.clone()).unwrap();
                let mut out = Vec::new();
                for f in 0..2u32 {
                    let y: Vec<u16> = (0..96 * 64)
                        .map(|i| {
                            (((i as u32 * 37 + f * 29 + (i as u32 / 96) * 19) % 256) * max_v / 255)
                                as u16
                        })
                        .collect();
                    let uv = vec![(max_v / 2) as u16; 48 * 32];
                    let frame =
                        SourceFrame::new(&config, u64::from(f), [y, uv.clone(), uv]).unwrap();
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
            };
            assert_eq!(encode(1), encode(4), "bit_depth={bit_depth:?}");
        }
    }
}
