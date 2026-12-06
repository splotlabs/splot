// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Admission-scheduled reconstruction state for one parsed tile.
//!
//! Feature tracking: `INFRA-DECODE-PARALLEL-STAGES`,
//! `INFRA-DECODE-FRAME-PIPELINING`.

use std::sync::Arc;

use splot_core::headers::frame::RefIdxBuf;

use super::*;
use crate::prediction::inter::block::row_gate::RowReferenceGate;
use crate::prediction::inter::find_mv_stack::TemporalBandPlan;
use parking_lot::Mutex;

/// What a direct tile hands back to the decoder when its commit spine ends.
pub(super) type FinishedDirectTile<T> = (
    Box<deferred_recon::InterReconScratch<T>>,
    CurrentFrameWorkspace<T>,
    bool,
    crate::filters::wienerns_lr::FrameFilterRecords,
    TileBlockDecodedState,
);

pub(super) struct TileCommit<T: ReconSample> {
    next: usize,
    handed_rows: usize,
    /// Luma rows this spine has handed to the frontier to seal.
    sealed_rows: usize,
    /// Frontier links whose superblock rows are complete.
    closed_rows: usize,
    ordered: Box<deferred_recon::InterReconScratch<T>>,
    workspace: Option<CurrentFrameWorkspace<T>>,
    /// Whether `workspace` is lent frame rows rather than a full-frame owned band.
    lent: bool,
    intra_prediction_scratch: splot_recon::IntraPredictionScratch<T>,
    block_decoded: TileBlockDecodedState,
    /// The tile `block_decoded` is laid out for, on the scheduled spine.
    block_decoded_tile: Option<usize>,
    decoded_any: bool,
    frame_filter_records: crate::filters::wienerns_lr::FrameFilterRecords,
}

impl<T: ReconSample> TileCommit<T> {
    pub(super) fn direct(
        ordered: Box<deferred_recon::InterReconScratch<T>>,
        workspace: CurrentFrameWorkspace<T>,
        block_decoded: TileBlockDecodedState,
        decoded_any: bool,
        frame_filter_records: crate::filters::wienerns_lr::FrameFilterRecords,
    ) -> Self {
        Self {
            next: 0,
            handed_rows: 0,
            sealed_rows: 0,
            closed_rows: 0,
            ordered,
            workspace: Some(workspace),
            lent: false,
            intra_prediction_scratch: splot_recon::IntraPredictionScratch::new(),
            block_decoded,
            block_decoded_tile: None,
            decoded_any,
            frame_filter_records,
        }
    }

    pub(super) fn replay(
        &mut self,
        backend: splot_core::simd::SimdBackend,
        mut row: ReconRow,
        tile_offset: ByteOffset,
        motion: &MotionFieldUnits,
        temporal: &TemporalMvContext,
        context: &TileDecodeContext<'_, T>,
    ) -> Result<ReconRowBuffers> {
        row.return_terminal_error()?;
        if row.ordinal != self.next {
            return Err(invalid_inter_tile_scheduling_state());
        }
        let shared = deferred_recon::ReconShared::new(
            tile_offset,
            temporal,
            context.reference,
            (context.ref_frame_idx, &context.params.ref_facts),
            context.sequence,
            context.core,
            context.params.mi_rows,
            context.params.mi_cols,
            context.params.current_order_hint,
            context.params.luma_use_tcq,
            context.params.residual_use_ddt,
            context.params.bit_depth,
        );
        let workspace = self.workspace.as_mut();
        self.ordered.with_installed(|scratch| {
            pixel_commit::replay_recon_row::<T, false>(
                backend,
                &mut row,
                &mut self.next,
                &mut self.decoded_any,
                scratch,
                workspace,
                &mut self.block_decoded,
                pixel_commit::MotionTarget::Shared(motion),
                &shared,
            )?;
            Ok(row.into_buffers())
        })
    }

    pub(super) fn finish_direct(self) -> Result<FinishedDirectTile<T>> {
        let workspace = self
            .workspace
            .filter(|_| !self.lent)
            .ok_or_else(invalid_inter_tile_scheduling_state)?;
        Ok((
            self.ordered,
            workspace,
            self.decoded_any,
            self.frame_filter_records,
            self.block_decoded,
        ))
    }
}

struct CommittedBatch<T: ReconSample> {
    state: TileCommit<T>,
    terminal: bool,
}

/// The § 7.17 frontier's own storage, advanced by one ordered chain per frame.
///
/// The chain runs beside the commit spine, so it owns the frame rows the spine
/// seals into it one superblock row at a time, deblocks them in place, and
/// copies each filter stripe's input window out of them.
struct ScheduledFrontier<T: ReconSample> {
    sealed: Option<crate::pipeline::frame_progress::FrontierRows<T>>,
    /// Luma rows sealed into `sealed`, the rows the deblock may read.
    sealed_rows: usize,
    /// The window rows the next stripe shares with the last one.
    carry: crate::filters::source::DeblockedWindow<T>,
    deblock: Option<crate::filters::deblock::FrameDeblock>,
    filter: Option<crate::filters::wienerns_lr::recon::OwnedFilterShell<T>>,
    next_filter_stripe: usize,
    /// The job list a published link handed back, for the next link to fill.
    spare_filters: Vec<crate::filters::wienerns_lr::recon::OwnedFilterJob<T>>,
}

/// The resolve pass's tile-local § 7.12 state, one grid and bank set per tile.
struct ScheduledResolve {
    next: usize,
    submitted_batches: usize,
    grids: Vec<NeighbourMvGrid>,
    states: Vec<TileResolveState>,
}

fn take_active_commit<T: ReconSample>(
    holder: &Mutex<Option<TileCommit<T>>>,
) -> Result<TileCommit<T>> {
    holder
        .lock()
        .take()
        .ok_or_else(invalid_inter_tile_scheduling_state)
}

fn restore_active_commit<T: ReconSample>(
    holder: &Mutex<Option<TileCommit<T>>>,
    state: TileCommit<T>,
) -> Result<()> {
    crate::support::decode_buffers::restore_slot(holder, state, invalid_inter_tile_scheduling_state)
}

pub(in crate::prediction::inter::block) fn project_temporal_band(
    backend: splot_core::simd::SimdBackend,
    plan: &TemporalBandPlan,
    temporal: &TemporalMvContext,
    reference_fields: &[Option<MotionFieldHandle>],
    index: usize,
) -> Result<()> {
    for (slot, band) in plan.requirements(index) {
        let publication = reference_fields
            .get(slot)
            .and_then(Option::as_ref)
            .and_then(|field| field.band_publication(band))
            .ok_or(DecodeHeaderStateError::InvalidInterTileSchedulingState)?;
        if publication.is_none() {
            return Err(
                DecodeReferenceStateError::MissingMotionFieldBandPublication { slot, band }.into(),
            );
        }
    }
    plan.project(backend, temporal, index, |slot, band| {
        reference_fields.get(slot)?.as_ref()?.band(band)
    })
}

enum TileReconRow<T: ReconSample> {
    Unresolved {
        row: ReconRow,
        lease: Option<crate::support::decode_buffers::LiveUnitLease>,
        surface: Option<splot_recon::OwnedFrameRect<T>>,
    },
    Ready(ReadyReconRow<T>),
    Taken,
}

/// One lock per unit, so a precompute take, a resolve and a pull of other
/// units never wait on each other. The tile owns the slots until it retires
/// by value, which hands them to the slot's reusable workspace.
type TileRowSlots<T> = Vec<Mutex<TileReconRow<T>>>;

fn reset_row_slots<T: ReconSample>(rows: &mut TileRowSlots<T>, units: usize) -> Result<()> {
    rows.truncate(units);
    for row in &mut *rows {
        *row.get_mut() = TileReconRow::Taken;
    }
    rows.try_reserve(units - rows.len())
        .map_err(|_| inter_allocation!("inter admission rows"))?;
    rows.resize_with(units, || Mutex::new(TileReconRow::Taken));
    Ok(())
}

#[derive(Default)]
pub(in crate::prediction::inter) struct ScheduledRowSlots<T: ReconSample> {
    prepared: Mutex<Vec<Option<Vec<ReadyReconRow<T>>>>>,
    spares: Mutex<Vec<Vec<ReadyReconRow<T>>>>,
}

impl<T: ReconSample> ScheduledRowSlots<T> {
    fn reset(&mut self, batches: &[core::ops::Range<usize>]) -> Result<()> {
        let prepared = self.prepared.get_mut();
        prepared
            .try_reserve(batches.len().saturating_sub(prepared.len()))
            .map_err(|_| inter_allocation!("inter admission prepared batches"))?;
        prepared.resize_with(prepared.len().max(batches.len()), || None);
        let spares = self.spares.get_mut();
        spares
            .try_reserve(batches.len().saturating_sub(spares.len()))
            .map_err(|_| inter_allocation!("inter admission batch slots"))?;
        spares.resize_with(spares.len().max(batches.len()), Vec::new);
        for (spare, range) in spares.iter_mut().zip(batches) {
            spare.clear();
            spare
                .try_reserve(range.len())
                .map_err(|_| inter_allocation!("inter admission prepared batches"))?;
        }
        Ok(())
    }

    fn retire(&self) -> Self {
        Self {
            prepared: Mutex::new(core::mem::take(&mut *self.prepared.lock())),
            spares: Mutex::new(core::mem::take(&mut *self.spares.lock())),
        }
    }
}

/// Filter jobs made ready by one ordered frontier link.
pub(crate) struct ScheduledFrameProgress<T: ReconSample> {
    pub(crate) filters: Vec<crate::filters::wienerns_lr::recon::OwnedFilterJob<T>>,
    pub(crate) output: Option<crate::filters::wienerns_lr::recon::OwnedFilterFinish<T>>,
    /// Frontier links whose rows the link handed over for the idle spine.
    pub(crate) handed_rows: usize,
}

/// Canonical rows one ordered commit handed to the frontier chain.
pub(crate) struct ScheduledCommitProgress {
    /// Frontier links whose rows are now sealed, in chain order.
    pub(crate) frontier_rows: core::ops::Range<usize>,
    /// Whether this commit completed the frame's reconstruction.
    pub(crate) recon_complete: bool,
}

