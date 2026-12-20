// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Admission-scheduled reconstruction state for one parsed tile.

use std::sync::Arc;

use parking_lot::{Mutex, RwLock};
use splot_core::headers::frame::RefIdxBuf;

use super::chunks::{ChunkOutput, ReconChunk};
use super::*;
use crate::prediction::inter::block::row_gate::RowReferenceGate;
use crate::prediction::inter::find_mv_stack::TemporalBandPlan;

const WORKER_SPARE_SURFACES: usize = 8;
const RECON_READ_LEAD_MI_ROWS: usize = 6;

inter_structs! {
    struct TileCommit[T: ReconSample] {
        next: usize, handed_rows: usize, sealed_rows: usize, closed_rows: usize,
        ordered: Box<deferred_recon::InterReconScratch<T>>, workspace: Option<CurrentFrameWorkspace<T>>,
        lent: bool, intra_prediction_scratch: splot_recon::IntraPredictionScratch<T>,
        block_decoded: TileBlockDecodedState, block_decoded_tile: Option<usize>, decoded_any: bool,
    }
    struct ScheduledFrontier[T: ReconSample] {
        sealed: Option<crate::pipeline::frame_progress::FrontierRows<T>>, sealed_rows: usize,
        carry: crate::filters::wienerns_lr::recon::StripeCarry<T>,
        deblock: Option<crate::filters::deblock::FrameDeblock>,
        filter: Option<crate::filters::wienerns_lr::recon::OwnedFilterShell<T>>,
        next_filter_stripe: usize,
        spare_filters: Vec<crate::filters::wienerns_lr::recon::OwnedFilterJob<T>>,
    }
    struct PreparedTileMeta {
        geometry: Arc<TileGeometry>, unit_count: usize, units_per_row: usize,
        quantizer: FrameQuantizerSnapshot, resolve_grids: Vec<NeighbourMvGrid>,
        prepass_block_decoded: TileBlockDecodedState, bounds: splot_recon::PlaneRect,
        resolve_states: Vec<TileResolveState>,
    }
    struct ScheduledResolve {
        next: usize, chunks: Vec<ReconChunk>, tip_units: Vec<[MotionVector; 2]>,
        grids: Vec<NeighbourMvGrid>, states: Vec<TileResolveState>,
    }
    /// One superblock unit from ordered publication through pixel commit; the resolver plans its chunks.
    #[derive(Default)]
    struct ReconUnit[T: ReconSample] {
        row: RwLock<Option<ReconRow>>, chunks: Vec<ChunkSlot<T>>, planned: std::sync::OnceLock<usize>,
    }
    #[derive(Default)]
    struct ChunkSlot[T: ReconSample] { plan: std::sync::OnceLock<ReconChunk>, out: Mutex<ChunkOutput<T>> }
    pub(crate) struct ScheduledFrameProgress[T: ReconSample] {
        pub(crate) filters: Vec<crate::filters::wienerns_lr::recon::OwnedFilterJob<T>>,
        pub(crate) output: Option<crate::filters::wienerns_lr::recon::OwnedFilterFinish<T>>,
        pub(crate) handed_rows: usize,
    }
    struct TileRecon[T: ReconSample] {
        units: Vec<ReconUnit<T>>, unit_count: usize, units_per_row: usize, chunk_slots: usize,
        frontier_rows: usize, geometry: Arc<TileGeometry>, commit: Mutex<Option<TileCommit<T>>>,
        info: splot_recon::DecodedFrameInfo, kernels: splot_recon::KernelSelection,
        bounds: splot_recon::PlaneRect, workers: Arc<InterReconScratchPool<T>>,
        prepass_block_decoded: TileBlockDecodedState, motion: MotionFieldHandle,
        params: TileWalkParams, quantizer: FrameQuantizerSnapshot, temporal: Arc<TemporalMvContext>,
        reference: Arc<InterReferenceState<T>>, ref_frame_idx: RefIdxBuf,
        sequence: Arc<SequenceHeader>, core: Arc<FrameHeaderCore>,
        initial_cdfs: Option<Arc<FrameCdfSubset>>,
    }
    /// Owned state shared by one admission job per parsed reconstruction unit.
    pub struct ScheduledTileRecon[T: ReconSample] {
        recon: TileRecon<T>, filter_count: usize, frontier: Mutex<ScheduledFrontier<T>>,
        resolve: Mutex<ScheduledResolve>, temporal_plan: TemporalBandPlan,
        parse_progress: Arc<super::ParseProgress>,
        payload: Mutex<Option<crate::bitstream::tile_payload::TilePayloadScratch>>,
    }
    /// Producer-slot storage retained after every scheduled frame reader retires.
    #[derive(Default)]
    pub struct ScheduledTileWorkspace[T: ReconSample] {
        pub(crate) payload: crate::bitstream::tile_payload::TilePayloadScratch,
        ordered: Option<Box<deferred_recon::InterReconScratch<T>>>,
        grids: Vec<NeighbourMvGrid>, resolve_states: Vec<TileResolveState>,
        units: Vec<ReconUnit<T>>,
        filters: Vec<crate::filters::wienerns_lr::recon::OwnedFilterJob<T>>,
        reference: Option<Arc<InterReferenceState<T>>>, pub(crate) initial_cdfs: Option<Arc<FrameCdfSubset>>,
        carry: crate::filters::wienerns_lr::recon::StripeCarry<T>,
        pub(crate) recon_band: Option<CurrentFrameWorkspace<T>>,
        intra_prediction_scratch: splot_recon::IntraPredictionScratch<T>,
    }
}

impl<T: ReconSample> ScheduledTileWorkspace<T> {
    inter_fns! {
        pub(crate) fn producer_storage_reusable(&mut self) -> bool =>
            self.initial_cdfs.as_mut().is_none_or(|c| Arc::get_mut(c).is_some())
                && self.reference.as_mut().is_none_or(|r| Arc::get_mut(r).is_some());
        pub(crate) fn install_reference(&mut self, reference: InterReferenceState<T>) -> Result<Arc<InterReferenceState<T>>> => {
            let slot = match &mut self.reference {
                Some(output) => { *Arc::get_mut(output).ok_or_else(invalid_inter_tile_scheduling_state)? = reference; output }
                None => self.reference.insert(Arc::new(reference)),
            };
            Ok(Arc::clone(slot))
        };
        pub(crate) fn retire_reference_handles(&mut self) -> bool => {
            let Some(reference) = self.reference.as_mut() else { return true; };
            let Some(reference) = Arc::get_mut(reference) else { return false; };
            reference.retire_handles();
            true
        };
    }
}

impl<T: ReconSample> InterReconScratchPool<T> {
    #[cfg(test)]
    pub(super) fn free_len(&self) -> usize {
        self.shared.lock().len()
            + self
                .workers
                .iter()
                .map(|own| own.surfaces.lock().len())
                .sum::<usize>()
    }

    inter_fns! {
        pub(super) fn take_surface(&self, worker: usize, info: splot_recon::DecodedFrameInfo, kernels: splot_recon::KernelSelection, rect: splot_recon::PlaneRect) -> splot_recon::Result<splot_recon::OwnedFrameRect<T>> => {
            let pick = |free: &mut Vec<splot_recon::OwnedFrameRect<T>>| {
                let reusable = free.iter().position(|s| {
                    let h = s.luma_rect();
                    s.info() == info && h.width() == rect.width() && h.height() == rect.height()
                });
                match reusable { Some(i) => Some(free.swap_remove(i)), None => free.pop() }
            };
            let spare = self.worker(worker).and_then(|own| pick(&mut own.surfaces.lock())).or_else(|| pick(&mut self.shared.lock()));
            let Some(mut surface) = spare else { return splot_recon::OwnedFrameRect::new(info, kernels, rect, T::default()); };
            if surface.info() != info || surface.kernels() != kernels || surface.luma_rect() != rect {
                surface.reshape(info, kernels, rect)?;
            }
            poison_reused_surface(&mut surface);
            Ok(surface)
        };
        pub(super) fn give_surface(&self, surface: splot_recon::OwnedFrameRect<T>, worker: usize) => {
            if let Some(mut own) = self.worker(worker).map(|own| own.surfaces.lock()).filter(|own| own.len() < WORKER_SPARE_SURFACES) {
                own.push(surface);
                return;
            }
            self.shared.lock().push(surface);
        };
    }
}

