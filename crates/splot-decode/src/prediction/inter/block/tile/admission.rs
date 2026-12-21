// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Admission-scheduled reconstruction state for one parsed tile.

use std::sync::{
    Arc,
    atomic::{AtomicU64, AtomicUsize, Ordering},
};

use parking_lot::{Condvar, Mutex};
use splot_core::headers::frame::RefIdxBuf;

use super::*;
use crate::prediction::inter::block::row_gate::RowReferenceGate;
use crate::prediction::inter::find_mv_stack::TemporalBandPlan;

const RECON_READ_LEAD_MI_ROWS: usize = 6;
const RECON_BATCH_UNITS: usize = 4;

inter_structs! {
    struct TileCommit[T: ReconSample] {
        next: usize, sealed_rows: usize, closed_rows: usize,
        ordered: Box<deferred_recon::InterReconScratch<T>>, workspace: Option<CurrentFrameWorkspace<T>>,
        lent: bool,
        block_decoded: TileBlockDecodedState, block_decoded_tile: Option<usize>, decoded_any: bool,
    }
    struct ScheduledFrontier[T: ReconSample] {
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
        next: usize, submitted_batches: usize, pending_bounds: row_gate::RowReferenceBounds,
        grids: Vec<NeighbourMvGrid>, states: Vec<TileResolveState>,
    }
    /// A batch owns its rows from ordered publication through pixel commit.
    /// The resolver publishes the bounds only after it resolves the last row.
    #[derive(Default)]
    struct BatchRows[T: ReconSample] { rows: Vec<ScheduledRow<T>>, temporal: Vec<TemporalMotionBlock> }
    #[derive(Default)]
    struct ReconBatch[T: ReconSample] {
        range: Range<usize>, rows: Mutex<BatchRows<T>>,
        bounds: std::sync::OnceLock<row_gate::RowReferenceBounds>,
    }
    pub(crate) struct ScheduledFrameProgress[T: ReconSample] {
        pub(crate) filters: Vec<crate::filters::wienerns_lr::recon::OwnedFilterJob<T>>,
        pub(crate) output: Option<crate::filters::wienerns_lr::recon::OwnedFilterFinish<T>>,
    }
    struct TileRecon[T: ReconSample] {
        batches: Vec<ReconBatch<T>>, unit_count: usize, units_per_row: usize, batches_per_row: usize, batch_count: usize,
        frontier_rows: usize, geometry: Arc<TileGeometry>, commit: Mutex<TileCommit<T>>,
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
        frontier_rows: Mutex<Option<crate::pipeline::frame_progress::FrontierRows<T>>>,
        frontier_wait: Condvar, sealed_rows: AtomicUsize, commit_row_end: AtomicUsize, precompute_row_mask: AtomicU64,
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
        batches: Vec<ReconBatch<T>>,
        filters: Vec<crate::filters::wienerns_lr::recon::OwnedFilterJob<T>>,
        reference: Option<Arc<InterReferenceState<T>>>, pub(crate) initial_cdfs: Option<Arc<FrameCdfSubset>>,
        carry: crate::filters::wienerns_lr::recon::StripeCarry<T>,
        pub(crate) recon_band: Option<CurrentFrameWorkspace<T>>,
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
        self.surfaces.lock().len()
    }

    inter_fns! {
        pub(super) fn take_surface(&self, info: splot_recon::DecodedFrameInfo, kernels: splot_recon::KernelSelection, rect: splot_recon::PlaneRect) -> splot_recon::Result<splot_recon::OwnedFrameRect<T>> => {
            let spare = {
                let mut free = self.surfaces.lock();
                let reusable = free.iter().position(|s| {
                    let h = s.luma_rect();
                    s.info() == info && h.width() == rect.width() && h.height() == rect.height()
                });
                match reusable { Some(i) => Some(free.swap_remove(i)), None => free.pop() }
            };
            let Some(mut surface) = spare else { return splot_recon::OwnedFrameRect::new(info, kernels, rect, T::default()); };
            if surface.info() != info || surface.kernels() != kernels || surface.luma_rect() != rect {
                surface.reshape(info, kernels, rect)?;
            }
            poison_reused_surface(&mut surface);
            Ok(surface)
        };
        pub(super) fn give_surface(&self, surface: splot_recon::OwnedFrameRect<T>) => {
            self.surfaces.lock().push(surface);
        };
    }
}