/// Resolved rows and the concrete reconstruction work they feed.
struct TileRecon<T: ReconSample> {
    /// The decode's reusable storage, for the tile scratch each commit opens.
    buffers: Option<Arc<crate::support::decode_buffers::DecodeBuffers>>,
    slots: ScheduledRowSlots<T>,
    rows: TileRowSlots<T>,
    /// Units pulled into `rows`, a prefix the pull mutex extends in order.
    pulled: core::sync::atomic::AtomicUsize,
    pull: Mutex<()>,
    unit_count: usize,
    units_per_row: usize,
    batches: Vec<core::ops::Range<usize>>,
    frontier_rows: usize,
    /// Every tile of the frame, which a unit's `tile` indexes.
    tiles: Vec<GeometryTile>,
    commit: Mutex<Option<TileCommit<T>>>,
    scratch: Mutex<Option<TileDecodeScratch<T>>>,
    /// The rest of the frame's decode scratch, parked until the tile returns.
    parked: Mutex<Option<super::super::InterDecodeScratch<T>>>,
    workers: Arc<InterReconScratchPool<T>>,
    prepass_block_decoded: TileBlockDecodedState,
    motion: MotionFieldUnits,
    params: TileWalkParams,
    quantizer: FrameQuantizerSnapshot,
    temporal: Arc<TemporalMvContext>,
    reference: Arc<InterReferenceState<T>>,
    ref_frame_idx: RefIdxBuf,
    sequence: Arc<SequenceHeader>,
    core: Arc<FrameHeaderCore>,
    initial_cdfs: Option<Arc<FrameCdfSubset>>,
}

/// Owned state shared by one admission job per parsed reconstruction unit.
pub(crate) struct ScheduledTileRecon<T: ReconSample> {
    recon: TileRecon<T>,
    filter_count: usize,
    frontier: Mutex<ScheduledFrontier<T>>,
    /// The commit's retired band or intra-prediction scratch once reconstruction completes.
    spare_band: Mutex<(
        Option<CurrentFrameWorkspace<T>>,
        splot_recon::IntraPredictionScratch<T>,
    )>,
    resolve: Mutex<ScheduledResolve>,
    info: splot_recon::DecodedFrameInfo,
    temporal_plan: TemporalBandPlan,
    parse_progress: Arc<super::ParseProgress>,
    pending_surfaces: Arc<SurfaceSource<T>>,
    payload: Mutex<Option<crate::bitstream::tile_payload::TilePayloadScratch>>,
}

/// Producer-slot storage retained after every scheduled frame reader retires.
#[derive(Default)]
pub(crate) struct ScheduledTileWorkspace<T: ReconSample> {
    pub(crate) payload: crate::bitstream::tile_payload::TilePayloadScratch,
    prepass_block_decoded: TileBlockDecodedState,
    grids: Vec<NeighbourMvGrid>,
    resolve_states: Vec<TileResolveState>,
    tiles: Vec<GeometryTile>,
    surfaces: Option<Arc<SurfaceSource<T>>>,
    motion: Option<MotionFieldUnits>,
    batches: Vec<core::ops::Range<usize>>,
    rows: TileRowSlots<T>,
    filters: Vec<crate::filters::wienerns_lr::recon::OwnedFilterJob<T>>,
    reference: Option<Arc<InterReferenceState<T>>>,
    initial_cdfs: Option<Arc<FrameCdfSubset>>,
    carry: crate::filters::source::DeblockedWindow<T>,
    /// The last global-IntraBC frame's reconstruction band.
    pub(crate) recon_band: Option<CurrentFrameWorkspace<T>>,
    /// Reusable intra-prediction scratch for lent-row scheduled frames.
    intra_prediction_scratch: splot_recon::IntraPredictionScratch<T>,
}

impl<T: ReconSample> ScheduledTileWorkspace<T> {
    pub(crate) fn initial_cdfs(&mut self) -> &mut Option<Arc<FrameCdfSubset>> {
        &mut self.initial_cdfs
    }

    pub(crate) fn producer_storage_reusable(&mut self) -> bool {
        self.initial_cdfs
            .as_mut()
            .is_none_or(|cdfs| Arc::get_mut(cdfs).is_some())
            && self.identities_reusable()
    }

    pub(crate) fn identities_reusable(&mut self) -> bool {
        self.reference
            .as_mut()
            .is_none_or(|reference| Arc::get_mut(reference).is_some())
    }

    pub(crate) fn install_identities(
        &mut self,
        core: Arc<FrameHeaderCore>,
        reference: InterReferenceState<T>,
    ) -> Result<(Arc<FrameHeaderCore>, Arc<InterReferenceState<T>>)> {
        if !self.identities_reusable() {
            return Err(invalid_inter_tile_scheduling_state());
        }
        if let Some(output) = self.reference.as_mut() {
            *Arc::get_mut(output).ok_or_else(invalid_inter_tile_scheduling_state)? = reference;
        } else {
            self.reference = Some(Arc::new(reference));
        }
        let reference = self
            .reference
            .as_ref()
            .map(Arc::clone)
            .ok_or_else(invalid_inter_tile_scheduling_state)?;
        Ok((core, reference))
    }

    pub(crate) fn retire_reference_handles(&mut self) -> bool {
        let Some(reference) = self.reference.as_mut() else {
            return true;
        };
        let Some(reference) = Arc::get_mut(reference) else {
            return false;
        };
        reference.retire_handles();
        true
    }
}

/// Hands out one reconstruction surface per superblock, lazily.
///
/// A surface is only needed between a unit's precompute and its commit, so the
/// source allocates on demand and takes published surfaces back. Interior
/// superblocks all need the same buffer and differ only in position, so a
/// returned surface is retargeted rather than reallocated: the live set follows
/// how many units are in flight instead of how many the frame has. The spare
/// surfaces are shared by every frame in flight, whose peaks do not coincide.
pub(super) struct SurfaceSource<T: ReconSample> {
    info: splot_recon::DecodedFrameInfo,
    kernels: splot_recon::KernelSelection,
    rects: Vec<splot_recon::PlaneRect>,
    free: Arc<SpareSurfaces<T>>,
}

/// The decode's spare reconstruction surfaces: a list per scheduler worker,
/// which only that worker takes from and gives to, beside a shared list that
/// takes what a worker list cannot hold.
#[derive(Default)]
pub(super) struct SpareSurfaces<T: ReconSample> {
    workers: Vec<Mutex<Vec<splot_recon::OwnedFrameRect<T>>>>,
    pub(super) shared: Mutex<Vec<splot_recon::OwnedFrameRect<T>>>,
}

/// Spare surfaces one worker list holds: two precompute batches' worth.
const WORKER_SPARE_SURFACES: usize = 2 * RECON_BATCH_UNITS;

impl<T: ReconSample> SpareSurfaces<T> {
    pub(super) fn new(workers: usize) -> Self {
        Self {
            workers: (0..workers).map(|_| Mutex::default()).collect(),
            shared: Mutex::default(),
        }
    }

    fn worker(&self, worker: usize) -> Option<&Mutex<Vec<splot_recon::OwnedFrameRect<T>>>> {
        self.workers.get(worker.checked_rem(self.workers.len())?)
    }
}

impl<T: ReconSample> SurfaceSource<T> {
    pub(super) fn new(
        info: splot_recon::DecodedFrameInfo,
        kernels: splot_recon::KernelSelection,
        rects: Vec<splot_recon::PlaneRect>,
        free: Arc<SpareSurfaces<T>>,
    ) -> Self {
        Self {
            info,
            kernels,
            rects,
            free,
        }
    }

    /// Lays this source out for another tile and lends its rectangle list,
    /// which the caller fills for the new tile.
    pub(super) fn reset(
        &mut self,
        info: splot_recon::DecodedFrameInfo,
        kernels: splot_recon::KernelSelection,
        free: Arc<SpareSurfaces<T>>,
    ) -> &mut Vec<splot_recon::PlaneRect> {
        self.info = info;
        self.kernels = kernels;
        self.free = free;
        &mut self.rects
    }

    /// Hands out the surface for `unit`, whose rectangle the frame fixed when
    /// it partitioned its superblocks. Units precompute concurrently and in no
    /// particular order, so the rectangle must follow the unit rather than a
    /// cursor.
    pub(super) fn take(
        &self,
        unit: usize,
        worker: usize,
    ) -> Option<splot_recon::Result<splot_recon::OwnedFrameRect<T>>> {
        let rect = *self.rects.get(unit)?;
        let pick = |free: &mut Vec<splot_recon::OwnedFrameRect<T>>| {
            let reusable = free.iter().position(|surface| {
                let held = surface.luma_rect();
                surface.info() == self.info
                    && held.width() == rect.width()
                    && held.height() == rect.height()
            });
            match reusable {
                Some(index) => Some(free.swap_remove(index)),
                None => free.pop(),
            }
        };
        let spare = self
            .free
            .worker(worker)
            .and_then(|own| pick(&mut own.lock()))
            .or_else(|| pick(&mut self.free.shared.lock()));
        let Some(mut surface) = spare else {
            return Some(splot_recon::OwnedFrameRect::new(
                self.info,
                self.kernels,
                rect,
                T::default(),
            ));
        };
        let laid_out = if surface.info() == self.info
            && surface.kernels() == self.kernels
            && (surface.luma_rect() == rect || surface.retarget(rect).is_ok())
        {
            Ok(())
        } else {
            surface.reshape(self.info, self.kernels, rect, T::default())
        };
        Some(laid_out.map(|()| {
            poison_reused_surface(&mut surface);
            surface
        }))
    }

    pub(super) fn give(&self, surface: splot_recon::OwnedFrameRect<T>, worker: usize) {
        if let Some(mut own) = self
            .free
            .worker(worker)
            .map(|own| own.lock())
            .filter(|own| own.len() < WORKER_SPARE_SURFACES)
        {
            own.push(surface);
            return;
        }
        self.free.shared.lock().push(surface);
    }

    #[cfg(test)]
    pub(super) fn free_len(&self) -> usize {
        self.free.shared.lock().len()
            + self
                .free
                .workers
                .iter()
                .map(|own| own.lock().len())
                .sum::<usize>()
    }
}

impl<T: ReconSample> TileRecon<T> {
    fn batch_range(&self, index: usize) -> Option<core::ops::Range<usize>> {
        self.batches.get(index).cloned()
    }

    /// The slots of `range`, if every one of them has been pulled.
    fn pulled_rows(&self, range: core::ops::Range<usize>) -> Option<&[Mutex<TileReconRow<T>>]> {
        if range.end > self.pulled.load(core::sync::atomic::Ordering::Acquire) {
            return None;
        }
        self.rows.get(range)
    }

    fn accept_resolved(
        &self,
        index: usize,
        ready: ReadyReconRow<T>,
        parse_progress: &super::ParseProgress,
    ) -> Result<()> {
        let mut slot = self
            .rows
            .get(index)
            .ok_or_else(invalid_inter_tile_scheduling_state)?
            .lock();
        if parse_progress.is_failed() {
            return Ok(());
        }
        if !matches!(*slot, TileReconRow::Taken) {
            return Err(invalid_inter_tile_scheduling_state());
        }
        *slot = TileReconRow::Ready(ready);
        Ok(())
    }