impl<T: ReconSample> TileRecon<T> {
    inter_fns! {
        fn units(&self) -> &[ReconUnit<T>] => &self.units[..self.unit_count];
        fn chunk(&self, slot: usize) -> Option<(&ReconUnit<T>, &ChunkSlot<T>)> => {
            let unit = self.units().get(slot.checked_div(self.chunk_slots)?)?;
            Some((unit, unit.chunks.get(slot % self.chunk_slots)?))
        };
        fn gate_open(&self, plan: &ReconChunk) -> bool => row_gate::bounds_satisfied(&self.reference, &self.core, self.ref_frame_idx.as_slice(), &plan.bounds);
        /// Whether a worker has anything to do for `plan` ahead of the commit: pixels to write, with the motion their prediction derives.
        fn has_work(&self, plan: &ReconChunk) -> bool => plan.writes;
        fn chunk_ready(&self, slot: usize) -> bool => self.chunk(slot).and_then(|(_, c)| c.plan.get()).is_some_and(|plan| self.has_work(plan) && self.gate_open(plan));
        fn precompute(&self, backend: splot_core::simd::SimdBackend, slot: usize, worker: usize) -> Result<()> => {
            let (unit, chunk) = self.chunk(slot).ok_or_else(invalid_inter_tile_scheduling_state)?;
            self.run_chunk(backend, unit, chunk, None, worker)
        };
        /// Runs one chunk into a fresh surface, or into `frame` when the committer takes it.
        fn run_chunk(&self, backend: splot_core::simd::SimdBackend, unit: &ReconUnit<T>, chunk: &ChunkSlot<T>, frame: Option<&mut CurrentFrameWorkspace<T>>, worker: usize) -> Result<()> => {
            let plan = chunk.plan.get().ok_or_else(invalid_inter_tile_scheduling_state)?;
            let guard = unit.row.read();
            let row = guard.as_ref().ok_or_else(invalid_inter_tile_scheduling_state)?;
            let tile = self.geometry.tiles.get(row.tile).ok_or_else(invalid_inter_tile_scheduling_state)?;
            let mut out = chunk.out.lock();
            if frame.is_none() && let Some(rect) = plan.rect { out.surface = Some(self.workers.take_surface(worker, self.info, self.kernels, rect)?); }
            let context = self.params.context(&self.sequence, &self.core, &self.reference, self.ref_frame_idx.as_slice());
            self.workers.with_scratch(worker, |scratch| {
                let _quantizer_scopes = self.quantizer.install_frame();
                scratch.with_installed(|scratch| super::chunks::precompute_chunk(backend, row, plan, &mut out, frame, tile.tile_offset, scratch, &self.prepass_block_decoded, &self.temporal, &context));
            })?;
            out.ran = true;
            Ok(())
        };
        /// Whether unit `index` can commit: it is planned, every chunk has its references, and none is running, as the worker finishing the last one commits.
        fn commit_ready(&self, stage: &splot_parallel::ParallelStage, index: usize) -> bool =>
            self.units().get(index).is_some_and(|unit| unit.planned.get().and_then(|&n| unit.chunks.get(..n)).is_some_and(|chunks| chunks.iter().all(|c| c.plan.get().is_some_and(|p| self.gate_open(p)))))
                && (index * self.chunk_slots..(index + 1) * self.chunk_slots).all(|slot| stage.is_done(slot) || stage.is_pending(slot));
        /// Runs the unit's unclaimed chunks straight into the frame one at a time, so woken helpers can take the others; false while one still runs.
        fn run_unit_chunks(&self, backend: splot_core::simd::SimdBackend, index: usize, stage: &splot_parallel::ParallelStage, workspace: Option<&mut CurrentFrameWorkspace<T>>, worker: usize) -> Result<bool> => {
            let unit = self.units().get(index).ok_or_else(invalid_inter_tile_scheduling_state)?;
            let (slots, mut workspace) = (index * self.chunk_slots..(index + 1) * self.chunk_slots, workspace);
            for (slot, chunk) in slots.clone().zip(&unit.chunks) {
                if stage.skip(slot) && chunk.plan.get().is_some_and(|p| self.has_work(p)) {
                    self.run_chunk(backend, unit, chunk, Some(workspace.as_deref_mut().ok_or_else(invalid_inter_tile_scheduling_state)?), worker)?;
                }
            }
            Ok(slots.into_iter().all(|slot| stage.is_done(slot)))
        };
        /// Publishes the surfaces of chunks helpers ran and appends their motion; replay derives the motion of the blocks they did not reconstruct.
        fn publish_chunks(&self, index: usize, row: &mut ReconRow, workspace: Option<&mut CurrentFrameWorkspace<T>>, worker: usize) -> Result<()> => {
            let unit = self.units().get(index).ok_or_else(invalid_inter_tile_scheduling_state)?;
            let planned = *unit.planned.get().ok_or_else(invalid_inter_tile_scheduling_state)?;
            let mut workspace = workspace;
            for chunk in unit.chunks.get(..planned).ok_or_else(invalid_inter_tile_scheduling_state)? {
                let plan = chunk.plan.get().ok_or_else(invalid_inter_tile_scheduling_state)?;
                let mut out = chunk.out.lock();
                let ran = core::mem::take(&mut out.ran);
                if let Some(surface) = out.surface.take() {
                    if plan.writes { surface.publish_into(workspace.as_deref_mut().ok_or_else(invalid_inter_tile_scheduling_state)?)?; }
                    self.workers.give_surface(surface, worker);
                }
                if ran {
                    let base = row.temporal.len();
                    row.temporal.append(&mut out.temporal);
                    row.temporal_spans.extend(out.spans.drain(..).map(|[entry, start, end]| [entry, base + start, base + end]));
                    if let Some((at, err)) = out.error.take() && row.precompute_error.as_ref().is_none_or(|(first, _)| at < *first) { row.precompute_error = Some((at, err)); }
                }
                let ReconRow { entries, prepass, motion_holes, .. } = &mut *row;
                let marks = prepass.get_mut(plan.entries.clone()).ok_or_else(invalid_inter_tile_scheduling_state)?;
                let mut holes = motion_holes.iter().map(|&[_, entry]| entry).skip_while(|&entry| entry < plan.entries.start).peekable();
                for ((index, entry), mark) in plan.entries.clone().zip(&mut entries[plan.entries.clone()]).zip(marks) {
                    let reconstructed = ran && *mark;
                    if reconstructed { entry.state = EntryState::Spent; }
                    *mark = holes.next_if_eq(&index).is_some() && !reconstructed;
                }
            }
            Ok(())
        };
        /// Commits unit `index`; returns whether folding its motion published a band.
        fn commit_unit(&self, backend: splot_core::simd::SimdBackend, index: usize, stage: &splot_parallel::ParallelStage, parse_progress: &super::ParseProgress, worker: usize) -> Result<Option<(TileCommit<T>, bool)>> => {
            let mut commit = take_active_commit(&self.commit)?;
            if !self.run_unit_chunks(backend, index, stage, commit.workspace.as_mut(), worker)? {
                restore_active_commit(&self.commit, commit)?;
                return Ok(None);
            }
            let mut ready = self.units().get(index).ok_or_else(invalid_inter_tile_scheduling_state)?.row.write().take().ok_or_else(invalid_inter_tile_scheduling_state)?;
            if index != commit.next { return Err(invalid_inter_tile_scheduling_state()); }
            let context = self.params.context(&self.sequence, &self.core, &self.reference, self.ref_frame_idx.as_slice());
            let _quantizer_scopes = self.quantizer.install_frame();
            let tile = self.geometry.tiles.get(ready.tile).ok_or_else(invalid_inter_tile_scheduling_state)?;
            if commit.block_decoded_tile != Some(ready.tile) {
                super::reset_tile_block_decoded(&mut commit.block_decoded, self.sequence.general.chroma_format_idc, &self.params, tile.mi_cols.end, tile.mi_rows.end)?;
                commit.block_decoded_tile = Some(ready.tile);
            }
            self.publish_chunks(index, &mut ready, commit.workspace.as_mut(), worker)?;
            let shared = context.recon(tile.tile_offset, &self.temporal);
            let owed = core::mem::take(&mut ready.prepass);
            let replayed = commit.ordered.with_installed(|scratch| pixel_commit::replay_recon_row::<T, false, true>(
                backend, &mut ready, &mut commit.next, &mut commit.decoded_any, |i| owed.get(i).copied().unwrap_or(false),
                scratch, commit.workspace.as_mut(), &mut commit.block_decoded, &shared,
            ));
            ready.prepass = owed;
            replayed?;
            let published = !ready.motion_holes.is_empty() && self.fold_pixel_motion(&mut ready)?;
            ready.temporal.clear();
            ready.temporal_spans.clear();
            parse_progress.return_row_buffers(ready);
            let closed_rows = closed_frontier_rows(commit.next, self.unit_count, self.units_per_row, self.frontier_rows);
            if commit.next == self.unit_count && !commit.decoded_any { return Err(no_decoded_block_error()); }
            commit.closed_rows = closed_rows;
            Ok(Some((commit, published)))
        };
        /// Folds the unit's motion with each block's derived records in its hole of the syntax records, keeping decode order within motion cells.
        fn fold_pixel_motion(&self, row: &mut ReconRow) -> Result<bool> => {
            let ReconRow { ordinal, motion, motion_holes, temporal, temporal_spans, .. } = row;
            temporal_spans.sort_unstable_by_key(|&[entry, ..]| entry);
            let matched = temporal_spans.len() == motion_holes.len() && motion_holes.is_sorted_by_key(|&[at, _]| at) && motion_holes.iter().zip(&*temporal_spans)
                .all(|(&[at, entry], &[spanned, start, end])| entry == spanned && at <= motion.len() && start <= end && end <= temporal.len());
            if !matched { self.motion.fail(); return Err(invalid_inter_tile_scheduling_state()); }
            let syntax = |i: usize| &motion[i.checked_sub(1).map_or(0, |p| motion_holes[p][0])..motion_holes.get(i).map_or(motion.len(), |&[at, _]| at)];
            let derived = |i: usize| temporal_spans.get(i).map(|&[_, start, end]| &temporal[start..end]);
            self.motion.fold_unit(*ordinal, &mut (0..=motion_holes.len()).flat_map(|i| core::iter::once(syntax(i)).chain(derived(i))))
        };
    }
}

