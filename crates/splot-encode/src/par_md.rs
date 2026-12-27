// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Deterministic parallel leaf mode-decision trial evaluation.

use core::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use splot_core::headers::frame::FrameHeaderCore;
use splot_core::headers::sequence::SequenceHeader;
use splot_parallel::WorkerPool;

use super::{ALL, Result, TrialCoder, TrialScratch};
use crate::encoder_syntax::{
    EmptyInterSync, EncoderReferences, FrameStart, IntraTileSyntax, LeafBlock, SyntaxSnapshot,
};
use crate::error::{Error, coding};
use crate::intra_frame::{SourceResidualCoder, WorkerCoderBufs};
use crate::padded_source::Source;
use crate::preset::FrameKind;
use crate::tile_writer::{LeafChoice, TileWriterError};

static NEXT_SYNC_ID: AtomicU64 = AtomicU64::new(1);

fn next_sync_id() -> u64 {
    NEXT_SYNC_ID.fetch_add(1, Ordering::Relaxed)
}

struct WorkerEntry {
    syntax: IntraTileSyntax,
    bufs: WorkerCoderBufs,
    synced_sb: u64,
}

struct ParMdInner {
    pool: WorkerPool,
    workers: Mutex<Vec<WorkerEntry>>,
    empty_inter: EmptyInterSync,
    max_sb_rows: usize,
}

/// Shared per-tile worker pool for coarse-grained parallel leaf mode trials.
#[derive(Clone)]
pub(crate) struct ParMd(Arc<ParMdInner>);

impl ParMd {
    #[inline(never)]
    pub(crate) fn for_tile(
        pool: Option<&WorkerPool>,
        syntax: &IntraTileSyntax,
        (wavefront, sb_rows): (bool, usize),
        (seq, core, refs, start, tile, padded): (
            &SequenceHeader,
            &FrameHeaderCore,
            &EncoderReferences,
            &FrameStart,
            usize,
            &Source,
        ),
    ) -> crate::error::Result<Option<Self>> {
        let Some(pool) = pool.filter(|p| p.threads().get() > 1) else {
            return Ok(None);
        };
        if !syntax.can_sync_for_trial() {
            return Ok(None);
        }
        let max_sb_rows = if wavefront {
            pool.threads().get().saturating_sub(1).max(1)
        } else {
            usize::MAX
        };
        if wavefront && sb_rows > max_sb_rows {
            return Ok(None);
        }
        let empty_inter = syntax.empty_inter_sync();
        let workers = (0..pool.threads().get())
            .map(|_| {
                let mut s = IntraTileSyntax::with_start(seq, core, refs, start, tile)
                    .map_err(coding("tile setup"))?;
                s.samples
                    .set_source(padded)
                    .map_err(coding("tile source"))?;
                Ok::<_, Error>(WorkerEntry {
                    syntax: s,
                    bufs: WorkerCoderBufs::default(),
                    synced_sb: 0,
                })
            })
            .collect::<crate::error::Result<Vec<_>>>()?;
        Ok(Some(Self(Arc::new(ParMdInner {
            pool: pool.clone(),
            workers: Mutex::new(workers),
            empty_inter,
            max_sb_rows,
        }))))
    }
}