    fn precompute(
        &self,
        backend: splot_core::simd::SimdBackend,
        index: usize,
        worker: usize,
        surfaces: &SurfaceSource<T>,
        parse_progress: &super::ParseProgress,
    ) -> Result<()> {
        let range = self
            .batch_range(index)
            .ok_or_else(invalid_inter_tile_scheduling_state)?;
        {
            let prepared = self.slots.prepared.lock();
            let Some(slot) = prepared.get(index) else {
                return Err(invalid_inter_tile_scheduling_state());
            };
            if slot.is_some() {
                return Err(invalid_inter_tile_scheduling_state());
            }
        }
        let rows = self
            .pulled_rows(range)
            .ok_or_else(invalid_inter_tile_scheduling_state)?;
        let mut ready = core::mem::take(
            self.slots
                .spares
                .lock()
                .get_mut(index)
                .ok_or_else(invalid_inter_tile_scheduling_state)?,
        );
        for row in rows {
            match core::mem::replace(&mut *row.lock(), TileReconRow::Taken) {
                TileReconRow::Ready(row) => ready.push(row),
                _ => return Err(invalid_inter_tile_scheduling_state()),
            }
        }
        self.workers.with_scratch(worker, |scratch| {
            let _quantizer_scopes = self.quantizer.install_frame();
            scratch.with_installed(|scratch| {
                for row in &mut ready {
                    if row.surface.is_none() && !row.row.superblocks.is_empty() {
                        row.surface = surfaces
                            .take(row.row.ordinal, worker)
                            .transpose()
                            .ok()
                            .flatten();
                    }
                    precompute_recon_row(
                        backend,
                        row,
                        scratch,
                        &self.prepass_block_decoded,
                        &self.temporal,
                        &self.reference,
                        (self.ref_frame_idx.as_slice(), &self.params.ref_facts),
                        &self.sequence,
                        &self.core,
                        self.params.sb_h4,
                        self.params.mi_rows,
                        self.params.mi_cols,
                        self.params.current_order_hint,
                        self.params.luma_use_tcq,
                        self.params.residual_use_ddt,
                        self.params.bit_depth,
                    );
                }
            });
        })?;
        let mut prepared = self.slots.prepared.lock();
        if parse_progress.is_failed() {
            return Ok(());
        }
        let Some(slot) = prepared.get_mut(index) else {
            return Err(invalid_inter_tile_scheduling_state());
        };
        if slot.is_some() {
            return Err(invalid_inter_tile_scheduling_state());
        }
        *slot = Some(ready);
        Ok(())
    }

    fn commit_batch(
        &self,
        backend: splot_core::simd::SimdBackend,
        index: usize,
        parse_progress: &super::ParseProgress,
        surfaces: &SurfaceSource<T>,
        worker: usize,
    ) -> Result<CommittedBatch<T>> {
        let mut commit = take_active_commit(&self.commit)?;
        let batch = {
            let mut prepared = self.slots.prepared.lock();
            prepared
                .get_mut(index)
                .ok_or_else(invalid_inter_tile_scheduling_state)?
                .take()
                .ok_or_else(invalid_inter_tile_scheduling_state)?
        };
        let context = self.params.context(
            &self.sequence,
            &self.core,
            &self.reference,
            self.ref_frame_idx.as_slice(),
        );
        let mut batch = batch;
        let _quantizer_scopes = self.quantizer.install_frame();
        for mut ready in batch.drain(..) {
            if commit.block_decoded_tile != Some(ready.row.tile) {
                let tile = self
                    .tiles
                    .get(ready.row.tile)
                    .ok_or_else(invalid_inter_tile_scheduling_state)?;
                super::reset_tile_block_decoded(
                    &mut commit.block_decoded,
                    self.sequence.general.chroma_format_idc,
                    &self.params,
                    tile.mi_cols.end,
                    tile.mi_rows.end,
                )?;
                commit.block_decoded_tile = Some(ready.row.tile);
            }
            if let Some(surface) = ready.surface.take() {
                if ready.surface_written {
                    let workspace = commit
                        .workspace
                        .as_mut()
                        .ok_or_else(invalid_inter_tile_scheduling_state)?;
                    surface.publish_into(workspace)?;
                }
                surfaces.give(surface, worker);
            }
            let spent = commit.replay(
                backend,
                ready.row,
                ready.tile_offset,
                &self.motion,
                &self.temporal,
                &context,
            )?;
            parse_progress.return_row_buffers(spent);
            drop(ready.lease);
        }
        *self
            .slots
            .spares
            .lock()
            .get_mut(index)
            .ok_or_else(invalid_inter_tile_scheduling_state)? = batch;
        let terminal = commit.next == self.unit_count;
        let closed_rows = closed_frontier_rows(
            commit.next,
            self.unit_count,
            self.units_per_row,
            self.frontier_rows,
        );
        if terminal && !commit.decoded_any {
            return Err(no_decoded_block_error());
        }
        commit.closed_rows = closed_rows;
        Ok(CommittedBatch {
            state: commit,
            terminal,
        })
    }

    fn finish_commit(
        &self,
        commit: TileCommit<T>,
    ) -> (
        Option<CurrentFrameWorkspace<T>>,
        splot_recon::IntraPredictionScratch<T>,
    ) {
        let mut scratch = TileDecodeScratch::from_scheduled(commit.ordered);
        scratch.scheduled_rows = self.slots.retire();
        scratch.buffers.clone_from(&self.buffers);
        *self.scratch.lock() = Some(scratch);
        (
            (!commit.lent).then_some(commit.workspace).flatten(),
            commit.intra_prediction_scratch,
        )
    }
}

/// Parses and replays one tile one superblock row at a time through a single
/// reusable row buffer, once every reference row is settled.
#[expect(clippy::too_many_arguments)]
pub(super) fn run_ordinary_tile<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    parser: &mut TileParser<SymbolDecoder<'_>>,
    tile: &mut DecodeTileWorkUnit,
    resolve: &mut TileResolveState,
    tile_offset: ByteOffset,
    unit_count: usize,
    context: &TileDecodeContext<'_, T>,
    temporal: &TemporalMvContext,
    references: &crate::prediction::inter::PixelReferenceGate<'_, T>,
    buffers: ReconRowBuffers,
    motion: &mut MotionFieldUnits,
    commit: &mut TileCommit<T>,
) -> Result<ReconRowBuffers> {
    references.wait()?;
    let parse = context.parse();
    let temporal_view = temporal.view();
    let shared = deferred_recon::ReconShared::new(
        tile_offset,
        temporal,
        context.reference,
        (context.ref_frame_idx, &context.params.ref_facts),
        context.sequence,
        context.core,
        context.params.mi_rows,
        context.params.mi_cols,
        context.params.current_order_hint,
        context.params.luma_use_tcq,
        context.params.residual_use_ddt,
        context.params.bit_depth,
    );
    commit.ordered.with_installed(|scratch| {
        if let Some(workspace) = commit.workspace.as_mut() {
            crate::pipeline::general_intra::swap_general_intra_scratch(
                scratch.general_intra_mut(),
                workspace,
            );
        }
        let mut row = ReconRow::from_buffers(buffers);
        let records = &mut commit.frame_filter_records;
        core::mem::swap(
            &mut row.filter_records.deblock_blocks,
            &mut records.deblock_blocks,
        );
        core::mem::swap(
            &mut row.filter_records.chroma_deblock_blocks,
            &mut records.chroma_deblock_blocks,
        );
        core::mem::swap(
            &mut row.filter_records.tx_skip_records,
            &mut records.tx_skip_records,
        );
        row.filter_records.has_sub_pu = records.has_deblock_sub_pu;
        row.filter_records.direct = true;
        let result = (|| {
            let mut parsed = 0;
            let mut reached_last = false;
            while !reached_last && parsed < unit_count {
                let last =
                    parser.fill_next_unit(tile, &parse, &mut row, super::WalkSpan::Row)?;
                #[cfg(feature = "block-evidence")]
                let tile_index = tile.tile_num() as usize;
                resolve.resolve_unit(
                    &mut parser.mv_grid,
                    context,
                    &temporal_view,
                    &mut row,
                    tile_offset,
                    #[cfg(feature = "block-evidence")]
                    tile_index,
                )?;
                #[cfg(test)]
                crate::prediction::inter::find_mv_stack::neighbour_state_tests::observe_resolved_unit(
                    &parser.mv_grid,
                );
                parsed += 1;
                reached_last = last;
                if row.ordinal != commit.next {
                    return Err(invalid_inter_tile_scheduling_state());
                }
                pixel_commit::replay_recon_row::<T, true>(
                    backend,
                    &mut row,
                    &mut commit.next,
                    &mut commit.decoded_any,
                    scratch,
                    commit.workspace.as_mut(),
                    &mut commit.block_decoded,
                    pixel_commit::MotionTarget::Exclusive(motion),
                    &shared,
                )?;
            }
            if !reached_last {
                return Err(invalid_inter_tile_scheduling_state());
            }
            Ok(())
        })();
        let records = &mut commit.frame_filter_records;
        core::mem::swap(
            &mut row.filter_records.deblock_blocks,
            &mut records.deblock_blocks,
        );
        core::mem::swap(
            &mut row.filter_records.chroma_deblock_blocks,
            &mut records.chroma_deblock_blocks,
        );
        core::mem::swap(
            &mut row.filter_records.tx_skip_records,
            &mut records.tx_skip_records,
        );
        records.has_deblock_sub_pu = row.filter_records.has_sub_pu;
        row.filter_records.direct = false;
        row.filter_records.clear();
        if let Some(workspace) = commit.workspace.as_mut() {
            crate::pipeline::general_intra::swap_general_intra_scratch(
                scratch.general_intra_mut(),
                workspace,
            );
        }
        result.map(|()| row.into_buffers())
    })
}

impl<T: ReconSample> ScheduledTileRecon<T> {
    pub(crate) fn restore_payload_scratch(
        &self,
        scratch: crate::bitstream::tile_payload::TilePayloadScratch,
    ) -> Result<()> {
        crate::support::decode_buffers::restore_slot(
            &self.payload,
            scratch,
            invalid_inter_tile_scheduling_state,
        )
    }