impl<T: ReconSample> ScheduledTileRecon<T> {
    inter_fns! {
        pub(crate) fn restore_payload_scratch(&self, scratch: crate::bitstream::tile_payload::TilePayloadScratch) -> Result<()> =>
            crate::support::decode_buffers::restore_slot(&self.payload, scratch, invalid_inter_tile_scheduling_state);
        pub(crate) fn retire_into(mut self, reusable: &mut ScheduledTileWorkspace<T>) => {
            retire_units(&mut self.recon.units[..self.recon.unit_count]);
            let resolve = self.resolve.into_inner();
            let mut filters = core::mem::take(&mut self.frontier.get_mut().spare_filters);
            filters.clear();
            let carry = core::mem::take(&mut self.frontier.get_mut().carry);
            let commit = self.recon.commit.into_inner().filter(|c| c.next == self.recon.unit_count);
            let (ordered, recon_band, intra_prediction_scratch) =
                commit.map_or_else(Default::default, |c| (Some(c.ordered), c.workspace, c.intra_prediction_scratch));
            *reusable = ScheduledTileWorkspace {
                payload: self.payload.into_inner().unwrap_or_default(), ordered, grids: resolve.grids,
                resolve_states: resolve.states, units: self.recon.units, filters,
                reference: Some(self.recon.reference), initial_cdfs: self.recon.initial_cdfs, carry,
                recon_band: recon_band.or_else(|| reusable.recon_band.take()), intra_prediction_scratch,
            };
        };
        pub(crate) const fn len(&self) -> usize => self.recon.unit_count;
        pub(crate) const fn chunk_slots(&self) -> usize => self.recon.chunk_slots;
        pub(crate) const fn filter_count(&self) -> usize => self.filter_count;
        pub(crate) fn resolve_len(&self) -> usize => self.temporal_plan.len();
        pub(crate) fn resolve_ready(&self, index: usize) -> bool =>
            self.temporal_plan.sources_settled(index, &self.recon.reference.ref_motion_fields);
        pub(crate) fn precompute(&self, backend: splot_core::simd::SimdBackend, slot: usize, worker: usize) -> Result<()> =>
            self.recon.precompute(backend, slot, worker);
        /// Claims a ready chunk of the first `units` resolved units, passing over chunks still waiting on their reference rows.
        pub(crate) fn claim_chunk(&self, stage: &splot_parallel::ParallelStage, units: usize) -> Option<usize> =>
            stage.claim(units.saturating_mul(self.recon.chunk_slots), |slot| self.recon.chunk_ready(slot));
        /// Claims the next ready chunk of the unit that holds `slot`, so one worker keeps a superblock's chunks together while no one else takes them.
        pub(crate) fn claim_unit_chunk(&self, stage: &splot_parallel::ParallelStage, slot: usize) -> Option<usize> => {
            let k = self.recon.chunk_slots.max(1);
            stage.claim((slot / k + 1) * k, |next| next > slot && self.recon.chunk_ready(next))
        };
        /// Ready unclaimed chunks among `slots` of the first `units` resolved units, counted up to `limit`.
        pub(crate) fn ready_chunks(&self, stage: &splot_parallel::ParallelStage, slots: Range<usize>, units: usize, limit: usize) -> usize =>
            stage.count_ready(slots.start..slots.end.min(units.saturating_mul(self.recon.chunk_slots)), limit, |slot| self.recon.chunk_ready(slot));
        /// Chunk slots worth waking helpers for: the committed unit's own, or the superblock row of chunks after a started `slot`.
        pub(crate) fn wake_slots(&self, commit: bool, row: usize) -> Range<usize> => {
            let k = self.recon.chunk_slots;
            if commit { row * k..(row + 1) * k } else { row + 1..row + 1 + self.recon.units_per_row.max(1) * k }
        };
        pub(crate) fn commit_ready(&self, stage: &splot_parallel::ParallelStage, unit: usize) -> bool => self.recon.commit_ready(stage, unit);
        /// Admits freshly resolved `units`: completes their slots with nothing to reconstruct ahead of commit, so they are never claimed,
        /// and returns how many of their chunks are ready.
        pub(crate) fn admit_units(&self, stage: &splot_parallel::ParallelStage, units: Range<usize>) -> usize => {
            let k = self.recon.chunk_slots;
            for unit in units.clone() {
                let Some(slots) = self.recon.units().get(unit) else { break };
                for (n, chunk) in slots.chunks.iter().take(k).enumerate() {
                    if !chunk.plan.get().is_some_and(|p| self.recon.has_work(p)) { let _ = stage.skip(unit * k + n); }
                }
            }
            self.ready_chunks(stage, units.start * k..units.end * k, units.end, usize::MAX)
        };
        fn parse_failed(&self) -> bool => self.parse_progress.is_failed();
        pub(crate) fn project(&self, backend: splot_core::simd::SimdBackend, index: usize) -> Result<()> =>
            project_temporal_band(backend, &self.temporal_plan, &self.recon.temporal, &self.recon.reference.ref_motion_fields, index);
        /// Resolves the units of band `index` it can and derives their syntax motion; returns them, the unit it awaits, and the motion bands published.
        pub(crate) fn resolve(&self, backend: splot_core::simd::SimdBackend, index: usize, wake: &splot_parallel::RowWake) -> Result<(Range<usize>, Option<usize>, usize)> => {
            let projected_rows = self.temporal_plan.rows8(index);
            let final_band = index.saturating_add(1) == self.temporal_plan.len();
            let row_gate = RowReferenceGate::new(&self.recon.reference, &self.recon.core, self.recon.ref_frame_idx.as_slice(), self.recon.info, &self.recon.temporal);
            self.materialize_rows();
            let band_trajectories = self.recon.temporal.acquire_band_trajectories(index);
            let temporal_view = band_trajectories.view();
            let mut awaiting = None;
            let recon = &self.recon;
            let tip_cell = core::cell::OnceCell::new();
            let tip_plan = || -> Result<&super::tip::TipFramePlan> {
                if let Some(plan) = tip_cell.get() { return Ok(plan); }
                let plan = super::tip::TipFramePlan::new(recon.info, &recon.temporal, &recon.sequence, &recon.core, recon.ref_frame_idx.as_slice(), &recon.reference)?;
                Ok(tip_cell.get_or_init(|| plan))
            };
            let mut published = 0;
            let mut resolve = self.resolve.lock();
            let first = resolve.next;
            while resolve.next < self.recon.unit_count {
                let unit = self.recon.units().get(resolve.next).ok_or_else(invalid_inter_tile_scheduling_state)?;
                let mut row = unit.row.write();
                let Some(ready) = row.as_mut() else {
                    if !self.parse_failed() { awaiting = Some(resolve.next + 1); }
                    break;
                };
                if !resolve_row_in_band(&mut resolve, ready, &self.recon.geometry, (&self.recon.sequence, &self.recon.core, &self.recon.params), &temporal_view, projected_rows.end, final_band)? {
                    break;
                }
                super::chunks::plan_unit_chunks(ready, &row_gate, self.recon.bounds, self.recon.chunk_slots, &mut resolve.chunks)?;
                let planned = resolve.chunks.len();
                if planned > self.recon.chunk_slots { return Err(invalid_inter_tile_scheduling_state()); }
                for (slot, plan) in unit.chunks.iter().zip(resolve.chunks.drain(..)) {
                    slot.plan.set(plan).map_err(|_| invalid_inter_tile_scheduling_state())?;
                }
                unit.planned.set(planned).map_err(|_| invalid_inter_tile_scheduling_state())?;
                wake.notify_many(0);
                let motion_unit = ready.ordinal + 1 < recon.unit_count;
                super::chunks::record_syntax_motion(backend, ready, motion_unit && recon.params.record_motion, &recon.params.ref_facts, tip_plan, &mut resolve.tip_units, &recon.temporal)?;
                if motion_unit && ready.motion_holes.is_empty() { published += usize::from(recon.motion.fold_unit(ready.ordinal, &mut [&ready.motion[..]].into_iter())?); }
                resolve.next += 1;
            }
            let ready = first..resolve.next;
            drop(resolve);
            if awaiting.is_some() { band_trajectories.retain(); }
            Ok((ready, awaiting, published))
        };
        pub(crate) fn fail_temporal(&self) => {
            self.parse_progress.fail();
            TemporalBandPlan::fail(&self.recon.temporal);
            for unit in self.recon.units() { unit.row.write().take(); }
        };
        pub(in crate::prediction::inter::block) fn arm_deblock(
            &mut self, storage: crate::filters::deblock::OwnedDeblockRecords,
            quant_deltas: crate::filters::deblock::DeblockQuantDeltas, lossless_cells: Option<[Vec<bool>; 2]>,
        ) -> Result<()> => {
            self.frontier.get_mut().deblock = prepare_frame_deblock(&self.recon.sequence, &self.recon.core, &self.recon.params, storage, quant_deltas, lossless_cells)?;
            Ok(())
        };
        pub(in crate::prediction::inter::block) fn take_deblock_records(&self) -> Option<crate::filters::lossless::LosslessBlockGrid> => {
            self.materialize_rows();
            let mut frontier = self.frontier.lock();
            let deblock = frontier.deblock.as_mut()?;
            self.parse_progress.take_deblock_records(deblock);
            deblock.take_lossless_grid()
        };
        pub(in crate::prediction::inter::block) fn attach_filters(
            &self, filter_setup: crate::filters::wienerns_lr::recon::OwnedFilterSetup<T>,
            mut filter_shell: crate::filters::wienerns_lr::recon::OwnedFilterShell<T>,
        ) -> Result<()> => {
            if Arc::strong_count(&filter_shell) != 1 || filter_shell.as_ref().is_some() {
                return Err(crate::filters::wienerns_lr::recon::lr_pipeline_state_error());
            }
            let mut frontier = self.frontier.lock();
            let shell = Arc::get_mut(&mut filter_shell).ok_or_else(crate::filters::wienerns_lr::recon::lr_pipeline_state_error)?;
            *shell = Some(filter_setup);
            frontier.filter = Some(filter_shell);
            Ok(())
        };
        fn materialize_rows(&self) => {
            let mut publication = self.parse_progress.publication.lock();
            if publication.next_unit == self.recon.unit_count { return; }
            while let Some(unit) = self.recon.units().get(publication.next_unit) {
                let mut slot = unit.row.write();
                if slot.is_none() {
                    let Some(mut row) = self.parse_progress.take_row(publication.next_unit) else { break; };
                    row.filter_records.publish_into(&mut publication.records);
                    *slot = Some(row);
                }
                publication.next_unit += 1;
                drop(slot);
                parking_lot::MutexGuard::bump(&mut publication);
            }
            drop(publication);
            if let Some(mut frontier) = self.frontier.try_lock() && let Some(deblock) = frontier.deblock.as_mut() {
                self.parse_progress.take_deblock_records(deblock);
            }
        };
        fn seal_committed_rows(&self, commit: &mut TileCommit<T>) -> Result<()> => {
            let side = self.recon.params.sb_h4.saturating_mul(4).max(1);
            let height = self.recon.info.storage_luma_size().height();
            let end = commit.closed_rows.saturating_mul(side).min(height);
            if end <= commit.sealed_rows { commit.handed_rows = commit.closed_rows; return Ok(()); }
            if commit.lent && commit.workspace.is_some() && end < height {
                let Some(mut frontier) = self.frontier.try_lock() else { return Ok(()); };
                return self.hand_over(commit, &mut frontier);
            }
            self.hand_over(commit, &mut self.frontier.lock())
        };
        fn hand_over(&self, commit: &mut TileCommit<T>, frontier: &mut ScheduledFrontier<T>) -> Result<()> => {
            let side = self.recon.params.sb_h4.saturating_mul(4).max(1);
            let height = self.recon.info.storage_luma_size().height();
            let end = commit.closed_rows.saturating_mul(side).min(height);
            if end > commit.sealed_rows {
                let ScheduledFrontier { sealed, sealed_rows, .. } = frontier;
                let sealed = sealed.as_mut().ok_or_else(invalid_inter_tile_scheduling_state)?;
                if commit.lent {
                    let lent = commit.workspace.take().ok_or_else(invalid_inter_tile_scheduling_state)?;
                    let scratch = sealed.return_commit_rows(lent)?;
                    if end < height { commit.workspace = Some(sealed.lend_commit_rows(end, height, scratch)?); }
                    else { commit.intra_prediction_scratch = scratch; }
                } else {
                    let ws = commit.workspace.as_ref().ok_or_else(invalid_inter_tile_scheduling_state)?;
                    sealed.copy_rows_from(ws, commit.sealed_rows..end)?;
                }
                *sealed_rows = end;
                commit.sealed_rows = end;
            }
            commit.handed_rows = commit.closed_rows;
            Ok(())
        };
        fn help_hand_over(&self, frontier: &mut ScheduledFrontier<T>) -> Result<usize> => {
            let Some(mut holder) = self.recon.commit.try_lock() else { return Ok(0); };
            match holder.as_mut() {
                Some(commit) if commit.closed_rows > commit.handed_rows && frontier.sealed.is_some() => {
                    self.hand_over(commit, frontier)?;
                    Ok(commit.handed_rows)
                }
                _ => Ok(0),
            }
        };
        pub(crate) const fn frontier_len(&self) -> usize => self.recon.frontier_rows;
        pub(crate) fn frontier(&self, backend: splot_core::simd::SimdBackend, row: usize) -> Result<ScheduledFrameProgress<T>> => {
            let mut frontier = self.frontier.lock();
            let mut progress = self.frontier_link(backend, row, &mut frontier)?;
            progress.handed_rows = self.help_hand_over(&mut frontier)?;
            Ok(progress)
        };
        fn frontier_link(&self, backend: splot_core::simd::SimdBackend, row: usize, frontier: &mut ScheduledFrontier<T>) -> Result<ScheduledFrameProgress<T>> => {
            let terminal = row.saturating_add(1) >= self.recon.frontier_rows;
            let committed_units = row.saturating_add(1).saturating_mul(self.recon.units_per_row).min(self.recon.unit_count);
            let ScheduledFrontier { sealed, sealed_rows, carry, deblock, filter, next_filter_stripe, spare_filters, .. } = &mut *frontier;
            let state = crate::filters::wienerns_lr::recon::lr_pipeline_state_error;
            let rows = sealed.as_mut().ok_or_else(state)?;
            let mut filters = core::mem::take(spare_filters);
            match deblock.as_mut() {
                Some(deblock) => {
                    self.parse_progress.take_deblock_records(deblock);
                    if let Some(safe_mi_end) = safe_deblock_mi_end(committed_units, self.recon.units_per_row, self.recon.params.sb_h4, self.recon.params.mi_rows, terminal) {
                        debug_assert!(deblock.data_reach_luma_rows(safe_mi_end.get()).min(self.recon.info.storage_luma_size().height()) <= *sealed_rows, "the frontier read a row the spine had not sealed");
                        deblock.advance_source(backend, rows, safe_mi_end.get(), self.recon.params.bit_depth)
                            .map_err(|e| crate::filters::wienerns_lr::recon::deblock_prepare_error(&e))?;
                    }
                }
                None if !rows.publish_final_rows((*sealed_rows).min(rows.unlent_luma_rows())) => return Err(state()),
                None => {}
            }
            let Some(filter) = filter.as_ref() else {
                if terminal { return Err(state()); }
                return Ok(ScheduledFrameProgress { filters, output: None, handed_rows: 0 });
            };
            let stripes = filter.as_ref().as_ref().ok_or_else(state)?.stripe_ranges().len();
            Self::push_ready_filter_jobs(filter, stripes, next_filter_stripe, rows, carry, &mut filters, false)?;
            if !terminal { return Ok(ScheduledFrameProgress { filters, output: None, handed_rows: 0 }); }
            Self::finish_frontier(frontier, filters)
        };
        fn push_ready_filter_jobs(
            filter: &crate::filters::wienerns_lr::recon::OwnedFilterShell<T>, stripes: usize,
            next_filter_stripe: &mut usize, rows: &mut crate::pipeline::frame_progress::FrontierRows<T>,
            carry: &mut crate::filters::wienerns_lr::recon::StripeCarry<T>,
            filters: &mut Vec<crate::filters::wienerns_lr::recon::OwnedFilterJob<T>>, require_all: bool,
        ) -> Result<()> => {
            while *next_filter_stripe < stripes {
                let Some(job) = crate::filters::wienerns_lr::recon::OwnedFilterSetup::window_job(filter, *next_filter_stripe, rows, carry)? else {
                    if require_all { return Err(crate::filters::wienerns_lr::recon::lr_pipeline_state_error()); }
                    break;
                };
                filters.try_reserve(1).map_err(|_| inter_allocation!("inter admission filter jobs"))?;
                filters.push(job);
                *next_filter_stripe += 1;
            }
            Ok(())
        };
        pub(crate) fn recycle_filter_jobs(&self, mut spent: Vec<crate::filters::wienerns_lr::recon::OwnedFilterJob<T>>) => {
            spent.clear();
            let mut frontier = self.frontier.lock();
            if spent.capacity() > frontier.spare_filters.capacity() { frontier.spare_filters = spent; }
        };
        fn finish_frontier(frontier: &mut ScheduledFrontier<T>, mut filters: Vec<crate::filters::wienerns_lr::recon::OwnedFilterJob<T>>) -> Result<ScheduledFrameProgress<T>> => {
            let err = crate::filters::wienerns_lr::recon::lr_pipeline_state_error;
            let filter = frontier.filter.take().ok_or_else(err)?;
            let setup = filter.as_ref().as_ref().ok_or_else(err)?;
            if let Some(deblock) = frontier.deblock.take() { setup.restore_deblock_records(deblock.finish())?; }
            let rows = frontier.sealed.as_mut().ok_or_else(err)?;
            Self::push_ready_filter_jobs(&filter, setup.stripe_ranges().len(), &mut frontier.next_filter_stripe, rows, &mut frontier.carry, &mut filters, true)?;
            frontier.sealed = None;
            Ok(ScheduledFrameProgress { filters, handed_rows: 0, output: Some(crate::filters::wienerns_lr::recon::OwnedFilterFinish { setup: filter }) })
        };
        /// Commits unit `index`; returns the frontier rows handed over and whether a motion band published.
        /// Commits unit `index`, or returns `None` when a helper running one of its chunks owes the commit;
        /// the caller rechecks after releasing the row, as a helper that finished first found it held.
        pub(crate) fn commit(&self, backend: splot_core::simd::SimdBackend, index: usize, stage: &splot_parallel::ParallelStage, worker: usize) -> Result<Option<(usize, bool)>> => {
            let Some((mut commit, published)) = self.recon.commit_unit(backend, index, stage, &self.parse_progress, worker)? else { return Ok(None); };
            if commit.closed_rows > commit.handed_rows { self.seal_committed_rows(&mut commit)?; }
            let handed = commit.handed_rows;
            let deferred = commit.closed_rows > handed;
            if commit.next == self.recon.unit_count && ((commit.lent && commit.workspace.is_some()) || handed != self.recon.frontier_rows) {
                return Err(invalid_inter_tile_scheduling_state());
            }
            restore_active_commit(&self.recon.commit, commit)?;
            if deferred { return Ok(Some((handed.max(self.help_hand_over(&mut self.frontier.lock())?), published))); }
            Ok(Some((handed, published)))
        };
    }
}