impl TrialCoder<'_, '_> {
    #[inline(never)]
    pub(super) fn eval_candidates_parallel(
        &mut self,
        leaf: &LeafBlock,
        candidates: &[LeafChoice],
        planes: &Range<usize>,
        start: &SyntaxSnapshot,
        candidate: bool,
    ) -> Result<Option<Vec<u128>>> {
        let Some(par) = self.par_md.as_ref() else {
            return Ok(None);
        };
        let inner = &*par.0;
        let n_threads = inner.pool.threads().get();
        let (w, h) = leaf.dimensions().unwrap_or((0, 0));
        let need_inter = candidates.iter().any(|c| c.inter.is_some());
        let min_area = if candidate {
            256
        } else if need_inter {
            128
        } else {
            64
        };
        if n_threads <= 1
            || candidates.len() < 2
            || self.estimate
            || planes != &ALL
            || (candidate && (need_inter || candidates.len() < 4))
            || w * h < min_area
            || self.coder.trace.is_some()
            || candidates.iter().any(|c| c.intrabc.is_some())
            || !self.syntax.can_sync_for_trial()
        {
            return Ok(None);
        }
        self.syntax.restore(start)?;
        self.syntax.save_trial_sync(
            leaf,
            need_inter,
            &inner.empty_inter,
            next_sync_id,
            &mut self.trial_sync,
        )?;
        let Some(sync) = self.trial_sync.as_ref() else {
            return Ok(None);
        };
        let base_types = self.coder.types.as_ref();
        let (preset, lambda, motion) = (self.preset, self.lambda, self.motion);
        let (sub, qi, bd, ctx, opfl, cancel, imp) = (
            self.coder.subsampling,
            self.coder.qindex,
            self.coder.bit_depth,
            self.coder.context,
            self.coder.opfl_refine_type,
            self.coder.cancel,
            self.coder.importance,
        );
        let (fz, non_ref, workers) = (
            self.coder.fast_zero_cache.is_enabled(),
            ctx.frame == FrameKind::Leaf,
            &inner.workers,
        );
        let next_idx = std::sync::atomic::AtomicUsize::new(0);
        let n_slots = n_threads
            .min(candidates.len())
            .min(inner.max_sb_rows.max(2));
        let chunks = WorkerPool::urgent(true, || {
            inner.pool.try_map_range(n_slots, |_| {
                let first = next_idx.fetch_add(1, Ordering::Relaxed);
                if first >= candidates.len() {
                    return Ok::<_, TileWriterError>((Vec::new(), Vec::new()));
                }
                let entry = {
                    let mut g = workers
                        .lock()
                        .map_err(|_| TileWriterError::Unsupported("worker lock"))?;
                    let pos = g.iter().position(|e| e.synced_sb == sync.sb_id);
                    match pos {
                        Some(i) => Some(g.swap_remove(i)),
                        None => g.pop(),
                    }
                };
                let Some(mut entry) = entry else {
                    return Ok((Vec::new(), Vec::new()));
                };
                let res = (|| {
                    entry.syntax.load_trial_sync(sync, &mut entry.synced_sb)?;
                    let w_start = entry.syntax.snapshot_leaf(leaf)?;
                    let mut wc = SourceResidualCoder::new_empty(sub, qi, bd, preset, lambda);
                    (wc.context, wc.opfl_refine_type, wc.cancel, wc.importance) =
                        (ctx, opfl, cancel, imp);
                    wc.fast_zero_cache.configure(fz, non_ref);
                    wc.swap_worker_bufs(&mut entry.bufs);
                    let mut added_keys = Vec::new();
                    if let Some(base) = base_types {
                        entry.bufs.types.clear();
                        entry.bufs.types.extend(base.iter().map(|(&k, &v)| (k, v)));
                        wc.types = Some(core::mem::take(&mut entry.bufs.types));
                    }
                    let mut costs = Vec::with_capacity(4);
                    {
                        let mut wt = TrialCoder::with_scratch(
                            &mut entry.syntax,
                            &mut wc,
                            preset,
                            lambda,
                            motion,
                            TrialScratch::default(),
                        );
                        let mut idx = first;
                        loop {
                            let j = wt.staged_trial_cost(
                                leaf,
                                candidates[idx],
                                planes.clone(),
                                &w_start,
                                candidate,
                            )?;
                            costs.push((idx, j));
                            idx = next_idx.fetch_add(1, Ordering::Relaxed);
                            if idx >= candidates.len() {
                                break;
                            }
                        }
                    }
                    if let (Some(base), Some(mut local)) = (base_types, wc.types.take()) {
                        for (&k, &v) in &local {
                            if base.get(&k) != Some(&v) {
                                added_keys.push((k, v));
                            }
                        }
                        local.clear();
                        entry.bufs.types = local;
                    }
                    wc.swap_worker_bufs(&mut entry.bufs);
                    Ok::<_, TileWriterError>((costs, added_keys))
                })();
                if let Ok(mut g) = workers.lock() {
                    g.push(entry);
                }
                res
            })
        })?;
        let mut seen = vec![false; candidates.len()];
        let mut out = vec![0u128; candidates.len()];
        let mut all_upd = Vec::with_capacity(chunks.len());
        for (costs, upd) in chunks {
            if let Some(&(first_idx, _)) = costs.first() {
                for &(i, j) in &costs {
                    out[i] = j;
                    seen[i] = true;
                }
                if !upd.is_empty() {
                    all_upd.push((first_idx, upd));
                }
            }
        }
        all_upd.sort_unstable_by_key(|&(idx, _)| idx);
        if let Some(types) = self.coder.types.as_mut() {
            for (_, upd) in all_upd {
                types.extend(upd);
            }
        }
        for (i, &done) in seen.iter().enumerate() {
            if !done {
                out[i] =
                    self.staged_trial_cost(leaf, candidates[i], planes.clone(), start, candidate)?;
            }
        }
        Ok(Some(out))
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