    pub(crate) fn retire(mut self) -> ScheduledTileWorkspace<T> {
        for slot in &mut self.recon.rows {
            *slot.get_mut() = TileReconRow::Taken;
        }
        self.recon.motion.retire();
        let resolve = self.resolve.into_inner();
        let mut filters = core::mem::take(&mut self.frontier.get_mut().spare_filters);
        filters.clear();
        let carry = core::mem::take(&mut self.frontier.get_mut().carry);
        let (recon_band, intra_prediction_scratch) = self.spare_band.into_inner();
        ScheduledTileWorkspace {
            payload: self.payload.into_inner().unwrap_or_default(),
            prepass_block_decoded: self.recon.prepass_block_decoded,
            grids: resolve.grids,
            resolve_states: resolve.states,
            tiles: self.recon.tiles,
            surfaces: Some(self.pending_surfaces),
            motion: Some(self.recon.motion),
            batches: self.recon.batches,
            rows: self.recon.rows,
            filters,
            reference: Some(self.recon.reference),
            initial_cdfs: self.recon.initial_cdfs,
            carry,
            recon_band,
            intra_prediction_scratch,
        }
    }

    /// Number of independently admitted reconstruction units.
    pub(crate) const fn len(&self) -> usize {
        self.recon.batches.len()
    }

    /// Number of final-filter stripes this frame owes.
    pub(crate) const fn filter_count(&self) -> usize {
        self.filter_count
    }

    pub(crate) fn resolve_len(&self) -> usize {
        self.temporal_plan.len()
    }

    /// Whether every reference motion band step `index` projects has settled.
    pub(crate) fn resolve_ready(&self, index: usize) -> bool {
        self.temporal_plan
            .sources_settled(index, &self.recon.reference.ref_motion_fields)
    }

    /// Precomputes one admitted batch on scheduler worker `worker` without
    /// entering the ordered commit spine.
    pub(crate) fn precompute(
        &self,
        backend: splot_core::simd::SimdBackend,
        index: usize,
        worker: usize,
    ) -> Result<()> {
        self.recon.precompute(
            backend,
            index,
            worker,
            &self.pending_surfaces,
            &self.parse_progress,
        )
    }

    /// Whether batch `index` is parsed, resolved, and admitted by its
    /// references' published rows. A busy row reads as not ready: its holder
    /// is a resolve or precompute run, which notifies when it ends.
    pub(crate) fn batch_ready(&self, index: usize) -> bool {
        let Some(range) = self.recon.batch_range(index) else {
            return false;
        };
        if self.parse_progress.cell().current() < range.end {
            return false;
        }
        let mut bounds = row_gate::RowReferenceBounds::default();
        let Some(rows) = self.recon.pulled_rows(range) else {
            return false;
        };
        for row in rows {
            let Some(row) = row.try_lock() else {
                return false;
            };
            match &*row {
                TileReconRow::Ready(ready) => bounds.merge(ready.bounds),
                TileReconRow::Unresolved { .. } | TileReconRow::Taken => return false,
            }
        }
        row_gate::bounds_satisfied(
            &self.recon.reference,
            &self.recon.core,
            self.recon.ref_frame_idx.as_slice(),
            &bounds,
        )
    }

    /// Whether the § 8.2 pass failed.
    ///
    /// A failed pass drives the watermark past every threshold, so a stalled
    /// step that waited on it again would spin until the failure settles.
    fn parse_failed(&self) -> bool {
        self.parse_progress.is_failed()
    }

    /// Projects temporal band `index`. A band reads only the same band of
    /// each reference field (§ 7.9.8), so it projects ahead of the resolve.
    pub(crate) fn project(
        &self,
        backend: splot_core::simd::SimdBackend,
        index: usize,
    ) -> Result<()> {
        project_temporal_band(
            backend,
            &self.temporal_plan,
            &self.recon.temporal,
            &self.recon.reference.ref_motion_fields,
            index,
        )
    }

    pub(crate) fn resolve(&self, index: usize) -> Result<(core::ops::Range<usize>, Option<usize>)> {
        let projected_rows = self.temporal_plan.rows8(index);
        let final_band = index.saturating_add(1) == self.temporal_plan.len();
        let context = self.recon.params.context(
            &self.recon.sequence,
            &self.recon.core,
            &self.recon.reference,
            self.recon.ref_frame_idx.as_slice(),
        );
        let row_gate = RowReferenceGate::new(
            &self.recon.reference,
            &self.recon.core,
            self.recon.ref_frame_idx.as_slice(),
            self.info,
            &self.recon.temporal,
        );
        self.materialize_rows(self.recon.unit_count);
        let band_trajectories = self.recon.temporal.acquire_band_trajectories(index);
        let temporal_view = band_trajectories.view();
        let mut awaiting = None;
        let mut resolve = self.resolve.lock();
        loop {
            let next = resolve.next;
            let (mut row, lease, surface) = {
                let Some(slot) = self.recon.pulled_rows(next..next.saturating_add(1)) else {
                    if next < self.recon.unit_count && !self.parse_failed() {
                        awaiting = Some(next.saturating_add(1));
                    }
                    break;
                };
                let Some(mut slot) = slot.first().map(Mutex::lock) else {
                    break;
                };
                let TileReconRow::Unresolved { row, .. } = &*slot else {
                    break;
                };
                let row_end8 = row
                    .superblocks
                    .iter()
                    .filter_map(|superblock| {
                        superblock.origin[0].checked_add(self.recon.params.sb_h4)
                    })
                    .map(|end4| end4.div_ceil(2))
                    .max()
                    .unwrap_or(projected_rows.end);
                if !final_band && row_end8 > projected_rows.end {
                    break;
                }
                let TileReconRow::Unresolved {
                    row,
                    lease,
                    surface,
                } = core::mem::replace(&mut *slot, TileReconRow::Taken)
                else {
                    break;
                };
                (row, lease, surface)
            };
            let ScheduledResolve { grids, states, .. } = &mut *resolve;
            let (Some(grid), Some(state), Some(tile)) = (
                grids.get_mut(row.tile),
                states.get_mut(row.tile),
                self.recon.tiles.get(row.tile),
            ) else {
                return Err(invalid_inter_tile_scheduling_state());
            };
            row.replay_flags(grid, frame_mv_precision(context.core)?)?;
            row.return_terminal_error()?;
            #[cfg(feature = "block-evidence")]
            let tile_index = row.tile;
            state.resolve_unit(
                grid,
                &context,
                &temporal_view,
                &mut row,
                tile.tile_offset,
                #[cfg(feature = "block-evidence")]
                tile_index,
            )?;
            row.return_terminal_error()?;
            let bounds = row_gate.bounds_for_row(&row);
            self.recon.accept_resolved(
                next,
                ReadyReconRow {
                    row,
                    lease,
                    tile_offset: tile.tile_offset,
                    surface,
                    surface_written: false,
                    bounds,
                },
                &self.parse_progress,
            )?;
            resolve.next = resolve.next.saturating_add(1);
        }
        let ready_batches = self
            .recon
            .batches
            .partition_point(|batch| batch.end <= resolve.next);
        let ready = resolve.submitted_batches..ready_batches;
        resolve.submitted_batches = ready_batches;
        drop(resolve);
        if awaiting.is_some() {
            band_trajectories.retain();
        }
        Ok((ready, awaiting))
    }

    pub(crate) fn fail_temporal(&self) {
        self.parse_progress.fail();
        TemporalBandPlan::fail(&self.recon.temporal);
        for slot in &self.recon.rows {
            *slot.lock() = TileReconRow::Taken;
        }
        for slot in self.recon.slots.prepared.lock().iter_mut() {
            slot.take();
        }
    }

    /// Lays out the § 7.17 deblock the frontier advances over the deblock
    /// records the parse publishes, before any of them exists.
    pub(in crate::prediction::inter::block) fn arm_deblock(
        &self,
        storage: crate::filters::deblock::OwnedDeblockRecords,
        quant_deltas: crate::filters::deblock::DeblockQuantDeltas,
        lossless_cells: Option<[Vec<bool>; 2]>,
    ) -> Result<()> {
        let Some(filter) = self.recon.core.deblocking_filter_params else {
            return Ok(());
        };
        let mut deblock = crate::filters::deblock::FrameDeblock::prepare_owned(
            storage,
            self.recon.params.mi_rows,
            self.recon.params.mi_cols,
            filter,
            self.recon.core.tile_info.clone(),
            self.recon
                .sequence
                .filter
                .is_some_and(|filter| filter.disable_loopfilters_across_tiles),
            quant_deltas,
            {
                let (x, y) = self.recon.sequence.general.chroma_format_idc.subsampling();
                (usize::from(x), usize::from(y))
            },
        );
        if let Some(deblock) = deblock.as_mut() {
            deblock.arm_streamed_facts().map_err(|error| {
                crate::filters::wienerns_lr::recon::deblock_prepare_error(&error)
            })?;
            if let Some(lossless_cells) = lossless_cells {
                deblock
                    .enable_lossless_grid(lossless_cells)
                    .map_err(|error| {
                        crate::filters::wienerns_lr::recon::deblock_prepare_error(&error)
                    })?;
            }
            self.parse_progress.take_deblock_records(deblock);
        }
        self.frontier.lock().deblock = deblock;
        Ok(())
    }

    /// Hands the frontier every deblock record of the finished parse and
    /// returns the incrementally built lossless grid, if any.
    pub(in crate::prediction::inter::block) fn take_deblock_records(
        &self,
    ) -> Option<crate::filters::lossless::LosslessBlockGrid> {
        self.materialize_rows(self.recon.unit_count);
        let mut frontier = self.frontier.lock();
        let deblock = frontier.deblock.as_mut()?;
        self.parse_progress.take_deblock_records(deblock);
        deblock.take_lossless_grid()
    }

    /// Hands the frontier its final-filter setup.
    ///
    /// Reconstruction and the deblock never read it, so it arrives once the
    /// § 8.2 pass has settled the grids it is built from; until then the
    /// frontier deblocks without releasing filter stripes.
    pub(in crate::prediction::inter::block) fn attach_filters(
        &self,
        filter_setup: crate::filters::wienerns_lr::recon::OwnedFilterSetup<T>,
        mut filter_shell: crate::filters::wienerns_lr::recon::OwnedFilterShell<T>,
    ) -> Result<()> {
        if Arc::strong_count(&filter_shell) != 1 || filter_shell.as_ref().is_some() {
            return Err(crate::filters::wienerns_lr::recon::lr_pipeline_state_error());
        }
        let mut frontier = self.frontier.lock();
        let shell = Arc::get_mut(&mut filter_shell)
            .ok_or_else(crate::filters::wienerns_lr::recon::lr_pipeline_state_error)?;
        *shell = Some(filter_setup);
        frontier.filter = Some(filter_shell);
        Ok(())
    }