inter_fns! {
    fn take_active_commit[T: ReconSample](holder: &Mutex<Option<TileCommit<T>>>) -> Result<TileCommit<T>> =>
        holder.lock().take().ok_or_else(invalid_inter_tile_scheduling_state);
    fn restore_active_commit[T: ReconSample](holder: &Mutex<Option<TileCommit<T>>>, state: TileCommit<T>) -> Result<()> =>
        crate::support::decode_buffers::restore_slot(holder, state, invalid_inter_tile_scheduling_state);
    pub(in crate::prediction::inter::block) fn project_temporal_band(
        backend: splot_core::simd::SimdBackend, plan: &TemporalBandPlan, temporal: &TemporalMvContext,
        reference_fields: &[Option<MotionFieldHandle>], index: usize,
    ) -> Result<()> => {
        for (slot, band) in plan.requirements(index) {
            let pub_ = reference_fields.get(slot).and_then(Option::as_ref).and_then(|f| f.band_publication(band))
                .ok_or(DecodeHeaderStateError::InvalidInterTileSchedulingState)?;
            if pub_.is_none() { return Err(DecodeReferenceStateError::MissingMotionFieldBandPublication { slot, band }.into()); }
        }
        plan.project(backend, temporal, index, |slot, band| reference_fields.get(slot)?.as_ref()?.band(band))
    };
    fn retire_units[T: ReconSample](units: &mut [ReconUnit<T>]) => {
        for b in units {
            b.row.get_mut().take();
            b.planned.take();
            for chunk in &mut b.chunks {
                chunk.plan.take();
                let out = chunk.out.get_mut();
                (out.surface, out.error, out.ran) = (None, None, false);
                out.temporal.clear();
            }
        }
    };
    fn reset_units[T: ReconSample](storage: &mut Vec<ReconUnit<T>>, units: usize, chunk_slots: usize) -> Result<()> => {
        storage.try_reserve(units.saturating_sub(storage.len())).map_err(|_| inter_allocation!("inter admission unit slots"))?;
        storage.resize_with(storage.len().max(units), ReconUnit::default);
        for unit in &mut storage[..units] {
            debug_assert!(unit.row.get_mut().is_none() && unit.planned.get().is_none());
            unit.chunks.try_reserve(chunk_slots.saturating_sub(unit.chunks.len())).map_err(|_| inter_allocation!("inter admission chunk slots"))?;
            unit.chunks.resize_with(unit.chunks.len().max(chunk_slots), ChunkSlot::default);
        }
        Ok(())
    };
    const fn closed_frontier_rows(committed: usize, unit_count: usize, units_per_row: usize, frontier_rows: usize) -> usize => {
        if committed >= unit_count { return frontier_rows; }
        let closed = match units_per_row { 0 => 0, u => committed / u };
        if closed < frontier_rows { closed } else { frontier_rows }
    };
    fn safe_deblock_mi_end(completed_units: usize, units_per_row: usize, sb_h4: usize, mi_rows: usize, terminal: bool) -> Option<core::num::NonZeroUsize> => {
        if terminal { return core::num::NonZeroUsize::new(mi_rows); }
        let rows = completed_units.checked_div(units_per_row).unwrap_or_default();
        core::num::NonZeroUsize::new(rows.saturating_mul(sb_h4).min(mi_rows).saturating_sub(RECON_READ_LEAD_MI_ROWS))
    };
    fn resolve_row_in_band(
        resolve: &mut ScheduledResolve, row: &mut ReconRow, geometry: &TileGeometry,
        (sequence, core, params): (&SequenceHeader, &FrameHeaderCore, &TileWalkParams), temporal_view: &TemporalMvView<'_>,
        projected_end: usize, final_band: bool,
    ) -> Result<bool> => {
        if !final_band && row.superblocks.iter().filter_map(|sb| sb.origin[0].checked_add(params.sb_h4)).any(|end4| end4.div_ceil(2) > projected_end) {
            return Ok(false);
        }
        let ScheduledResolve { grids, states, .. } = resolve;
        let (Some(grid), Some(state), Some(tile)) = (grids.get_mut(row.tile), states.get_mut(row.tile), geometry.tiles.get(row.tile)) else {
            return Err(invalid_inter_tile_scheduling_state());
        };
        row.replay_flags(grid, params.frame_mv_precision())?;
        state.resolve_unit(grid, (sequence, core, params), temporal_view, row.superblocks.len(), row, tile.tile_offset)?;
        Ok(true)
    };
    fn prepare_frame_deblock(
        sequence: &SequenceHeader, core: &FrameHeaderCore, params: &TileWalkParams,
        storage: crate::filters::deblock::OwnedDeblockRecords,
        quant_deltas: crate::filters::deblock::DeblockQuantDeltas, lossless_cells: Option<[Vec<bool>; 2]>,
    ) -> Result<Option<crate::filters::deblock::FrameDeblock>> => {
        let Some(filter) = core.deblocking_filter_params else { return Ok(None); };
        let (sx, sy) = sequence.general.chroma_format_idc.subsampling();
        let mut deblock = crate::filters::deblock::FrameDeblock::prepare_owned(
            storage, params.mi_rows, params.mi_cols, filter, core.tile_info.clone(),
            sequence.filter.is_some_and(|f| f.disable_loopfilters_across_tiles),
            quant_deltas, (usize::from(sx), usize::from(sy)),
        );
        if let Some(deblock) = deblock.as_mut() {
            deblock.arm_streamed_facts().map_err(|e| crate::filters::wienerns_lr::recon::deblock_prepare_error(&e))?;
            if let Some(cells) = lossless_cells {
                deblock.enable_lossless_grid(cells).map_err(|e| crate::filters::wienerns_lr::recon::deblock_prepare_error(&e))?;
            }
        }
        Ok(deblock)
    };
    fn prepare_scheduled_motion(
        grids: &mut Vec<NeighbourMvGrid>, tiles: &[GeometryTile], sb_h4: usize,
        motion_field: TemporalMotionField, units: usize, units_per_row: usize, motion_handle: &MotionFieldHandle,
    ) -> Result<Vec<NeighbourMvGrid>> => {
        grids.truncate(tiles.len());
        grids.try_reserve(tiles.len() - grids.len()).map_err(|_| inter_allocation!("inter admission MV grids"))?;
        grids.resize_with(tiles.len(), NeighbourMvGrid::default);
        for (grid, tile) in grids.iter_mut().zip(tiles) {
            grid.reset_for_tile(tile.mi_rows.clone(), tile.mi_cols.clone(), sb_h4, NeighbourGridMode::Motion)
                .map_err(|e| inter_tile_grid_error(&e, "inter admission MV grid"))?;
        }
        motion_handle.begin_units(motion_field, units, units_per_row)?;
        Ok(core::mem::take(grids))
    };
    #[expect(clippy::too_many_arguments)]
    fn prepare_scheduled_tile_meta(
        grids: &mut Vec<NeighbourMvGrid>, states: &mut Vec<TileResolveState>,
        params: &TileWalkParams, sequence: &SequenceHeader, core: &FrameHeaderCore,
        info: splot_recon::DecodedFrameInfo, motion_field: TemporalMotionField,
        motion_handle: &MotionFieldHandle, parse_progress: &super::ParseProgress,
    ) -> Result<PreparedTileMeta> => {
        let geometry = parse_progress.geometry().ok_or_else(invalid_inter_tile_scheduling_state)?;
        let unit_count = geometry.unit_count;
        let quantizer = FrameQuantizerSnapshot::capture();
        let units_per_row = geometry.mi_cols.end.min(params.mi_cols).saturating_sub(geometry.mi_cols.start).div_ceil(params.sb_h4);
        let resolve_grids = prepare_scheduled_motion(grids, &geometry.tiles, params.sb_h4, motion_field, unit_count.saturating_sub(1), units_per_row, motion_handle)?;
        if unit_count == 0 { return Err(invalid_inter_tile_scheduling_state()); }
        let mut prepass_block_decoded = TileBlockDecodedState::default();
        super::reset_tile_block_decoded(&mut prepass_block_decoded, sequence.general.chroma_format_idc, params, geometry.mi_cols.end, geometry.mi_rows.end)?;
        let bounds = super::luma_rect(&geometry.mi_rows, &geometry.mi_cols, info.storage_luma_size())?;
        let mut resolve_states = core::mem::take(states);
        resolve_states.truncate(geometry.tiles.len());
        resolve_states.try_reserve(geometry.tiles.len() - resolve_states.len()).map_err(|_| inter_allocation!("inter admission resolve banks"))?;
        resolve_states.resize_with(geometry.tiles.len(), TileResolveState::default);
        for (state, tg) in resolve_states.iter_mut().zip(&geometry.tiles) {
            state.reset_for_tile(sequence, core, tg.mi_rows.clone(), tg.mi_cols.clone(), params.sb_h4);
        }
        Ok(PreparedTileMeta { geometry, unit_count, units_per_row, quantizer, resolve_grids, prepass_block_decoded, bounds, resolve_states })
    };
    #[expect(clippy::too_many_arguments)]
    pub(in crate::prediction::inter::block) fn prepare_scheduled_tile[T: ReconSample](
        reusable: &mut ScheduledTileWorkspace<T>, workers: Arc<InterReconScratchPool<T>>,
        params: TileWalkParams, sequence: Arc<SequenceHeader>, core: Arc<FrameHeaderCore>,
        temporal: Arc<TemporalMvContext>, reference: Arc<InterReferenceState<T>>, ref_frame_idx: RefIdxBuf,
        workspace: Option<CurrentFrameWorkspace<T>>, progress: &Arc<crate::pipeline::frame_progress::FrameProgress<T>>,
        filter_count: usize, motion_field: TemporalMotionField, motion_handle: MotionFieldHandle,
        temporal_plan: TemporalBandPlan, parse_progress: Arc<super::ParseProgress>,
    ) -> Result<ScheduledTileRecon<T>> => {
        let (info, kernels) = (progress.info(), progress.kernels());
        let PreparedTileMeta { geometry, unit_count, units_per_row, quantizer, resolve_grids, prepass_block_decoded, bounds, resolve_states } =
            prepare_scheduled_tile_meta(&mut reusable.grids, &mut reusable.resolve_states, &params, &sequence, &core, info, motion_field, &motion_handle, &parse_progress)?;
        let mut units = core::mem::take(&mut reusable.units);
        let chunk_slots = super::chunks::chunk_slots(params.sb_h4);
        reset_units(&mut units, unit_count, chunk_slots)?;
        let mut sealed = progress.frontier_rows().ok_or_else(invalid_inter_tile_scheduling_state)?;
        let (workspace, lent) = if super::super::global_intrabc_enabled(core.intrabc) {
            (Some(workspace.ok_or_else(invalid_inter_tile_scheduling_state)?), false)
        } else {
            if workspace.is_some() { return Err(invalid_inter_tile_scheduling_state()); }
            let scratch = core::mem::take(&mut reusable.intra_prediction_scratch);
            (Some(sealed.lend_commit_rows(0, info.storage_luma_size().height(), scratch)?), true)
        };
        let mut carry = core::mem::take(&mut reusable.carry);
        carry.clear();
        Ok(ScheduledTileRecon {
            recon: TileRecon {
                chunk_slots, unit_count, units_per_row, units,
                frontier_rows: unit_count.div_ceil(units_per_row.max(1)).max(1), geometry,
                commit: Mutex::new(Some(TileCommit {
                    next: 0, handed_rows: 0, sealed_rows: 0, closed_rows: 0,
                    ordered: reusable.ordered.take().unwrap_or_default(), workspace, lent,
                    intra_prediction_scratch: splot_recon::IntraPredictionScratch::new(),
                    block_decoded: TileBlockDecodedState::default(), block_decoded_tile: None, decoded_any: false,
                })),
                info, kernels, bounds, workers, prepass_block_decoded, motion: motion_handle, params,
                quantizer, temporal, reference, ref_frame_idx, sequence, core,
                initial_cdfs: reusable.initial_cdfs.take(),
            },
            filter_count,
            frontier: Mutex::new(ScheduledFrontier {
                sealed: Some(sealed), sealed_rows: 0, carry, deblock: None, filter: None,
                next_filter_stripe: 0, spare_filters: core::mem::take(&mut reusable.filters),
            }),
            resolve: Mutex::new(ScheduledResolve {
                next: 0, chunks: Vec::new(), tip_units: Vec::new(), grids: resolve_grids, states: resolve_states,
            }),
            temporal_plan, parse_progress, payload: Mutex::new(None),
        })
    };
}