impl<T: ReconSample> TileRecon<T> {
    inter_fns! {
        fn batches(&self) -> &[ReconBatch<T>] => &self.batches[..self.batch_count];
        fn precompute(
            &self, backend: splot_core::simd::SimdBackend, index: usize, worker: usize, commit: &splot_parallel::Stage,
            (frontier_rows, frontier_wait, commit_row_end, precompute_row_mask): (
                &Mutex<Option<crate::pipeline::frame_progress::FrontierRows<T>>>, &Condvar, &AtomicUsize, &AtomicU64,
            ),
            parse_progress: &super::ParseProgress,
        ) -> Result<()> => {
            if self.core.frame_is_intra == Some(true) { return Ok(()); }
            let batch = self.batches().get(index).ok_or_else(invalid_inter_tile_scheduling_state)?;
            let mut ready = core::mem::take(&mut *batch.rows.lock());
            if ready.rows.len() != batch.range.len() || batch.bounds.get().is_none() { return Err(invalid_inter_tile_scheduling_state()); }
            let needs_precompute = ready.rows.iter().any(|r| r.row.has_inter && r.row.superblock.is_some());
            if needs_precompute && commit.next() != index {
                let batch_row = batch.range.start / self.units_per_row.max(1);
                let row_bit = 1u64 << (batch_row & 63);
                let side = self.params.sb_h4 * 4;
                let height = self.info.storage_luma_size().height();
                let direct_bounds = (!super::super::global_intrabc_enabled(self.core.intrabc) && commit_row_end.load(Ordering::Acquire) <= batch_row).then(|| {
                    ready.rows.iter().filter(|r| r.row.has_inter).filter_map(|r| r.row.superblock.as_ref()).fold((usize::MAX, 0usize), |(lo, hi), sb| {
                        let y0 = sb.origin[0] * 4;
                        (lo.min(y0), hi.max((y0 + side).min(height)))
                    })
                }).filter(|&(lo, hi)| lo < hi);
                let mut direct_ws = if let Some((y0, y1)) = direct_bounds {
                    let ws = frontier_rows.lock().as_mut().ok_or_else(invalid_inter_tile_scheduling_state)?.try_lend_precompute_rows(y0, y1 - y0)?;
                    if ws.is_some() { precompute_row_mask.fetch_or(row_bit, Ordering::Relaxed); }
                    ws
                } else {
                    None
                };
                let context = self.params.context(&self.sequence, &self.core, &self.reference, self.ref_frame_idx.as_slice());
                let res = self.workers.with_scratch(worker, |scratch| {
                    scratch.general_intra_mut().residual.quantizer.install_snapshot(&self.quantizer);
                    for row in &mut ready.rows {
                        if commit.next() == index { break; }
                        if !row.row.has_inter { continue; }
                        let Some(sb) = row.row.superblock.as_ref() else { continue; };
                        let tile = self.geometry.tiles.get(row.row.tile).ok_or_else(invalid_inter_tile_scheduling_state)?;
                        if let Some(ws) = direct_ws.as_mut() {
                            let start = ready.temporal.len();
                            row.surface_written = precompute_recon_row(backend, &mut row.row, &mut CurrentFrameSurface::Frame(ws), tile.tile_offset, (scratch, &mut ready.temporal), &self.prepass_block_decoded, (&self.temporal, &context));
                            row.precomputed = true;
                            row.temporal = start..ready.temporal.len();
                        } else {
                            let rect = superblock_luma_rect(self.bounds, sb.origin, self.params.sb_h4)?;
                            let mut own = self.workers.take_surface(self.info, self.kernels, rect).ok();
                            if let Some(rect) = own.as_mut() {
                                let start = ready.temporal.len();
                                row.surface_written = precompute_recon_row(backend, &mut row.row, &mut CurrentFrameSurface::OwnedRect(rect), tile.tile_offset, (scratch, &mut ready.temporal), &self.prepass_block_decoded, (&self.temporal, &context));
                                row.precomputed = true;
                                row.temporal = start..ready.temporal.len();
                            }
                            row.surface = own;
                        }
                    }
                    Ok::<_, crate::DecodeError>(())
                });
                if let Some(ws) = direct_ws.take() {
                    precompute_row_mask.fetch_and(!row_bit, Ordering::Relaxed);
                    let ret = frontier_rows.lock().as_mut().ok_or_else(invalid_inter_tile_scheduling_state)?.return_precompute_rows(ws);
                    frontier_wait.notify_all();
                    ret?;
                }
                res??;
            }
            let mut rows = batch.rows.lock();
            if !parse_progress.is_failed() { *rows = ready; }
            Ok(())
        };
        fn commit_batch(&self, backend: splot_core::simd::SimdBackend, index: usize, parse_progress: &super::ParseProgress, commit: &mut TileCommit<T>) -> Result<usize> => {
            let slot = self.batches().get(index).ok_or_else(invalid_inter_tile_scheduling_state)?;
            let mut batch = core::mem::take(&mut *slot.rows.lock());
            if batch.rows.len() != slot.range.len() || slot.range.start != commit.next { return Err(invalid_inter_tile_scheduling_state()); }
            let context = self.params.context(&self.sequence, &self.core, &self.reference, self.ref_frame_idx.as_slice());
            let mut shared = context.recon(ByteOffset::new(0), &self.temporal);
            commit.ordered.general_intra_mut().residual.quantizer.install_snapshot(&self.quantizer);
            let trailing_unit = self.unit_count - 1;
            for mut ready in batch.rows.drain(..) {
                let tile = self.geometry.tiles.get(ready.row.tile).ok_or_else(invalid_inter_tile_scheduling_state)?;
                if commit.block_decoded_tile != Some(ready.row.tile) {
                    super::reset_tile_block_decoded(&mut commit.block_decoded, self.sequence.general.chroma_format_idc, &self.params, tile.mi_cols.end, tile.mi_rows.end)?;
                    commit.block_decoded_tile = Some(ready.row.tile);
                }
                let motion_owed = self.params.record_motion && !ready.precomputed;
                if let Some(surface) = ready.surface.take() {
                    if ready.surface_written {
                        let ws = commit.workspace.as_mut().ok_or_else(invalid_inter_tile_scheduling_state)?;
                        surface.publish_into(ws)?;
                    }
                    self.workers.give_surface(surface);
                }
                shared.tile_offset = tile.tile_offset;
                let row = &mut ready.row;
                let start = batch.temporal.len();
                pixel_commit::replay_recon_row(
                    backend, &[], row, &mut batch.temporal, &mut commit.next, &mut commit.decoded_any, motion_owed,
                    &mut commit.ordered, commit.workspace.as_mut(), &mut commit.block_decoded, &shared,
                )?;
                if row.ordinal < trailing_unit {
                    let blocks = batch.temporal.get(if motion_owed { start..batch.temporal.len() } else { ready.temporal }).ok_or_else(invalid_inter_tile_scheduling_state)?;
                    self.motion.commit_ordered_unit(row.ordinal, trailing_unit, self.units_per_row, blocks)?;
                }
                parse_progress.return_row_buffers(ready.row);
            }
            batch.temporal.clear();
            *slot.rows.lock() = batch;
            if commit.next == self.unit_count && !commit.decoded_any { return Err(no_decoded_block_error()); }
            Ok(closed_frontier_rows(commit.next, self.unit_count, self.units_per_row, self.frontier_rows))
        };
    }
}