    /// Pulls published units into the scheduled row list, up to `units`,
    /// and publishes their deblock records in unit order.
    ///
    /// The § 8.2 pass emits units in order, so a caller that has waited on
    /// the parse watermark for `units` finds exactly that prefix available,
    /// and a unit the pass has not reached simply stops the pull.
    fn materialize_rows(&self, units: usize) {
        use core::sync::atomic::Ordering;
        let units = units.min(self.recon.unit_count);
        if self.recon.pulled.load(Ordering::Acquire) >= units {
            return;
        }
        let pull = self.recon.pull.lock();
        let mut pulled = self.recon.pulled.load(Ordering::Acquire);
        while pulled < units {
            let Some(slot) = self.recon.rows.get(pulled) else {
                break;
            };
            let Some((mut row, lease)) = self.parse_progress.take_row(pulled) else {
                break;
            };
            if let Err(error) = self
                .parse_progress
                .publish_records(&mut row, self.recon.sequence.general.chroma_format_idc)
            {
                row.record_terminal_error(error);
            }
            let mut guard = slot.lock();
            if self.parse_failed() {
                break;
            }
            *guard = TileReconRow::Unresolved {
                row,
                lease,
                surface: None,
            };
            drop(guard);
            pulled += 1;
            self.recon.pulled.store(pulled, Ordering::Release);
        }
        drop(pull);
        if let Some(mut frontier) = self.frontier.try_lock()
            && let Some(deblock) = frontier.deblock.as_mut()
        {
            self.parse_progress.take_deblock_records(deblock);
        }
    }

    /// Hands the spine's rows of its complete frontier links to the frontier.
    /// A lent band holds every frame row from its superblock row down, so a
    /// busy frontier is left to take the rows itself when its link ends; the
    /// spine never waits for it before the frame's last commit.
    fn seal_committed_rows(&self, commit: &mut TileCommit<T>) -> Result<()> {
        let side = self.recon.params.sb_h4.saturating_mul(4).max(1);
        let height = self.info.storage_luma_size().height();
        let end = commit.closed_rows.saturating_mul(side).min(height);
        if end <= commit.sealed_rows {
            commit.handed_rows = commit.closed_rows;
            return Ok(());
        }
        if commit.lent && commit.workspace.is_some() && end < height {
            let Some(mut frontier) = self.frontier.try_lock() else {
                return Ok(());
            };
            return self.hand_over(commit, &mut frontier);
        }
        self.hand_over(commit, &mut self.frontier.lock())
    }

    /// Moves the spine's band past its complete superblock rows and seals
    /// them; a workspace that stores every row is copied from.
    fn hand_over(
        &self,
        commit: &mut TileCommit<T>,
        frontier: &mut ScheduledFrontier<T>,
    ) -> Result<()> {
        let side = self.recon.params.sb_h4.saturating_mul(4).max(1);
        let height = self.info.storage_luma_size().height();
        let end = commit.closed_rows.saturating_mul(side).min(height);
        if end > commit.sealed_rows {
            let ScheduledFrontier {
                sealed,
                sealed_rows,
                ..
            } = frontier;
            let sealed = sealed
                .as_mut()
                .ok_or_else(invalid_inter_tile_scheduling_state)?;
            if commit.lent {
                let lent = commit
                    .workspace
                    .take()
                    .ok_or_else(invalid_inter_tile_scheduling_state)?;
                let scratch = sealed.return_commit_rows(lent)?;
                if end < height {
                    commit.workspace = Some(sealed.lend_commit_rows(end, height, scratch)?);
                } else {
                    commit.intra_prediction_scratch = scratch;
                }
            } else {
                let workspace = commit
                    .workspace
                    .as_ref()
                    .ok_or_else(invalid_inter_tile_scheduling_state)?;
                sealed.copy_rows_from(workspace, commit.sealed_rows..end)?;
            }
            *sealed_rows = end;
            commit.sealed_rows = end;
        }
        commit.handed_rows = commit.closed_rows;
        Ok(())
    }

    /// Hands over the rows a parked spine deferred. A link does it as it
    /// ends, and the spine does it again once parked, since a link that ended
    /// before then found no spine to take the rows from.
    fn help_hand_over(&self, frontier: &mut ScheduledFrontier<T>) -> Result<usize> {
        let Some(mut holder) = self.recon.commit.try_lock() else {
            return Ok(0);
        };
        match holder.as_mut() {
            Some(commit)
                if commit.closed_rows > commit.handed_rows && frontier.sealed.is_some() =>
            {
                self.hand_over(commit, frontier)?;
                Ok(commit.handed_rows)
            }
            _ => Ok(0),
        }
    }

    /// Number of ordered links in this frame's § 7.17 frontier chain.
    pub(crate) const fn frontier_len(&self) -> usize {
        self.recon.frontier_rows
    }

    /// Advances the § 7.17 deblock frontier over the rows sealed by superblock
    /// row `row` and takes the filter stripes that frontier releases.
    ///
    /// The one caller that runs the final link receives the completed tile.
    pub(crate) fn frontier(
        &self,
        backend: splot_core::simd::SimdBackend,
        row: usize,
    ) -> Result<ScheduledFrameProgress<T>> {
        let mut frontier = self.frontier.lock();
        let mut progress = self.frontier_link(backend, row, &mut frontier)?;
        progress.handed_rows = self.help_hand_over(&mut frontier)?;
        Ok(progress)
    }

    fn frontier_link(
        &self,
        backend: splot_core::simd::SimdBackend,
        row: usize,
        frontier: &mut ScheduledFrontier<T>,
    ) -> Result<ScheduledFrameProgress<T>> {
        let terminal = row.saturating_add(1) >= self.recon.frontier_rows;
        let committed_units = row
            .saturating_add(1)
            .saturating_mul(self.recon.units_per_row)
            .min(self.recon.unit_count);
        let ScheduledFrontier {
            sealed,
            sealed_rows,
            carry,
            deblock,
            filter,
            next_filter_stripe,
            spare_filters,
            ..
        } = &mut *frontier;
        let state = crate::filters::wienerns_lr::recon::lr_pipeline_state_error;
        let rows = sealed.as_mut().ok_or_else(state)?;
        let mut filters = core::mem::take(spare_filters);
        match deblock.as_mut() {
            Some(deblock) => {
                self.parse_progress.take_deblock_records(deblock);
                if let Some(safe_mi_end) = safe_deblock_mi_end(
                    committed_units,
                    self.recon.units_per_row,
                    self.recon.params.sb_h4,
                    self.recon.params.mi_rows,
                    terminal,
                ) {
                    debug_assert!(
                        deblock
                            .data_reach_luma_rows(safe_mi_end.get())
                            .min(self.info.storage_luma_size().height())
                            <= *sealed_rows,
                        "the frontier read a row the spine had not sealed"
                    );
                    deblock
                        .advance_source(
                            backend,
                            rows,
                            safe_mi_end.get(),
                            self.recon.params.bit_depth,
                        )
                        .map_err(|error| {
                            crate::filters::wienerns_lr::recon::deblock_prepare_error(&error)
                        })?;
                }
            }
            None if !rows.publish_final_rows((*sealed_rows).min(rows.unlent_luma_rows())) => {
                return Err(state());
            }
            None => {}
        }
        let Some(filter) = filter.as_ref() else {
            if terminal {
                return Err(state());
            }
            return Ok(ScheduledFrameProgress {
                filters,
                output: None,
                handed_rows: 0,
            });
        };
        let stripes = filter
            .as_ref()
            .as_ref()
            .ok_or_else(state)?
            .stripe_ranges()
            .len();
        Self::push_ready_filter_jobs(
            filter,
            stripes,
            next_filter_stripe,
            rows,
            carry,
            &mut filters,
            false,
        )?;
        if !terminal {
            return Ok(ScheduledFrameProgress {
                filters,
                output: None,
                handed_rows: 0,
            });
        }
        Self::finish_frontier(frontier, filters)
    }

    fn push_ready_filter_jobs(
        filter: &crate::filters::wienerns_lr::recon::OwnedFilterShell<T>,
        stripes: usize,
        next_filter_stripe: &mut usize,
        rows: &mut crate::pipeline::frame_progress::FrontierRows<T>,
        carry: &mut crate::filters::source::DeblockedWindow<T>,
        filters: &mut Vec<crate::filters::wienerns_lr::recon::OwnedFilterJob<T>>,
        require_all: bool,
    ) -> Result<()> {
        while *next_filter_stripe < stripes {
            let Some(job) = crate::filters::wienerns_lr::recon::OwnedFilterSetup::window_job(
                filter,
                *next_filter_stripe,
                rows,
                carry,
            )?
            else {
                if require_all {
                    return Err(crate::filters::wienerns_lr::recon::lr_pipeline_state_error());
                }
                break;
            };
            filters
                .try_reserve(1)
                .map_err(|_| inter_allocation!("inter admission filter jobs"))?;
            filters.push(job);
            *next_filter_stripe += 1;
        }
        Ok(())
    }

    /// Takes back a published link's job list, so the next link fills a list
    /// that is already sized instead of growing a new one.
    ///
    /// A link's jobs are spawned and dropped by the frame that published them,
    /// which is the only point where the list is free again.
    pub(crate) fn recycle_filter_jobs(
        &self,
        mut spent: Vec<crate::filters::wienerns_lr::recon::OwnedFilterJob<T>>,
    ) {
        spent.clear();
        let mut frontier = self.frontier.lock();
        if spent.capacity() > frontier.spare_filters.capacity() {
            frontier.spare_filters = spent;
        }
    }

    /// Completes the frame's filter stripes after the final frontier link.
    fn finish_frontier(
        frontier: &mut ScheduledFrontier<T>,
        mut filters: Vec<crate::filters::wienerns_lr::recon::OwnedFilterJob<T>>,
    ) -> Result<ScheduledFrameProgress<T>> {
        let filter = frontier
            .filter
            .take()
            .ok_or_else(crate::filters::wienerns_lr::recon::lr_pipeline_state_error)?;
        let setup = filter
            .as_ref()
            .as_ref()
            .ok_or_else(crate::filters::wienerns_lr::recon::lr_pipeline_state_error)?;
        if let Some(deblock) = frontier.deblock.take() {
            setup.restore_deblock_records(deblock.finish())?;
        }
        let rows = frontier
            .sealed
            .as_mut()
            .ok_or_else(crate::filters::wienerns_lr::recon::lr_pipeline_state_error)?;
        Self::push_ready_filter_jobs(
            &filter,
            setup.stripe_ranges().len(),
            &mut frontier.next_filter_stripe,
            rows,
            &mut frontier.carry,
            &mut filters,
            true,
        )?;
        frontier.sealed = None;
        Ok(ScheduledFrameProgress {
            filters,
            handed_rows: 0,
            output: Some(
                crate::filters::wienerns_lr::recon::OwnedFilterSetup::owned_finish(filter),
            ),
        })
    }