#[cfg(test)]
mod tests {
    use super::{TileCommit, project_temporal_band, safe_deblock_mi_end, take_active_commit};
    use crate::prediction::inter::MotionFieldLayout;
    use parking_lot::Mutex;
    use std::sync::Arc;

    macro_rules! helpers { ($($item:item)*) => { $($item)* }; }
    macro_rules! test_fns { ($(fn $n:ident() $(-> $r:ty)? $b:block)*) => { $(#[test] fn $n() $(-> $r)? $b)* }; }

    helpers! {
        struct TemporalCase {
            plan: super::TemporalBandPlan, temporal: super::TemporalMvContext,
            fields: Vec<Option<super::MotionFieldHandle>>, source: super::TemporalMotionField,
        }
        fn temporal_case() -> Result<TemporalCase, &'static str> {
            let layout = MotionFieldLayout::new(16, 16, 16).ok_or("layout")?;
            let source = super::TemporalMotionField::new_with_metadata(16, 16, true, (64, 64), &[Some(3)]).ok_or("src")?;
            let other = super::TemporalMotionField::new_with_metadata(16, 16, true, (64, 64), &[Some(1)]).ok_or("other")?;
            let (meta, lays) = (vec![Some(source.metadata()), Some(other.metadata())], vec![Some(source.layout()), Some(other.layout())]);
            let mut temporal = super::TemporalMvContext::empty();
            let mut rs = splot_core::headers::frame::ReferenceHeaderState::empty(2);
            for (i, oh) in [(0, 1), (1, 3)] { rs.slots[i] = splot_core::headers::frame::RefSlotState::Valid(splot_core::headers::frame::RefSlotFacts::minimal(64, 64, oh)); }
            let cfg = super::TemporalProjectionConfig { frame_size: (64, 64), step: 1, unit_size8: 8, enable_tip: true, enable_trajectory: false, reduced: true, bru_ref: None };
            let plan = temporal.begin_banded_refresh(layout, 2, cfg, &[0, 1], &rs, &meta, &lays, None, false, false).ok_or("plan")?;
            if !plan.requirements(0).eq([(0, 0)]) { return Err("expected one source-band requirement"); }
            let handle = super::MotionFieldHandle::pending_with_layout(source.layout());
            handle.publish_metadata(source.metadata());
            Ok(TemporalCase { plan, temporal, fields: vec![Some(handle)], source })
        }
        fn frontier(done: usize, per_row: usize, sb_h4: usize, mi_rows: usize, terminal: bool) -> Option<usize> {
            safe_deblock_mi_end(done, per_row, sb_h4, mi_rows, terminal).map(core::num::NonZeroUsize::get)
        }
    }

    test_fns! {
        fn every_frontier_link_is_handed_over_exactly_once_in_order() {
            for (uc, upr) in [(136usize, 15usize), (135, 15), (9, 3), (1, 1), (7, 4)] {
                let (rows, mut handed) = (uc.div_ceil(upr).max(1), 0);
                for done in 1..=uc {
                    let closed = super::closed_frontier_rows(done, uc, upr, rows);
                    assert!(closed >= handed && closed <= rows);
                    handed = closed;
                }
                assert_eq!(handed, rows);
            }
            assert_eq!((super::closed_frontier_rows(135, 136, 15, 10), super::closed_frontier_rows(136, 136, 15, 10)), (9, 10));
        }

        fn scheduled_retirement_batches_frontiers_and_motion_guards() -> Result<(), Box<dyn std::error::Error>> {
            let mut ws = super::ScheduledTileWorkspace::<u8>::default();
            let mut reference = super::InterReferenceState::with_slot_count(1)?;
            let info = splot_recon::DecodedFrameInfo::new(splot_recon::OutputIndex::new(0), splot_recon::BitDepth::Eight, splot_recon::PixelFormat::Monochrome, splot_recon::PlaneSize::new(8, 8)?, splot_recon::PlaneRect::new(0, 0, 8, 8)?)?;
            let (slot, writer) = crate::pipeline::inflight::RefFrameSlot::<u8>::pending(info)?;
            drop(writer);
            reference.put(splot_recon::ReferenceSlot::new(0)?, slot.share())?;
            assert!(!slot.is_sole_handle());
            reference.header_state.slots[0] = splot_core::headers::frame::RefSlotState::Valid(splot_core::headers::frame::RefSlotFacts::minimal(8, 8, 0));
            let layout = MotionFieldLayout::new(2, 2, 16).ok_or("layout")?;
            let handle = super::MotionFieldHandle::pending_with_layout(layout);
            reference.ref_motion_fields.push(Some(handle.clone())).ok_or("push")?;
            assert_eq!(handle.owner_count(), 2);
            let reference = Arc::new(reference);
            let id = Arc::as_ptr(&reference);
            ws.reference = Some(reference);
            let held = Arc::clone(ws.reference.as_ref().ok_or("ref")?);
            assert!(!ws.retire_reference_handles() && held.header_state.active_len() == 1);
            drop(held);
            assert!(ws.retire_reference_handles());
            let ret = ws.reference.as_ref().ok_or("ret")?;
            assert_eq!((Arc::as_ptr(ret), handle.owner_count()), (id, 1));
            assert!(ret.frame(splot_recon::ReferenceSlot::new(0)?).is_none() && ret.frame_info(0).is_none() && ret.ref_motion_fields.is_empty() && slot.is_sole_handle());

            let mut batches = Vec::new();
            super::reset_units::<u8>(&mut batches, 65, 4)?;
            let storage = batches.as_ptr();
            for (units, slots) in [(65, 4), (3, 1), (65, 4)] {
                super::reset_units(&mut batches, units, slots)?;
                assert_eq!((batches.as_ptr(), batches.len()), (storage, 65));
                for b in &mut batches[..units] {
                    assert!(b.planned.get().is_none() && b.chunks.len() >= slots && b.chunks.iter().all(|c| c.plan.get().is_none()));
                    *b.row.get_mut() = Some(super::ReconRow::default());
                    b.planned.set(1).unwrap();
                    b.chunks[0].out.get_mut().ran = true;
                }
                super::retire_units(&mut batches[..units]);
                assert!(batches.iter_mut().all(|b| b.row.get_mut().is_none() && !b.chunks[0].out.get_mut().ran));
            }

            let tc1 = temporal_case()?;
            let err1 = crate::test_support::with_auto_backend!(b => project_temporal_band(b, &tc1.plan, &tc1.temporal, &tc1.fields, 0)).unwrap_err();
            assert!(matches!(err1, crate::DecodeError::HeaderState { source: crate::DecodeHeaderStateError::InvalidInterTileSchedulingState }) && crate::DecodeDiagnosticReport::from_decode_error(&err1).is_none());

            let tc2 = temporal_case()?;
            tc2.fields[0].as_ref().ok_or("h")?.fail();
            let err2 = crate::test_support::with_auto_backend!(b => project_temporal_band(b, &tc2.plan, &tc2.temporal, &tc2.fields, 0)).unwrap_err();
            assert!(matches!(err2, crate::DecodeError::ReferenceState { source: crate::DecodeReferenceStateError::MissingMotionFieldBandPublication { slot: 0, band: 0 } }) && crate::DecodeDiagnosticReport::from_decode_error(&err2).is_none());

            let tc3 = temporal_case()?;
            let h3 = tc3.fields[0].as_ref().ok_or("h")?;
            h3.publish(tc3.source);
            h3.fail();
            assert!(matches!(h3.band_publication(0), Some(Some(_))));
            crate::test_support::with_auto_backend!(b => project_temporal_band(b, &tc3.plan, &tc3.temporal, &tc3.fields, 0))?;
            let mut again = false;
            crate::test_support::with_auto_backend!(b => tc3.plan.project(b, &tc3.temporal, 0, |_, _| { again = true; None }))?;
            assert!(!again);

            let holder = Mutex::new(None::<TileCommit<u8>>);
            let cerr = take_active_commit(&holder).err().ok_or("commit")?;
            assert!(matches!(cerr, crate::DecodeError::HeaderState { source: crate::DecodeHeaderStateError::InvalidInterTileSchedulingState }) && crate::DecodeDiagnosticReport::from_decode_error(&cerr).is_none());

            for (bad, rr, rc) in [(true, 1..1, 0..1), (false, 0..8, 0..8)] {
                let field = super::TemporalMotionField::new(8, 8).ok_or("mf")?;
                let mh = super::MotionFieldHandle::pending_with_layout(field.layout());
                mh.publish_metadata(field.metadata());
                let obs = mh.clone();
                let res = super::prepare_scheduled_motion(&mut Vec::new(), &[super::GeometryTile { tile_offset: super::ByteOffset::new(0), mi_rows: rr, mi_cols: rc }], 16, field, 0, 1, &mh);
                if bad {
                    assert!(matches!(res, Err(crate::DecodeError::HeaderState { source: crate::DecodeHeaderStateError::InvalidInterTileConstructionState })) && obs.band(0).is_none() && obs.field().is_none());
                } else {
                    res?;
                    assert!(obs.band(0).is_some() && obs.field().is_some());
                }
            }

            for (done, exp) in [None, Some(10), Some(26), Some(42)].into_iter().enumerate() { assert_eq!(frontier(done, 1, 16, 64, false), exp); }
            assert_eq!(frontier(4, 1, 16, 64, true), Some(64));
            for done in 0..3 { assert_eq!(frontier(done, 3, 16, 64, false), None); }
            for done in 3..6 { assert_eq!(frontier(done, 3, 16, 64, false), Some(10)); }
            for (d, upr, sb, mr, exp) in [(6, 3, 16, 64, Some(26)), (9, 3, 16, 64, Some(42)), (12, 3, 16, 64, Some(58)), (15, 3, 16, 60, Some(54)), (1, 1, 4, 64, None), (2, 1, 4, 64, Some(2))] {
                assert_eq!(frontier(d, upr, sb, mr, false), exp);
            }
            let fixture: &[u8] = include_bytes!("../../../../../../../tests/conformance/vectors/valid/syn-orderhint-wrap-64x64.ivf");
            let (sequence, core) = crate::prediction::inter::test_support::fixture_sequence_and_key_core(fixture);
            let empty_ref = super::InterReferenceState::<u8>::empty()?;
            let ref_facts = super::super::FrameRefFacts::new(&core, &empty_ref, &[], 0);
            let temporal = super::TemporalMvContext::empty();
            let backend = splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Auto)?.backend();
            let (mut scratch, mut block_decoded, mut exp_ord, mut dec_any) = (super::deferred_recon::InterReconScratch::<u8>::default(), super::TileBlockDecodedState::default(), 0, true);
            let shared = super::deferred_recon::ReconShared::new(splot_core::span::ByteOffset::new(0), &temporal, &empty_ref, (&[], &ref_facts), &sequence, &core, false, false, splot_recon::BitDepth::Eight);
            assert!(super::pixel_commit::replay_recon_row::<u8, false, true>(backend, &mut super::ReconRow::default(), &mut exp_ord, &mut dec_any, |_| true, &mut scratch, None, &mut block_decoded, &shared).is_ok() && exp_ord == 1);
            let mut nonempty = super::ReconRow { ordinal: 1, superblocks: vec![super::ReconSuperblock { origin: [0, 0], entries: 0..0, allow_extra_ibc_range: false, bru_inactive: false }], ..Default::default() };
            let res = super::pixel_commit::replay_recon_row::<u8, false, true>(backend, &mut nonempty, &mut exp_ord, &mut dec_any, |_| true, &mut scratch, None, &mut block_decoded, &shared);
            assert!(matches!(res, Err(crate::DecodeError::HeaderState { source: crate::DecodeHeaderStateError::InvalidInterTileSchedulingState })));
            Ok(())
        }
    }
}