impl<T: ReconSample> ScheduledTileRecon<T> {
    inter_fns! {
        pub(crate) fn restore_payload_scratch(&self, scratch: crate::bitstream::tile_payload::TilePayloadScratch) -> Result<()> =>
            crate::support::decode_buffers::restore_slot(&self.payload, scratch, invalid_inter_tile_scheduling_state);
        pub(crate) fn retire_into(mut self, reusable: &mut ScheduledTileWorkspace<T>) => {
            retire_batches(&mut self.recon.batches[..self.recon.batch_count]);
            let resolve = self.resolve.into_inner();
            let mut filters = core::mem::take(&mut self.frontier.get_mut().spare_filters);
            filters.clear();
            let carry = core::mem::take(&mut self.frontier.get_mut().carry);
            let commit = self.recon.commit.into_inner();
            let (ordered, recon_band) = if commit.next == self.recon.unit_count && commit.closed_rows == self.recon.frontier_rows {
                (Some(commit.ordered), commit.workspace.filter(|_| !commit.lent))
            } else {
                (None, None)
            };
            *reusable = ScheduledTileWorkspace {
                payload: self.payload.into_inner().unwrap_or_default(), ordered, grids: resolve.grids,
                resolve_states: resolve.states, batches: self.recon.batches, filters,
                reference: Some(self.recon.reference), initial_cdfs: self.recon.initial_cdfs, carry,
                recon_band: recon_band.or_else(|| reusable.recon_band.take()),
            };
        };
        pub(crate) const fn len(&self) -> usize => self.recon.batch_count;
        pub(crate) const fn filter_count(&self) -> usize => self.filter_count;
        pub(crate) fn resolve_len(&self) -> usize => self.temporal_plan.len();
        pub(crate) fn resolve_ready(&self, index: usize) -> bool =>
            self.temporal_plan.sources_settled(index, &self.recon.reference.ref_motion_fields);
        pub(crate) fn skip_precompute(&self) -> bool => matches!(self.recon.core.frame_is_intra, Some(true));
        pub(crate) fn precompute_row_free(&self, index: usize) -> bool => {
            let row = index / self.recon.batches_per_row.max(1);
            row >= self.commit_row_end.load(Ordering::Relaxed) && (self.precompute_row_mask.load(Ordering::Relaxed) & (1u64 << (row & 63))) == 0
        };
        pub(crate) fn precompute(&self, backend: splot_core::simd::SimdBackend, index: usize, worker: usize, commit: &splot_parallel::Stage) -> Result<()> =>
            self.recon.precompute(backend, index, worker, commit, (&self.frontier_rows, &self.frontier_wait, &self.commit_row_end, &self.precompute_row_mask), &self.parse_progress);
        pub(crate) fn batch_ready(&self, index: usize) -> bool =>
            self.recon.batches().get(index).and_then(|b| b.bounds.get()).is_some_and(|bounds| {
                row_gate::bounds_satisfied(&self.recon.reference, &self.recon.core, self.recon.ref_frame_idx.as_slice(), bounds)
            });
        fn parse_failed(&self) -> bool => self.parse_progress.is_failed();
        pub(crate) fn project(&self, backend: splot_core::simd::SimdBackend, index: usize) -> Result<()> =>
            project_temporal_band(backend, &self.temporal_plan, &self.recon.temporal, &self.recon.reference.ref_motion_fields, index);
        pub(crate) fn resolve(&self, index: usize) -> Result<(Range<usize>, Option<usize>)> => {
            let projected_rows = self.temporal_plan.rows8(index);
            let final_band = index.saturating_add(1) == self.temporal_plan.len();
            let row_gate = RowReferenceGate::new(&self.recon.reference, &self.recon.core, self.recon.ref_frame_idx.as_slice(), self.recon.info, &self.recon.temporal);
            self.materialize_rows();
            let band_trajectories = self.recon.temporal.acquire_band_trajectories(index);
            let temporal_view = band_trajectories.view();
            let mut awaiting = None;
            let mut resolve = self.resolve.lock();
            let prev_submitted = resolve.submitted_batches;
            while resolve.next < self.recon.unit_count {
                let batch = self.recon.batches().get(resolve.submitted_batches).ok_or_else(invalid_inter_tile_scheduling_state)?;
                let mut rows = batch.rows.lock();
                let Some(ready) = rows.rows.get_mut(resolve.next - batch.range.start) else {
                    if !self.parse_failed() { awaiting = Some(resolve.next + 1); }
                    break;
                };
                if !resolve_row_in_band(&mut resolve, &mut ready.row, &self.recon.geometry, (&self.recon.sequence, &self.recon.core, &self.recon.params), &temporal_view, &row_gate, projected_rows.end, final_band)? {
                    break;
                }
                if batch.range.end == resolve.next {
                    let bounds = core::mem::take(&mut resolve.pending_bounds);
                    batch.bounds.set(bounds).map_err(|_| invalid_inter_tile_scheduling_state())?;
                    resolve.submitted_batches += 1;
                }
            }
            let ready = prev_submitted..resolve.submitted_batches;
            drop(resolve);
            if awaiting.is_some() { band_trajectories.retain(); }
            Ok((ready, awaiting))
        };
        pub(crate) fn fail_temporal(&self) => {
            self.parse_progress.fail();
            TemporalBandPlan::fail(&self.recon.temporal);
            for batch in self.recon.batches() { let mut b = batch.rows.lock(); b.rows.clear(); b.temporal.clear(); }
        };
        pub(in crate::prediction::inter::block) fn arm_deblock(
            &mut self, storage: crate::filters::deblock::OwnedDeblockRecords,
            quant_deltas: crate::filters::deblock::DeblockQuantDeltas,
        ) -> Result<()> => {
            self.frontier.get_mut().deblock = crate::filters::deblock::FrameDeblock::prepare_streamed(
                &self.recon.sequence, &self.recon.core, self.recon.params.mi_rows, self.recon.params.mi_cols,
                storage, quant_deltas,
            ).map_err(|e| crate::filters::wienerns_lr::recon::deblock_prepare_error(&e))?;
            Ok(())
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
            let mut next_batch = self.parse_progress.next_batch.lock();
            if *next_batch == self.recon.batch_count { return; }
            while let Some(batch) = self.recon.batches().get(*next_batch) {
                let range = &batch.range;
                let mut rows = batch.rows.lock();
                let need = range.len().saturating_sub(rows.rows.len());
                if need > 0 { self.parse_progress.take_rows(range.start + rows.rows.len(), need, |row| rows.rows.push(ScheduledRow { row, surface: None, surface_written: false, precomputed: false, temporal: 0..0 })); }
                if rows.rows.len() < range.len() { break; }
                *next_batch += 1;
                drop(rows);
                parking_lot::MutexGuard::bump(&mut next_batch);
            }
            drop(next_batch);
            if let Some(mut frontier) = self.frontier.try_lock() && let Some(deblock) = frontier.deblock.as_mut() {
                self.parse_progress.take_deblock_records(deblock);
            }
        };
        fn seal_committed_rows(&self, commit: &mut TileCommit<T>, closed_rows: usize) -> Result<()> => {
            let height = self.recon.info.storage_luma_size().height();
            let end = closed_rows.saturating_mul(self.recon.params.sb_h4.saturating_mul(4).max(1)).min(height);
            if end > commit.sealed_rows {
                let mut guard = self.frontier_rows.lock();
                let sealed = guard.as_mut().ok_or_else(invalid_inter_tile_scheduling_state)?;
                if commit.lent {
                    let lent = commit.workspace.take().ok_or_else(invalid_inter_tile_scheduling_state)?;
                    sealed.return_commit_rows(lent)?;
                    if self.skip_precompute() && end < height { commit.workspace = Some(sealed.lend_commit_rows(end, height)?); }
                } else {
                    let ws = commit.workspace.as_ref().ok_or_else(invalid_inter_tile_scheduling_state)?;
                    sealed.copy_rows_from(ws, commit.sealed_rows..end)?;
                }
                self.sealed_rows.store(end, Ordering::Release);
                commit.sealed_rows = end;
            }
            commit.closed_rows = closed_rows; Ok(())
        };
        pub(crate) const fn frontier_len(&self) -> usize => self.recon.frontier_rows;
        pub(crate) fn frontier(&self, backend: splot_core::simd::SimdBackend, row: usize) -> Result<ScheduledFrameProgress<T>> => {
            let mut frontier = self.frontier.lock();
            let terminal = row.saturating_add(1) >= self.recon.frontier_rows;
            let committed_units = row.saturating_add(1).saturating_mul(self.recon.units_per_row).min(self.recon.unit_count);
            let sealed_rows = self.sealed_rows.load(Ordering::Acquire);
            let ScheduledFrontier { carry, deblock, filter, next_filter_stripe, spare_filters } = &mut *frontier;
            let state = crate::filters::wienerns_lr::recon::lr_pipeline_state_error;
            let mut filters = core::mem::take(spare_filters);
            if let Some(deblock) = deblock.as_mut() {
                self.parse_progress.take_deblock_records(deblock);
                if let Some(safe_mi_end) = safe_deblock_mi_end(committed_units, self.recon.units_per_row, self.recon.params.sb_h4, self.recon.params.mi_rows, terminal) {
                    debug_assert!(deblock.data_reach_luma_rows(safe_mi_end.get()).min(self.recon.info.storage_luma_size().height()) <= sealed_rows, "the frontier read a row the spine had not sealed");
                    deblock.advance_source_locked(backend, &self.frontier_rows, safe_mi_end.get(), self.recon.params.bit_depth)
                        .map_err(|e| crate::filters::wienerns_lr::recon::deblock_prepare_error(&e))?;
                }
            } else {
                let mut guard = self.frontier_rows.lock();
                let rows = guard.as_mut().ok_or_else(state)?;
                let limit = if terminal { sealed_rows } else { sealed_rows.saturating_sub(1 << usize::from(self.recon.sequence.general.chroma_format_idc.subsampling().1)) };
                if !rows.publish_final_rows(limit.min(rows.unlent_luma_rows())) { return Err(state()); }
            }
            let Some(filter) = filter.as_ref() else {
                if terminal { return Err(state()); }
                return Ok(ScheduledFrameProgress { filters, output: None });
            };
            let stripes = filter.as_ref().as_ref().ok_or_else(state)?.stripe_ranges().len();
            {
                let mut guard = self.frontier_rows.lock();
                let rows = guard.as_mut().ok_or_else(state)?;
                Self::push_ready_filter_jobs(filter, stripes, next_filter_stripe, rows, carry, &mut filters, false)?;
            }
            if !terminal { return Ok(ScheduledFrameProgress { filters, output: None }); }
            Self::finish_frontier(&mut frontier, &self.frontier_rows, filters)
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
        fn finish_frontier(frontier: &mut ScheduledFrontier<T>, frontier_rows: &Mutex<Option<crate::pipeline::frame_progress::FrontierRows<T>>>, mut filters: Vec<crate::filters::wienerns_lr::recon::OwnedFilterJob<T>>) -> Result<ScheduledFrameProgress<T>> => {
            let err = crate::filters::wienerns_lr::recon::lr_pipeline_state_error;
            let filter = frontier.filter.take().ok_or_else(err)?;
            let setup = filter.as_ref().as_ref().ok_or_else(err)?;
            if let Some(deblock) = frontier.deblock.take() { setup.restore_deblock_records(deblock.finish())?; }
            let mut guard = frontier_rows.lock();
            let rows = guard.as_mut().ok_or_else(err)?;
            Self::push_ready_filter_jobs(&filter, setup.stripe_ranges().len(), &mut frontier.next_filter_stripe, rows, &mut frontier.carry, &mut filters, true)?;
            *guard = None;
            Ok(ScheduledFrameProgress { filters, output: Some(crate::filters::wienerns_lr::recon::OwnedFilterFinish { setup: filter }) })
        };
        pub(crate) fn commit(&self, backend: splot_core::simd::SimdBackend, index: usize) -> Result<usize> => {
            let mut commit = self.recon.commit.lock();
            let batch_row = self.recon.batches().get(index).ok_or_else(invalid_inter_tile_scheduling_state)?.range.start / self.recon.units_per_row.max(1);
            self.commit_row_end.store(batch_row + 1, Ordering::Release);
            if commit.lent && commit.workspace.is_none() {
                let sb_h = self.recon.params.sb_h4.saturating_mul(4).max(1);
                let height = self.recon.info.storage_luma_size().height();
                let (y0, y1) = (batch_row.saturating_mul(sb_h).min(height), batch_row.saturating_add(1).saturating_mul(sb_h).min(height));
                if y0 < y1 {
                    let mut guard = self.frontier_rows.lock();
                    loop {
                        let fr = guard.as_mut().ok_or_else(invalid_inter_tile_scheduling_state)?;
                        if let Some(ws) = fr.try_lend_commit_rows(y0, y1 - y0)? {
                            commit.workspace = Some(ws);
                            break;
                        }
                        self.frontier_wait.wait(&mut guard);
                    }
                }
            }
            let res = self.recon.commit_batch(backend, index, &self.parse_progress, &mut commit);
            let closed_rows = match res {
                Ok(c) => c,
                Err(e) => {
                    if commit.lent && let Some(ws) = commit.workspace.take()
                        && let Some(fr) = self.frontier_rows.lock().as_mut() { let _ = fr.return_commit_rows(ws); }
                    return Err(e);
                }
            };
            if closed_rows > commit.closed_rows { self.seal_committed_rows(&mut commit, closed_rows)?; }
            if commit.next == self.recon.unit_count && ((commit.lent && commit.workspace.is_some()) || commit.closed_rows != self.recon.frontier_rows) {
                return Err(invalid_inter_tile_scheduling_state());
            }
            Ok(commit.closed_rows)
        };
    }
}

inter_fns! {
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
    fn retire_batches[T: ReconSample](batches: &mut [ReconBatch<T>]) => {
        for b in batches { let batch = b.rows.get_mut(); batch.rows.clear(); batch.temporal.clear(); b.bounds.take(); }
    };
    fn reset_batches[T: ReconSample](storage: &mut Vec<ReconBatch<T>>, ranges: impl Iterator<Item = Range<usize>>) -> Result<usize> => {
        let mut count = 0;
        for range in ranges {
            if storage.len() == count {
                storage.try_reserve(1).map_err(|_| inter_allocation!("inter admission batch slots"))?;
                storage.push(ReconBatch::default());
            }
            let batch = &mut storage[count];
            batch.range = range;
            let rows = &mut batch.rows.get_mut().rows;
            debug_assert!(rows.is_empty());
            rows.try_reserve(batch.range.len()).map_err(|_| inter_allocation!("inter admission prepared batches"))?;
            count += 1;
        }
        Ok(count)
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
    fn recon_batch_units(units_per_row: usize, workers: usize) -> usize =>
        if units_per_row == 0 { 1 } else { units_per_row.div_ceil(workers.max(1)).clamp(1, RECON_BATCH_UNITS) };
    fn superblock_row_batches(unit_count: usize, units_per_row: usize, batch_units: usize) -> impl Iterator<Item = Range<usize>> => {
        let (row, batch) = (units_per_row.max(1), batch_units.max(1));
        (0..unit_count).step_by(row).flat_map(move |start| {
            let end = start.saturating_add(row).min(unit_count);
            (start..end).step_by(batch).map(move |first| first..first.saturating_add(batch).min(end))
        })
    };
    #[expect(clippy::too_many_arguments)]
    fn resolve_row_in_band(
        resolve: &mut ScheduledResolve, row: &mut ReconRow, geometry: &TileGeometry,
        (sequence, core, params): (&SequenceHeader, &FrameHeaderCore, &TileWalkParams), temporal_view: &TemporalMvView<'_>,
        row_gate: &RowReferenceGate<'_>, projected_end: usize, final_band: bool,
    ) -> Result<bool> => {
        if !final_band && row.superblock.as_ref().and_then(|sb| sb.origin[0].checked_add(params.sb_h4)).is_some_and(|end4| end4.div_ceil(2) > projected_end) {
            return Ok(false);
        }
        let ScheduledResolve { grids, states, .. } = resolve;
        let (Some(grid), Some(state), Some(tile)) = (grids.get_mut(row.tile), states.get_mut(row.tile), geometry.tiles.get(row.tile)) else {
            return Err(invalid_inter_tile_scheduling_state());
        };
        row.replay_flags(grid, params.frame_mv_precision())?;
        state.resolve_unit(grid, (sequence, core, params), temporal_view, &[], row, tile.tile_offset)?;
        row_gate.include_row(row, &mut resolve.pending_bounds);
        resolve.next += 1;
        Ok(true)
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
        let mut batches = core::mem::take(&mut reusable.batches);
        let batch_units = recon_batch_units(units_per_row, workers.workers.len());
        let batches_per_row = units_per_row.max(1).div_ceil(batch_units.max(1));
        let batch_count = reset_batches(&mut batches, superblock_row_batches(unit_count, units_per_row, batch_units))?;
        let mut sealed = progress.frontier_rows().ok_or_else(invalid_inter_tile_scheduling_state)?;
        let (workspace, lent) = if super::super::global_intrabc_enabled(core.intrabc) {
            (Some(workspace.ok_or_else(invalid_inter_tile_scheduling_state)?), false)
        } else {
            if workspace.is_some() { return Err(invalid_inter_tile_scheduling_state()); }
            if matches!(core.frame_is_intra, Some(true)) {
                (Some(sealed.lend_commit_rows(0, info.storage_luma_size().height())?), true)
            } else {
                (None, true)
            }
        };
        let mut carry = core::mem::take(&mut reusable.carry);
        carry.clear();
        Ok(ScheduledTileRecon {
            recon: TileRecon {
                batch_count, unit_count, units_per_row, batches_per_row, batches,
                frontier_rows: unit_count.div_ceil(units_per_row.max(1)).max(1), geometry,
                commit: Mutex::new(TileCommit {
                    next: 0, sealed_rows: 0, closed_rows: 0,
                    ordered: reusable.ordered.take().unwrap_or_default(), workspace, lent,
                    block_decoded: TileBlockDecodedState::default(), block_decoded_tile: None, decoded_any: false,
                }),
                info, kernels, bounds, workers, prepass_block_decoded, motion: motion_handle, params,
                quantizer, temporal, reference, ref_frame_idx, sequence, core,
                initial_cdfs: reusable.initial_cdfs.take(),
            },
            filter_count,
            frontier: Mutex::new(ScheduledFrontier {
                carry, deblock: None, filter: None,
                next_filter_stripe: 0, spare_filters: core::mem::take(&mut reusable.filters),
            }),
            frontier_rows: Mutex::new(Some(sealed)),
            frontier_wait: Condvar::new(), sealed_rows: AtomicUsize::new(0), commit_row_end: AtomicUsize::new(0), precompute_row_mask: AtomicU64::new(0),
            resolve: Mutex::new(ScheduledResolve {
                next: 0, submitted_batches: 0, pending_bounds: row_gate::RowReferenceBounds::default(),
                grids: resolve_grids, states: resolve_states,
            }),
            temporal_plan, parse_progress, payload: Mutex::new(None),
        })
    };
}

#[cfg(test)]
mod tests {
    use super::{TileCommit, project_temporal_band, safe_deblock_mi_end};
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
        fn test_walk_params(sequence: &super::SequenceHeader, core: &super::FrameHeaderCore, empty_ref: &super::InterReferenceState<u8>) -> super::TileWalkParams {
            super::TileWalkParams {
                #[cfg(feature = "block-evidence")] block_evidence: None,
                filter_record_needs: crate::filters::wienerns_lr::FilterRecordNeeds::default(),
                limits: crate::DecodeLimits::default(), mi_rows: 16, mi_cols: 16, sb_h4: 16, max_drl_bits_minus_1: 0,
                frame_interpolation_filter: super::FrameInterpolationFilter::Eighttap, num_total_refs: 0, reference_select: false,
                num_same_ref_compound: 0, luma_use_tcq: false, residual_use_ddt: false, bit_depth: splot_recon::BitDepth::Eight,
                enable_adaptive_mvd: false, allow_bawp: false, allow_warpmv_mode: false, allow_intrabc: false,
                allow_local_intrabc: false, frame_is_switch: false, temporal_first_frame: false, tip_ref_pair: None,
                intra_tools: crate::pipeline::general_intra::GeneralIntraFrameTools::new(sequence, core),
                segment_skip: 0, segment_globalmv: 0, skip_segment_ref: -1, seg_pre_skip: false, skip_mode_present: false,
                tip_frame_mode: super::TipFrameMode::Disabled, force_integer_mv: false, record_motion: false, mv_config: None,
                mvd_sign_derive: false, per_block_mv_precision: false,
                ref_facts: super::super::FrameRefFacts::new(core, empty_ref, &[], 0), bru_modes: None,
            }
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
            super::reset_batches::<u8>(&mut batches, super::superblock_row_batches(65, 8, 4))?;
            let storage = batches.as_ptr();
            let rows: Vec<_> = batches.iter_mut().map(|b| b.rows.get_mut().rows.as_ptr()).collect();
            for units in [65, 3, 65] {
                let active: Vec<_> = super::superblock_row_batches(units, 8, 4).collect();
                let count = super::reset_batches(&mut batches, super::superblock_row_batches(units, 8, 4))?;
                assert_eq!((count, batches.as_ptr(), batches.len()), (active.len(), storage, rows.len()));
                for ((b, range), &ptr) in batches.iter_mut().zip(active).zip(&rows) {
                    assert!(b.range == range && b.bounds.get().is_none());
                    b.bounds.set(super::row_gate::RowReferenceBounds::default()).unwrap();
                    let held = &mut b.rows.get_mut().rows;
                    assert!(held.is_empty() && held.as_ptr() == ptr && held.capacity() >= range.len());
                    held.push(super::ScheduledRow { row: super::ReconRow::default(), surface: None, surface_written: false, precomputed: false, temporal: 0..0 });
                }
                super::retire_batches(&mut batches[..count]);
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
            let bs: Vec<_> = super::superblock_row_batches(35, 15, 4).collect();
            assert_eq!(bs, [0..4, 4..8, 8..12, 12..15, 15..19, 19..23, 23..27, 27..30, 30..34, 34..35]);
            for b in &bs { assert_eq!(b.start / 15, (b.end - 1) / 15); }
            for (u, w, exp) in [(15, 4, 4), (15, 8, 2), (8, 8, 1), (5, 8, 1), (4, 12, 1), (40, 1, 4), (0, 0, 1)] { assert_eq!(super::recon_batch_units(u, w), exp); }
            for upr in 1..8 {
                for uc in 0..24 {
                    let mut next = 0;
                    for b in super::superblock_row_batches(uc, upr, 4) { assert!(b.start == next && b.end > b.start && b.len() <= 4); next = b.end; }
                    assert_eq!(next, uc);
                }
            }

            let fixture: &[u8] = include_bytes!("../../../../../../../tests/conformance/vectors/valid/syn-orderhint-wrap-64x64.ivf");
            let (sequence, core) = crate::prediction::inter::test_support::fixture_sequence_and_key_core(fixture);
            let empty_ref = super::InterReferenceState::<u8>::empty()?;
            let ref_facts = super::super::FrameRefFacts::new(&core, &empty_ref, &[], 0);
            let temporal = super::TemporalMvContext::empty();
            let backend = splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Auto)?.backend();
            let (mut scratch, mut block_decoded, mut exp_ord, mut dec_any) = (super::deferred_recon::InterReconScratch::<u8>::default(), super::TileBlockDecodedState::default(), 0, true);
            let shared = super::deferred_recon::ReconShared::new(splot_core::span::ByteOffset::new(0), &temporal, &empty_ref, (&[], &ref_facts), &sequence, &core, false, false, splot_recon::BitDepth::Eight);
            assert!(super::pixel_commit::replay_recon_row(backend, &[], &mut super::ReconRow::default(), &mut Vec::new(), &mut exp_ord, &mut dec_any, true, &mut scratch, None, &mut block_decoded, &shared).is_ok() && exp_ord == 1);
            let mut nonempty = super::ReconRow { ordinal: 1, superblock: Some(super::ReconSuperblock { origin: [0, 0], entries: 0..0, allow_extra_ibc_range: false, bru_inactive: false }), ..Default::default() };
            let res = super::pixel_commit::replay_recon_row(backend, &[], &mut nonempty, &mut Vec::new(), &mut exp_ord, &mut dec_any, true, &mut scratch, None, &mut block_decoded, &shared);
            assert!(matches!(res, Err(crate::DecodeError::HeaderState { source: crate::DecodeHeaderStateError::InvalidInterTileSchedulingState })));
            Ok(())
        }

        fn failed_terminal_commit_drops_lent_workspace_and_unpins_progress() -> Result<(), Box<dyn std::error::Error>> {
            let fixture: &[u8] = include_bytes!("../../../../../../../tests/conformance/vectors/valid/syn-orderhint-wrap-64x64.ivf");
            let (sequence, core) = crate::prediction::inter::test_support::fixture_sequence_and_key_core(fixture);
            let info = splot_recon::DecodedFrameInfo::new(splot_recon::OutputIndex::new(0), splot_recon::BitDepth::Eight, splot_recon::PixelFormat::Yuv420, splot_recon::PlaneSize::new(64, 64)?, splot_recon::PlaneRect::new(0, 0, 64, 64)?)?;
            let (slot, writer) = crate::pipeline::inflight::RefFrameSlot::<u8>::pending(info)?;
            let progress = writer.progress_handle();
            drop(writer);
            let mut sealed = progress.frontier_rows().ok_or("frontier")?;
            let lent = sealed.lend_commit_rows(0, 64)?;
            let weak = Arc::downgrade(&progress);
            drop(progress);
            let empty_ref = super::InterReferenceState::<u8>::empty()?;
            let params = test_walk_params(&sequence, &core, &empty_ref);
            let tc = temporal_case()?;
            let batch = super::ReconBatch {
                range: 0..1,
                rows: Mutex::new(super::BatchRows {
                    rows: vec![super::ScheduledRow { row: super::ReconRow::default(), surface: None, surface_written: false, precomputed: false, temporal: 0..0 }],
                    temporal: Vec::new(),
                }),
                bounds: std::sync::OnceLock::new(),
            };
            let geom = Arc::new(super::TileGeometry { mi_rows: 0..16, mi_cols: 0..16, unit_count: 1, tiles: vec![super::GeometryTile { tile_offset: super::ByteOffset::new(0), mi_rows: 0..16, mi_cols: 0..16 }] });
            let recon = super::ScheduledTileRecon {
                recon: super::TileRecon {
                    batches: vec![batch], unit_count: 1, units_per_row: 1, batches_per_row: 1, batch_count: 1, frontier_rows: 1, geometry: geom,
                    commit: Mutex::new(TileCommit { next: 0, sealed_rows: 0, closed_rows: 0, ordered: Box::default(), workspace: Some(lent), lent: true, block_decoded: super::TileBlockDecodedState::default(), block_decoded_tile: None, decoded_any: false }),
                    info, kernels: splot_recon::KernelSelection::default(), bounds: splot_recon::PlaneRect::new(0, 0, 64, 64)?,
                    workers: Arc::new(super::InterReconScratchPool::new(1)), prepass_block_decoded: super::TileBlockDecodedState::default(),
                    motion: super::MotionFieldHandle::pending_with_layout(MotionFieldLayout::new(16, 16, 16).ok_or("layout")?),
                    params, quantizer: super::FrameQuantizerSnapshot::capture(),
                    temporal: Arc::new(super::TemporalMvContext::empty()), reference: Arc::new(empty_ref),
                    ref_frame_idx: super::RefIdxBuf::default(), sequence: Arc::new(sequence), core: Arc::new(core), initial_cdfs: None,
                },
                filter_count: 0,
                frontier: Mutex::new(super::ScheduledFrontier { carry: crate::filters::wienerns_lr::recon::StripeCarry::default(), deblock: None, filter: None, next_filter_stripe: 0, spare_filters: Vec::new() }),
                frontier_rows: Mutex::new(Some(sealed)),
                frontier_wait: parking_lot::Condvar::new(), sealed_rows: std::sync::atomic::AtomicUsize::new(0), commit_row_end: std::sync::atomic::AtomicUsize::new(0), precompute_row_mask: std::sync::atomic::AtomicU64::new(0),
                resolve: Mutex::new(super::ScheduledResolve { next: 0, submitted_batches: 0, pending_bounds: super::row_gate::RowReferenceBounds::default(), grids: Vec::new(), states: Vec::new() }),
                temporal_plan: tc.plan, parse_progress: Arc::new(super::super::ParseProgress::default()), payload: Mutex::new(None),
            };
            assert!(weak.strong_count() > 1);
            let backend = splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Auto)?.backend();
            let err = recon.commit(backend, 0).unwrap_err();
            assert!(matches!(err, crate::DecodeError::HeaderState { source: crate::DecodeHeaderStateError::InvalidInterTileTraversalState }));
            let mut ws = super::ScheduledTileWorkspace::default();
            recon.retire_into(&mut ws);
            assert!(ws.recon_band.is_none() && slot.is_sole_handle() && weak.strong_count() == 1);
            Ok(())
        }
    }
}