    pub(crate) fn take_scheduled_scratch(&self) -> Result<super::super::InterDecodeScratch<T>> {
        let tile = self
            .recon
            .scratch
            .lock()
            .take()
            .ok_or_else(invalid_inter_tile_scheduling_state)?;
        let parked = self.recon.parked.lock().take().unwrap_or_default();
        Ok(parked.with_scheduled_tile(tile))
    }

    /// Commits one precomputed unit after its predecessor has completed.
    ///
    /// The one caller that commits the final unit receives the completed tile.
    pub(crate) fn commit(
        &self,
        backend: splot_core::simd::SimdBackend,
        index: usize,
        worker: usize,
    ) -> Result<ScheduledCommitProgress> {
        let mut committed = self.recon.commit_batch(
            backend,
            index,
            &self.parse_progress,
            &self.pending_surfaces,
            worker,
        )?;
        let handed = committed.state.handed_rows;
        if committed.state.closed_rows > handed {
            self.seal_committed_rows(&mut committed.state)?;
        }
        let mut frontier_rows = handed..committed.state.handed_rows;
        if !committed.terminal {
            let deferred = committed.state.closed_rows > committed.state.handed_rows;
            restore_active_commit(&self.recon.commit, committed.state)?;
            if deferred {
                let handed_late = self.help_hand_over(&mut self.frontier.lock())?;
                frontier_rows.end = frontier_rows.end.max(handed_late);
            }
            return Ok(ScheduledCommitProgress {
                frontier_rows,
                recon_complete: false,
            });
        }
        if (committed.state.lent && committed.state.workspace.is_some())
            || frontier_rows.end != self.recon.frontier_rows
        {
            return Err(invalid_inter_tile_scheduling_state());
        }
        *self.spare_band.lock() = self.recon.finish_commit(committed.state);
        Ok(ScheduledCommitProgress {
            frontier_rows,
            recon_complete: true,
        })
    }
}

/// Frontier links whose superblock rows are complete after `committed` units.
///
/// The terminal commit closes every remaining link, so a frame whose last
/// parsed unit carries no superblock still hands its final row over exactly
/// once.
const fn closed_frontier_rows(
    committed: usize,
    unit_count: usize,
    units_per_row: usize,
    frontier_rows: usize,
) -> usize {
    if committed >= unit_count {
        return frontier_rows;
    }
    let closed = match units_per_row {
        0 => 0,
        units_per_row => committed / units_per_row,
    };
    if closed < frontier_rows {
        closed
    } else {
        frontier_rows
    }
}

/// Mode-info rows the § 7.17 frontier keeps below the reconstructed rows.
///
/// Ordinary current-frame prediction reads one row above a superblock row:
/// luma forces reference line 0 across that boundary, chroma has no multiple
/// reference line, and the cross-component references clamp to the
/// superblock's own first row. Reconstructed mode-info rows `F` therefore
/// leave luma row `4F - 1` and chroma row `2F - 1` readable, and no deblock
/// pass may write them. The vertical pass filters four plane rows per
/// mode-info row, which on a vertically subsampled plane spans two mode-info
/// rows, so its frontier must satisfy `2 * end_0 + 1 <= 2F - 2`; it also runs
/// four mode-info rows ahead of the horizontal one. The horizontal pass writes
/// at most four chroma rows past its edge, which is the weaker bound.
const RECON_READ_LEAD_MI_ROWS: usize = 6;

/// Returns the § 7.17 deblock frontier after `completed_rows` canonical rows.
///
/// The frontier deblocks the rows sealed into the frame, so its only bound is
/// the sealed rows it may read. Current-frame readers — ordinary intra, and local or global
/// IntraBC — keep reading the spine's raw workspace, which no deblock pass
/// writes, so an IntraBC source's liveness places no constraint here.
fn safe_deblock_mi_end(
    completed_units: usize,
    units_per_row: usize,
    sb_h4: usize,
    mi_rows: usize,
    terminal: bool,
) -> Option<core::num::NonZeroUsize> {
    if terminal {
        return core::num::NonZeroUsize::new(mi_rows);
    }
    let completed_rows = completed_units
        .checked_div(units_per_row)
        .unwrap_or_default();
    core::num::NonZeroUsize::new(
        completed_rows
            .saturating_mul(sb_h4)
            .min(mi_rows)
            .saturating_sub(RECON_READ_LEAD_MI_ROWS),
    )
}

/// Most superblocks one row-bounded precompute batch prepares.
const RECON_BATCH_UNITS: usize = 4;

/// Superblocks per precompute batch, so that a superblock row splits into
/// about one batch per one and a half workers. Four 256-wide superblocks a
/// batch put a 720p row in two batches, which serialized the frame's
/// reconstruction and every frame that reads it. One batch per worker was
/// 2% slower on a 1080p natural stream whose workers were already busy.
/// A batch holds at least two: one-superblock batches doubled the precompute
/// time of a 480x270 stream at 12 workers, whose frames in flight already
/// kept the workers busy.
fn recon_batch_units(units_per_row: usize, workers: usize) -> usize {
    units_per_row
        .div_ceil((workers * 2 / 3).max(1))
        .clamp(2, RECON_BATCH_UNITS)
}

/// Splits the units into precompute batches that never cross a superblock row.
///
/// A batch's admission waits for the furthest reference row any of its units
/// reads, and a unit in superblock row `r` reads about `sb_h4 * 4 * (r + 1)`
/// reference rows. A batch that straddles the boundary therefore holds the
/// whole superblock row it completes behind the *next* row's reference bound,
/// which delays the § 7.17 frontier, the filter stripes that frontier releases,
/// and the dependent frame those stripes admit. Aligning the split keeps the
/// batch size and the commit order unchanged; only the grouping moves.
#[cfg(test)]
fn superblock_row_batches(
    unit_count: usize,
    units_per_row: usize,
    batch_units: usize,
) -> Vec<core::ops::Range<usize>> {
    let mut batches = Vec::new();
    superblock_row_batches_into(unit_count, units_per_row, batch_units, &mut batches);
    batches
}

/// Lays this tile's batches into a list a previous tile left behind.
fn superblock_row_batches_into(
    unit_count: usize,
    units_per_row: usize,
    batch_units: usize,
    batches: &mut Vec<core::ops::Range<usize>>,
) {
    let batch_units = batch_units.max(1);
    let units_per_row = units_per_row.max(1);
    batches.clear();
    let mut start = 0;
    while start < unit_count {
        let row_end = (start / units_per_row)
            .saturating_add(1)
            .saturating_mul(units_per_row)
            .min(unit_count);
        let end = start.saturating_add(batch_units).min(row_end);
        batches.push(start..end);
        start = end;
    }
}

fn prepare_scheduled_motion(
    reusable: &mut ScheduledTileWorkspace<impl ReconSample>,
    tiles: &[GeometryTile],
    sb_h4: usize,
    motion_field: TemporalMotionField,
    units: usize,
    units_per_row: usize,
    motion_handle: MotionFieldHandle,
) -> Result<(Vec<NeighbourMvGrid>, MotionFieldUnits)> {
    let grids = &mut reusable.grids;
    grids.truncate(tiles.len());
    grids
        .try_reserve(tiles.len() - grids.len())
        .map_err(|_| inter_allocation!("inter admission MV grids"))?;
    grids.resize_with(tiles.len(), NeighbourMvGrid::default);
    for (grid, tile) in grids.iter_mut().zip(tiles) {
        grid.reset_for_tile(
            tile.mi_rows.clone(),
            tile.mi_cols.clone(),
            sb_h4,
            NeighbourGridMode::Motion,
        )
        .map_err(|error| inter_tile_grid_error(&error, "inter admission MV grid"))?;
    }
    let motion = if let Some(mut motion) = reusable.motion.take() {
        motion.reset_publishing(motion_field, units, units_per_row, motion_handle)?;
        motion
    } else {
        MotionFieldUnits::publishing(motion_field, units, units_per_row, motion_handle)?
    };
    Ok((core::mem::take(&mut reusable.grids), motion))
}

/// Resolves a parsed tile and turns each unit into owned admission state.
#[expect(clippy::too_many_arguments)]
pub(in crate::prediction::inter::block) fn prepare_scheduled_tile<T: ReconSample>(
    mut scratch: TileDecodeScratch<T>,
    parked: super::super::InterDecodeScratch<T>,
    reusable: &mut ScheduledTileWorkspace<T>,
    workers: Arc<InterReconScratchPool<T>>,
    params: TileWalkParams,
    sequence: Arc<SequenceHeader>,
    core: Arc<FrameHeaderCore>,
    temporal: Arc<TemporalMvContext>,
    reference: Arc<InterReferenceState<T>>,
    ref_frame_idx: RefIdxBuf,
    workspace: Option<CurrentFrameWorkspace<T>>,
    progress: &Arc<crate::pipeline::frame_progress::FrameProgress<T>>,
    filter_count: usize,
    motion_field: TemporalMotionField,
    motion_handle: MotionFieldHandle,
    temporal_plan: TemporalBandPlan,
    parse_progress: Arc<super::ParseProgress>,
) -> Result<ScheduledTileRecon<T>> {
    let buffers = scratch.buffers.clone();
    let info = progress.info();
    let kernels = progress.kernels();
    let geometry = parse_progress
        .geometry()
        .ok_or_else(invalid_inter_tile_scheduling_state)?;
    let unit_count = geometry.unit_count;
    let quantizer = FrameQuantizerSnapshot::capture();
    let units_per_row = geometry
        .mi_cols
        .end
        .min(params.mi_cols)
        .saturating_sub(geometry.mi_cols.start)
        .div_ceil(params.sb_h4);
    let (resolve_grids, motion) = prepare_scheduled_motion(
        reusable,
        &geometry.tiles,
        params.sb_h4,
        motion_field,
        unit_count.saturating_sub(1),
        units_per_row,
        motion_handle,
    )?;
    if unit_count == 0 {
        return Err(invalid_inter_tile_scheduling_state());
    }
    super::reset_tile_block_decoded(
        &mut reusable.prepass_block_decoded,
        sequence.general.chroma_format_idc,
        &params,
        geometry.mi_cols.end,
        geometry.mi_rows.end,
    )?;
    let prepass_block_decoded = core::mem::take(&mut reusable.prepass_block_decoded);
    let block_decoded = prepass_block_decoded.clone();
    let mut batches = core::mem::take(&mut reusable.batches);
    superblock_row_batches_into(
        unit_count,
        units_per_row.max(1),
        recon_batch_units(units_per_row, workers.workers()),
        &mut batches,
    );
    scratch.scheduled_rows.reset(&batches)?;
    let mut rows = core::mem::take(&mut reusable.rows);
    reset_row_slots(&mut rows, unit_count)?;
    let TileDecodeScratch {
        ordered,
        scheduled_rows,
        ..
    } = scratch;
    let mut surface_source = reusable.surfaces.take().unwrap_or_else(|| {
        Arc::new(SurfaceSource::new(
            info,
            kernels,
            Vec::new(),
            workers.spare_surfaces(),
        ))
    });
    let rects = Arc::get_mut(&mut surface_source)
        .ok_or_else(invalid_inter_tile_scheduling_state)?
        .reset(info, kernels, workers.spare_surfaces());
    super::superblock_luma_rects_into(
        &geometry.mi_rows,
        &geometry.mi_cols,
        info.storage_luma_size(),
        params.sb_h4,
        rects,
    )?;
    let mut resolve_states = core::mem::take(&mut reusable.resolve_states);
    resolve_states.truncate(geometry.tiles.len());
    resolve_states
        .try_reserve(geometry.tiles.len() - resolve_states.len())
        .map_err(|_| inter_allocation!("inter admission resolve banks"))?;
    resolve_states.resize_with(geometry.tiles.len(), TileResolveState::default);
    for (state, tile_geo) in resolve_states.iter_mut().zip(&geometry.tiles) {
        state.reset_for_tile(
            &sequence,
            &core,
            tile_geo.mi_rows.clone(),
            tile_geo.mi_cols.clone(),
            params.sb_h4,
        );
    }
    let mut tiles = core::mem::take(&mut reusable.tiles);
    tiles.clone_from(&geometry.tiles);
    let mut sealed = progress
        .frontier_rows()
        .ok_or_else(invalid_inter_tile_scheduling_state)?;
    let (workspace, lent) = if super::super::global_intrabc_enabled(core.intrabc) {
        (
            Some(workspace.ok_or_else(invalid_inter_tile_scheduling_state)?),
            false,
        )
    } else {
        if workspace.is_some() {
            return Err(invalid_inter_tile_scheduling_state());
        }
        let scratch = core::mem::take(&mut reusable.intra_prediction_scratch);
        let band = sealed.lend_commit_rows(0, info.storage_luma_size().height(), scratch)?;
        (Some(band), true)
    };
    let mut carry = core::mem::take(&mut reusable.carry);
    carry.clear();
    let tile = ScheduledTileRecon {
        recon: TileRecon {
            buffers,
            slots: scheduled_rows,
            rows,
            pulled: core::sync::atomic::AtomicUsize::new(0),
            pull: Mutex::new(()),
            unit_count,
            units_per_row,
            batches,
            frontier_rows: unit_count.div_ceil(units_per_row.max(1)).max(1),
            tiles,
            commit: Mutex::new(Some(TileCommit {
                next: 0,
                handed_rows: 0,
                sealed_rows: 0,
                closed_rows: 0,
                ordered,
                workspace,
                lent,
                intra_prediction_scratch: splot_recon::IntraPredictionScratch::new(),
                block_decoded,
                block_decoded_tile: None,
                decoded_any: false,
                frame_filter_records: crate::filters::wienerns_lr::FrameFilterRecords::default(),
            })),
            scratch: Mutex::new(None),
            parked: Mutex::new(Some(parked)),
            workers,
            prepass_block_decoded,
            motion,
            params,
            quantizer,
            temporal,
            reference,
            ref_frame_idx,
            sequence,
            core,
            initial_cdfs: reusable.initial_cdfs.take(),
        },
        filter_count,
        spare_band: Mutex::new((None, splot_recon::IntraPredictionScratch::new())),
        frontier: Mutex::new(ScheduledFrontier {
            sealed: Some(sealed),
            sealed_rows: 0,
            carry,
            deblock: None,
            filter: None,
            next_filter_stripe: 0,
            spare_filters: core::mem::take(&mut reusable.filters),
        }),
        resolve: Mutex::new(ScheduledResolve {
            next: 0,
            submitted_batches: 0,
            grids: resolve_grids,
            states: resolve_states,
        }),
        info,
        temporal_plan,
        parse_progress,
        pending_surfaces: Arc::clone(&surface_source),
        payload: Mutex::new(None),
    };
    Ok(tile)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{TileCommit, project_temporal_band, safe_deblock_mi_end, take_active_commit};
    use crate::prediction::inter::MotionFieldLayout;
    use parking_lot::Mutex;

    #[test]
    fn scheduled_reference_identity_retires_handles_before_reuse() -> crate::Result<()> {
        let mut workspace = super::ScheduledTileWorkspace::<u8>::default();
        let mut reference = super::InterReferenceState::empty()?;
        let info = splot_recon::DecodedFrameInfo::new(
            splot_recon::OutputIndex::new(0),
            splot_recon::BitDepth::Eight,
            splot_recon::PixelFormat::Monochrome,
            splot_recon::PlaneSize::new(8, 8)?,
            splot_recon::PlaneRect::new(0, 0, 8, 8)?,
        )?;
        let (slot, writer) = crate::pipeline::inflight::RefFrameSlot::<u8>::pending(info)?;
        drop(writer);
        reference.put(splot_recon::ReferenceSlot::new(0)?, slot.share())?;
        assert!(!slot.is_sole_handle());
        reference
            .ref_valid
            .push(true)
            .ok_or(crate::DecodeHeaderStateError::InvalidInterTileSchedulingState)?;
        let layout = super::MotionFieldLayout::new(2, 2, 16)
            .ok_or(crate::DecodeHeaderStateError::InvalidInterTileSchedulingState)?;
        let handle = super::MotionFieldHandle::pending_with_layout(layout);
        reference
            .ref_motion_fields
            .push(Some(handle.clone()))
            .ok_or(crate::DecodeHeaderStateError::InvalidInterTileSchedulingState)?;
        assert_eq!(handle.owner_count(), 2);
        let reference = Arc::new(reference);
        let identity = Arc::as_ptr(&reference);
        workspace.reference = Some(reference);

        let held = Arc::clone(
            workspace
                .reference
                .as_ref()
                .ok_or(crate::DecodeHeaderStateError::InvalidInterTileSchedulingState)?,
        );
        assert!(!workspace.retire_reference_handles());
        assert_eq!(held.ref_valid.len(), 1);
        drop(held);

        assert!(workspace.retire_reference_handles());
        let retired = workspace
            .reference
            .as_ref()
            .ok_or(crate::DecodeHeaderStateError::InvalidInterTileSchedulingState)?;
        assert_eq!(Arc::as_ptr(retired), identity);
        assert!(retired.frame(splot_recon::ReferenceSlot::new(0)?).is_none());
        assert!(retired.frame_info(0).is_none());
        assert!(retired.ref_motion_fields.is_empty());
        assert_eq!(handle.owner_count(), 1);
        assert!(slot.is_sole_handle());
        Ok(())
    }

    #[test]
    fn scheduled_row_slots_survive_retirement_and_smaller_tiles() -> crate::Result<()> {
        let mut slots = super::ScheduledRowSlots::<u8>::default();
        let batches = super::superblock_row_batches(65, 8, 4);
        slots.reset(&batches)?;
        let mut rows = super::TileRowSlots::<u8>::new();
        super::reset_row_slots(&mut rows, 65)?;
        let rows_at = rows.as_ptr();
        let prepared = slots.prepared.get_mut().as_ptr();
        let spares: Vec<_> = slots.spares.get_mut().iter().map(Vec::as_ptr).collect();
        for units in [65, 3, 65] {
            let active = super::superblock_row_batches(units, 8, 4);
            slots.reset(&active)?;
            super::reset_row_slots(&mut rows, units)?;
            assert_eq!(rows.len(), units);
            assert_eq!(rows.as_ptr(), rows_at);
            slots = slots.retire();
            assert_eq!(slots.prepared.get_mut().as_ptr(), prepared);
            assert!(
                slots
                    .spares
                    .get_mut()
                    .iter()
                    .zip(&spares)
                    .all(|(batch, &pointer)| batch.as_ptr() == pointer)
            );
        }
        Ok(())
    }

    struct TemporalProjectionCase {
        plan: super::TemporalBandPlan,
        temporal: super::TemporalMvContext,
        fields: Vec<Option<super::MotionFieldHandle>>,
        source: super::TemporalMotionField,
    }

    fn temporal_projection_case() -> Result<TemporalProjectionCase, &'static str> {
        let target_layout = MotionFieldLayout::new(16, 16, 16).ok_or("valid layout")?;
        let source =
            super::TemporalMotionField::new_with_metadata(16, 16, true, (64, 64), &[Some(3)])
                .ok_or("valid source field")?;
        let other =
            super::TemporalMotionField::new_with_metadata(16, 16, true, (64, 64), &[Some(1)])
                .ok_or("valid other field")?;
        let metadata = vec![Some(source.metadata()), Some(other.metadata())];
        let layouts = vec![Some(source.layout()), Some(other.layout())];
        let mut temporal = super::TemporalMvContext::empty();
        let plan = temporal
            .begin_banded_refresh(
                target_layout,
                2,
                super::TemporalProjectionConfig {
                    frame_size: (64, 64),
                    step: 1,
                    unit_size8: 8,
                    enable_tip: true,
                    enable_trajectory: false,
                    reduced: true,
                    bru_ref: None,
                },
                &[0, 1],
                &[true, true],
                &[1, 3],
                &metadata,
                &layouts,
                None,
                false,
                false,
            )
            .ok_or("valid banded plan")?;
        if !plan.requirements(0).eq([(0, 0)]) {
            return Err("expected one source-band requirement");
        }
        let handle = super::MotionFieldHandle::pending_with_layout(source.layout());
        handle.publish_metadata(source.metadata());
        Ok(TemporalProjectionCase {
            plan,
            temporal,
            fields: vec![Some(handle)],
            source,
        })
    }

    #[test]
    fn pending_reference_motion_band_is_a_scheduling_invariant() -> Result<(), &'static str> {
        let TemporalProjectionCase {
            plan,
            temporal,
            fields,
            ..
        } = temporal_projection_case()?;

        let Err(error) = crate::test_support::with_auto_backend!(backend => {
            project_temporal_band(backend, &plan, &temporal, &fields, 0)
        }) else {
            return Err("pending publication must fail");
        };

        assert!(matches!(
            error,
            crate::DecodeError::HeaderState {
                source: crate::DecodeHeaderStateError::InvalidInterTileSchedulingState
            }
        ));
        assert!(crate::DecodeDiagnosticReport::from_decode_error(&error).is_none());
        Ok(())
    }

    #[test]
    fn failed_reference_motion_band_is_a_typed_dependency_error() -> Result<(), &'static str> {
        let TemporalProjectionCase {
            plan,
            temporal,
            fields,
            ..
        } = temporal_projection_case()?;
        let handle = fields[0].as_ref().ok_or("reference handle")?;
        handle.fail();

        let Err(error) = crate::test_support::with_auto_backend!(backend => {
            project_temporal_band(backend, &plan, &temporal, &fields, 0)
        }) else {
            return Err("failed publication must fail");
        };

        assert!(matches!(
            error,
            crate::DecodeError::ReferenceState {
                source: crate::DecodeReferenceStateError::MissingMotionFieldBandPublication {
                    slot: 0,
                    band: 0
                }
            }
        ));
        assert!(crate::DecodeDiagnosticReport::from_decode_error(&error).is_none());
        Ok(())
    }

    #[test]
    fn published_reference_motion_band_survives_failure_and_projects() -> Result<(), &'static str> {
        let TemporalProjectionCase {
            plan,
            temporal,
            fields,
            source,
        } = temporal_projection_case()?;
        let handle = fields[0].as_ref().ok_or("reference handle")?;
        handle.publish(source);
        handle.fail();

        assert!(matches!(handle.band_publication(0), Some(Some(_))));
        crate::test_support::with_auto_backend!(backend => {
            project_temporal_band(backend, &plan, &temporal, &fields, 0)
        })
        .map_err(|_| "published band must project")?;
        let mut read_again = false;
        crate::test_support::with_auto_backend!(backend => {
            plan.project(backend, &temporal, 0, |_, _| {
                read_again = true;
                None
            })
        })
        .map_err(|_| "resuming resolution must reuse its projection")?;
        assert!(!read_again);
        Ok(())
    }

    #[test]
    fn missing_active_commit_is_a_typed_scheduling_invariant() -> Result<(), &'static str> {
        let holder = Mutex::new(None::<TileCommit<u8>>);

        let error = take_active_commit(&holder)
            .err()
            .ok_or("missing commit state must fail")?;

        assert!(matches!(
            error,
            crate::DecodeError::HeaderState {
                source: crate::DecodeHeaderStateError::InvalidInterTileSchedulingState
            }
        ));
        assert!(crate::DecodeDiagnosticReport::from_decode_error(&error).is_none());
        Ok(())
    }

    #[test]
    fn admission_grid_failure_precedes_empty_motion_band_publication() -> Result<(), &'static str> {
        let field = super::TemporalMotionField::new(8, 8).ok_or("valid motion field")?;
        let handle = super::MotionFieldHandle::pending_with_layout(field.layout());
        handle.publish_metadata(field.metadata());
        let observer = handle.clone();

        let result = super::prepare_scheduled_motion(
            &mut super::ScheduledTileWorkspace::<u8>::default(),
            &[super::GeometryTile {
                tile_offset: super::ByteOffset::new(0),
                mi_rows: 1..1,
                mi_cols: 0..1,
            }],
            16,
            field,
            0,
            1,
            handle,
        );

        assert!(matches!(
            result,
            Err(crate::DecodeError::HeaderState {
                source: crate::DecodeHeaderStateError::InvalidInterTileConstructionState
            })
        ));
        assert!(observer.band(0).is_none());
        assert!(observer.field().is_none());
        Ok(())
    }

    #[test]
    fn successful_admission_grid_construction_allows_empty_band_publication()
    -> Result<(), &'static str> {
        let field = super::TemporalMotionField::new(8, 8).ok_or("valid motion field")?;
        let handle = super::MotionFieldHandle::pending_with_layout(field.layout());
        handle.publish_metadata(field.metadata());
        let observer = handle.clone();

        let _state = super::prepare_scheduled_motion(
            &mut super::ScheduledTileWorkspace::<u8>::default(),
            &[super::GeometryTile {
                tile_offset: super::ByteOffset::new(0),
                mi_rows: 0..8,
                mi_cols: 0..8,
            }],
            16,
            field,
            0,
            1,
            handle,
        )
        .map_err(|_| "valid scheduled motion")?;

        assert!(observer.band(0).is_some());
        assert!(observer.field().is_some());
        Ok(())
    }

    fn frontier(
        completed_units: usize,
        units_per_row: usize,
        sb_h4: usize,
        mi_rows: usize,
        terminal: bool,
    ) -> Option<usize> {
        safe_deblock_mi_end(completed_units, units_per_row, sb_h4, mi_rows, terminal)
            .map(core::num::NonZeroUsize::get)
    }

    #[test]
    fn raw_safe_deblock_frontier_keeps_the_reconstruction_read_lead() {
        for (completed_units, expected) in
            [None, Some(10), Some(26), Some(42)].into_iter().enumerate()
        {
            assert_eq!(frontier(completed_units, 1, 16, 64, false), expected);
        }
        assert_eq!(frontier(4, 1, 16, 64, true), Some(64));
    }

    #[test]
    fn wide_frame_frontier_counts_only_complete_superblock_rows() {
        for completed_units in 0..3 {
            assert_eq!(frontier(completed_units, 3, 16, 64, false), None);
        }
        for completed_units in 3..6 {
            assert_eq!(frontier(completed_units, 3, 16, 64, false), Some(10));
        }
        assert_eq!(frontier(6, 3, 16, 64, false), Some(26));
        assert_eq!(frontier(9, 3, 16, 64, false), Some(42));
    }

    #[test]
    fn frontier_never_reaches_the_frame_bottom_before_terminal_commit() {
        assert_eq!(frontier(12, 3, 16, 64, false), Some(58));
        assert_eq!(frontier(15, 3, 16, 60, false), Some(54));
    }

    #[test]
    fn short_superblock_rows_keep_a_zero_frontier() {
        assert_eq!(frontier(1, 1, 4, 64, false), None);
        assert_eq!(frontier(2, 1, 4, 64, false), Some(2));
    }

    #[test]
    fn precompute_batches_never_cross_a_superblock_row() {
        let batches = super::superblock_row_batches(35, 15, 4);
        assert_eq!(
            batches,
            vec![
                0..4,
                4..8,
                8..12,
                12..15,
                15..19,
                19..23,
                23..27,
                27..30,
                30..34,
                34..35,
            ]
        );
        for batch in &batches {
            assert_eq!(batch.start / 15, (batch.end - 1) / 15);
        }
    }

    #[test]
    fn precompute_batches_split_a_row_by_the_worker_count() {
        assert_eq!(super::recon_batch_units(15, 4), 4);
        assert_eq!(super::recon_batch_units(15, 8), 3);
        assert_eq!(super::recon_batch_units(8, 8), 2);
        assert_eq!(super::recon_batch_units(5, 8), 2);
        assert_eq!(super::recon_batch_units(4, 12), 2);
        assert_eq!(super::recon_batch_units(40, 1), 4);
        assert_eq!(super::recon_batch_units(0, 0), 2);
    }

    #[test]
    fn precompute_batches_cover_every_unit_once_and_in_order() {
        for units_per_row in 1..8 {
            for unit_count in 0..24 {
                let batches = super::superblock_row_batches(unit_count, units_per_row, 4);
                let mut next = 0;
                for batch in &batches {
                    assert_eq!(batch.start, next);
                    assert!(batch.end > batch.start);
                    assert!(batch.len() <= 4);
                    next = batch.end;
                }
                assert_eq!(next, unit_count);
            }
        }
    }

    #[test]
    fn every_frontier_link_is_handed_over_exactly_once_in_order() {
        for (unit_count, units_per_row) in [(136usize, 15usize), (135, 15), (9, 3), (1, 1), (7, 4)]
        {
            let frontier_rows = unit_count.div_ceil(units_per_row).max(1);
            let mut handed = 0;
            for committed in 1..=unit_count {
                let closed = super::closed_frontier_rows(
                    committed,
                    unit_count,
                    units_per_row,
                    frontier_rows,
                );
                assert!(closed >= handed, "frontier rows went backwards");
                assert!(closed <= frontier_rows, "frontier rows overran the chain");
                handed = closed;
            }
            assert_eq!(handed, frontier_rows, "the terminal commit owes every link");
        }
    }

    #[test]
    fn a_trailing_empty_unit_closes_the_last_frontier_link_once() {
        assert_eq!(super::closed_frontier_rows(135, 136, 15, 10), 9);
        assert_eq!(super::closed_frontier_rows(136, 136, 15, 10), 10);
    }

    #[test]
    fn lent_commit_replays_trailing_empty_unit_and_rejects_nonempty_row_without_workspace() {
        const FIXTURE: &[u8] = include_bytes!(
            "../../../../../../../tests/conformance/vectors/valid/syn-orderhint-wrap-64x64.ivf"
        );
        let (sequence, core) =
            crate::prediction::inter::test_support::fixture_sequence_and_key_core(FIXTURE);
        let reference = super::InterReferenceState::<u8>::empty().expect("refs");
        let ref_facts = super::super::FrameRefFacts::new(&core, &reference, &[], 0);
        let motion = super::MotionFieldUnits::new(super::TemporalMotionField::empty());
        let temporal = super::TemporalMvContext::empty();
        let backend = splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Auto)
            .expect("backend")
            .backend();
        let mut scratch = super::deferred_recon::InterReconScratch::<u8>::default();
        let mut block_decoded = super::TileBlockDecodedState::default();
        let mut expected_ordinal = 0;
        let mut decoded_any = true;

        let shared = super::deferred_recon::ReconShared::new(
            splot_core::span::ByteOffset::new(0),
            &temporal,
            &reference,
            (&[], &ref_facts),
            &sequence,
            &core,
            16,
            16,
            0,
            false,
            false,
            splot_recon::BitDepth::Eight,
        );

        let mut empty = super::ReconRow::default();
        let empty_result = super::pixel_commit::replay_recon_row::<u8, false>(
            backend,
            &mut empty,
            &mut expected_ordinal,
            &mut decoded_any,
            &mut scratch,
            None,
            &mut block_decoded,
            super::pixel_commit::MotionTarget::Shared(&motion),
            &shared,
        );
        assert!(empty_result.is_ok());
        assert_eq!(expected_ordinal, 1);

        let mut nonempty = super::ReconRow {
            ordinal: 1,
            superblocks: vec![super::ReconSuperblock {
                origin: [0, 0],
                entries: 0..0,
                allow_extra_ibc_range: false,
                bru_inactive: false,
            }],
            ..Default::default()
        };
        let nonempty_result = super::pixel_commit::replay_recon_row::<u8, false>(
            backend,
            &mut nonempty,
            &mut expected_ordinal,
            &mut decoded_any,
            &mut scratch,
            None,
            &mut block_decoded,
            super::pixel_commit::MotionTarget::Shared(&motion),
            &shared,
        );
        assert!(matches!(
            nonempty_result,
            Err(crate::DecodeError::HeaderState {
                source: crate::DecodeHeaderStateError::InvalidInterTileSchedulingState
            })
        ));
    }
}
