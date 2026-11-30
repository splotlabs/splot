// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Band-scheduled AV2 § 7.9 temporal motion projection and resolve-pass view.

use std::ops::Range;
use std::sync::OnceLock;

use parking_lot::Mutex;

use super::{
    ChunkLanes, DecodeBuffers, MotionFieldLayout, MotionVector, MvBlockContext, NeighbourCell,
    NeighbourMvGrid, OrderHintMvContext, OwnedTrajectoryBand, OwnedTrajectoryFields,
    OwnedTrajectoryScratch, ProjectedFieldBand, ProjectedTemporalMotionCell,
    ProjectedTemporalMotionField, RelativeProbe, SharedDecodeBuffers, TemporalMotionBand,
    TemporalMvContext, TemporalProjectionConfig, TemporalProjectionSource, TipReferencePair,
    derive_mv_from_trajectories, fill_temporal_sampling_gaps, prepare_tip_field, project_mv,
    project_temporal_motion_field, selection,
};

#[derive(Debug)]
pub(super) struct BandedTemporalContext {
    pub(super) layout: MotionFieldLayout,
    pub(super) bands: Vec<TemporalBandSlot>,
    pub(super) lanes: Mutex<Box<ChunkLanes>>,
    pub(super) buffers: Option<SharedDecodeBuffers>,
}

#[derive(Debug, Default)]
pub(super) struct TemporalBandSlot {
    pub(super) published: OnceLock<Option<TemporalBandResult>>,
    pub(super) trajectories: Mutex<Option<OwnedTrajectoryFields>>,
    pub(super) spare: Mutex<Option<TemporalBandResult>>,
}

#[derive(Debug, Default)]
pub(super) struct TemporalBandResult {
    pub(super) row_base8: usize,
    pub(super) field: Vec<ProjectedTemporalMotionCell>,
}

pub(crate) struct TemporalBandPlan {
    /// Bounded by the projection queue, so the list is inline; every entry is
    /// `Some`, the `Option` only supplies the `Default` an inline list needs.
    pub(super) projections: splot_core::tile::InlineVec<
        Option<ScheduledTemporalProjection>,
        { selection::MFMV_STACK_SIZE },
    >,
    pub(super) config: TemporalProjectionConfig,
    pub(super) layout: MotionFieldLayout,
    pub(super) tip: Option<TipReferencePair>,
    pub(super) tip_mode: bool,
    pub(super) fill_tip_holes: bool,
}

pub(super) struct ScheduledTemporalProjection {
    pub(super) slot: usize,
    pub(super) source: TemporalProjectionSource,
    pub(super) source_layout: MotionFieldLayout,
}

impl BandedTemporalContext {
    /// The band of row `y8`; band heights are powers of two, so a shift
    /// replaces the division on this per-block read.
    fn band_index(&self, y8: usize) -> usize {
        y8 >> self.layout.band_rows8().trailing_zeros()
    }

    pub(super) fn row(&self, y8: usize) -> Option<&[ProjectedTemporalMotionCell]> {
        if y8 >= self.layout.height8() {
            return None;
        }
        let band = self
            .bands
            .get(self.band_index(y8))?
            .published
            .get()?
            .as_ref()?;
        let start = y8
            .checked_sub(band.row_base8)?
            .checked_mul(self.layout.width8())?;
        band.field
            .get(start..start.checked_add(self.layout.width8())?)
    }

    pub(super) fn cell(&self, y8: usize, x8: usize) -> Option<ProjectedTemporalMotionCell> {
        self.row(y8)?.get(x8).copied()
    }

    pub(super) fn trajectory_cell(
        &self,
        reference: usize,
        y8: usize,
        x8: usize,
    ) -> Option<MotionVector> {
        if y8 >= self.layout.height8() || x8 >= self.layout.width8() {
            return None;
        }
        let guard = self.bands.get(self.band_index(y8))?.trajectories.lock();
        guard.as_ref()?.cell(reference, y8, x8)
    }

    fn fail(&self) {
        for band in &self.bands {
            let _ = band.published.set(None);
        }
    }
}

struct TrajectoryScratchLease<'a> {
    buffers: Option<&'a DecodeBuffers>,
    scratch: Option<OwnedTrajectoryScratch>,
}

impl<'a> TrajectoryScratchLease<'a> {
    fn acquire(buffers: Option<&'a DecodeBuffers>, cells: usize) -> Self {
        let scratch = buffers
            .map(|buffers| buffers.take_trajectory_scratch(cells))
            .unwrap_or_default();
        Self {
            buffers,
            scratch: Some(scratch),
        }
    }

    fn scratch_mut(&mut self) -> &mut OwnedTrajectoryScratch {
        self.scratch
            .get_or_insert_with(OwnedTrajectoryScratch::default)
    }
}

impl Drop for TrajectoryScratchLease<'_> {
    fn drop(&mut self) {
        if let (Some(buffers), Some(scratch)) = (self.buffers, self.scratch.take()) {
            buffers.give_trajectory_scratch(scratch);
        }
    }
}

impl TemporalBandPlan {
    pub(crate) fn len(&self) -> usize {
        self.layout.band_count()
    }

    pub(crate) fn rows8(&self, index: usize) -> Range<usize> {
        self.layout.rows8(index)
    }

    /// Reference bands read by this projection, with duplicate slots removed.
    pub(crate) fn requirements(&self, index: usize) -> impl Iterator<Item = (usize, usize)> + '_ {
        self.projections
            .iter()
            .flatten()
            .enumerate()
            .filter(move |(position, projection)| {
                index < projection.source_layout.band_count()
                    && !self.projections[..*position]
                        .iter()
                        .flatten()
                        .any(|previous| {
                            previous.slot == projection.slot
                                && index < previous.source_layout.band_count()
                        })
            })
            .map(move |(_, projection)| (projection.slot, index))
    }

    /// Whether every reference band projection `index` reads is published
    /// (or failed); a slot without a field reads nothing.
    pub(crate) fn sources_settled(
        &self,
        index: usize,
        fields: &[Option<crate::prediction::inter::MotionFieldHandle>],
    ) -> bool {
        self.requirements(index).all(|(slot, band)| {
            fields
                .get(slot)
                .and_then(Option::as_ref)
                .is_none_or(|field| field.band_settled(band))
        })
    }

    pub(crate) fn project<'a>(
        &self,
        backend: splot_core::simd::SimdBackend,
        context: &TemporalMvContext,
        index: usize,
        mut source_band: impl FnMut(usize, usize) -> Option<&'a TemporalMotionBand>,
    ) -> crate::Result<()> {
        let banded = context
            .banded
            .as_ref()
            .ok_or(crate::DecodeHeaderStateError::InvalidInterTileSchedulingState)?;
        let band = banded
            .bands
            .get(index)
            .ok_or(crate::DecodeHeaderStateError::InvalidInterTileSchedulingState)?;
        if let Some(published) = band.published.get() {
            return published.as_ref().map(|_| ()).ok_or_else(|| {
                crate::DecodeHeaderStateError::InvalidInterTileSchedulingState.into()
            });
        }
        let rows = self.rows8(index);
        if rows.is_empty() {
            return Err(crate::DecodeHeaderStateError::InvalidInterTileSchedulingState.into());
        }
        let row_count = rows.len();
        let width8 = self.layout.width8();
        let cells = width8
            .checked_mul(row_count)
            .ok_or(crate::DecodeHeaderStateError::InvalidInterTileSchedulingState)?;
        let mut storage = band.spare.lock().take().unwrap_or_default();
        let mut field_cells = core::mem::take(&mut storage.field);
        field_cells.clear();
        field_cells.try_reserve_exact(cells).map_err(|_| {
            crate::DecodeError::from(splot_recon::ReconError::WorkspaceAllocationFailed {
                plane: splot_recon::PlaneId::Y,
                context: "inter temporal motion band",
            })
        })?;
        field_cells.resize(cells, ProjectedTemporalMotionCell::default());
        let mut field = ProjectedTemporalMotionField {
            width8,
            height8: row_count,
            cells: field_cells,
        };
        let buffers = banded.buffers.as_ref().map(|shared| shared.0.as_ref());
        let mut scratch_lease = if self.config.enable_trajectory {
            let total_trajectory_cells = cells
                .checked_mul(context.ref_order_hints.len())
                .ok_or(crate::DecodeHeaderStateError::InvalidInterTemporalMotionState)?;
            Some(TrajectoryScratchLease::acquire(
                buffers,
                total_trajectory_cells,
            ))
        } else {
            None
        };
        let mut trajectories = if let Some(lease) = scratch_lease.as_mut() {
            let total_trajectory_cells = cells.saturating_mul(context.ref_order_hints.len());
            let pooled_fields =
                buffers.and_then(|b| b.take_trajectory_fields(total_trajectory_cells));
            Some(OwnedTrajectoryBand::new(
                width8,
                self.layout.height8(),
                rows.start,
                row_count,
                context.ref_order_hints.len(),
                self.config.step,
                self.config.unit_size8,
                pooled_fields,
                lease.scratch_mut(),
            )?)
        } else {
            None
        };
        let outcome = (|| -> crate::Result<()> {
            let mut output = ProjectedFieldBand {
                cells: &mut field.cells,
                width8,
                height8: self.layout.height8(),
                row_base: rows.start,
            };
            let mut lanes = banded.lanes.lock();
            for (pass, projection) in self.projections.iter().flatten().enumerate() {
                if index >= projection.source_layout.band_count() {
                    continue;
                }
                let source = source_band(projection.slot, index)
                    .ok_or(crate::DecodeHeaderStateError::InvalidInterTileSchedulingState)?;
                if source.layout != projection.source_layout
                    || source.row_base8 != projection.source_layout.rows8(index).start
                {
                    return Err(
                        crate::DecodeHeaderStateError::InvalidInterTileSchedulingState.into(),
                    );
                }
                let mut trajectory = trajectories.as_mut().map(OwnedTrajectoryBand::as_band);
                project_temporal_motion_field(
                    backend,
                    &mut lanes,
                    &projection.source,
                    source,
                    rows.clone(),
                    (self.config.step, self.config.unit_size8),
                    trajectory.as_mut().map(|band| (band, pass != 0)),
                    &mut output,
                );
            }
            drop(lanes);
            if self.tip_mode {
                if let Some(references) = self.tip {
                    prepare_tip_field(
                        backend,
                        &mut field,
                        references,
                        self.config.step,
                        self.config.unit_size8,
                        self.fill_tip_holes,
                    )?;
                }
            } else {
                fill_temporal_sampling_gaps(&mut field, self.config.step, self.config.unit_size8);
            }
            Ok(())
        })();
        let finished_trajectories = trajectories.map(OwnedTrajectoryBand::finish);
        if let Err(error) = outcome {
            if let (Some(fields), Some(buffers)) = (finished_trajectories, buffers) {
                buffers.give_trajectory_fields(fields);
            }
            *band.spare.lock() = Some(TemporalBandResult {
                row_base8: rows.start,
                field: core::mem::take(&mut field.cells),
            });
            return Err(error);
        }
        *band.trajectories.lock() = finished_trajectories;
        let result = TemporalBandResult {
            row_base8: rows.start,
            field: core::mem::take(&mut field.cells),
        };
        let _ = band.published.set(Some(result));
        Ok(())
    }

    pub(crate) fn fail(context: &TemporalMvContext) {
        if let Some(banded) = &context.banded {
            banded.fail();
        }
    }
}

/// Read-only resolve-pass view of a [`TemporalMvContext`] with the active
/// band's trajectory grid borrowed directly off the slot.
#[derive(Clone, Copy)]
pub(crate) struct TemporalMvView<'a> {
    pub(super) context: &'a TemporalMvContext,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) band_trajectories: Option<&'a OwnedTrajectoryFields>,
}

impl TemporalMvView<'_> {
    pub(crate) fn order_hint_mv_context(&self) -> OrderHintMvContext<'_> {
        self.context.order_hint_mv_context()
    }

    fn trajectory_cell(&self, reference: usize, y8: usize, x8: usize) -> Option<MotionVector> {
        if let Some(trajectories) = self.band_trajectories {
            return trajectories.cell(reference, y8, x8);
        }
        self.context.trajectory_cell(reference, y8, x8)
    }

    pub(in super::super) fn tip_references(&self) -> Option<TipReferencePair> {
        self.context.tip_references()
    }

    pub(in super::super) fn tip_spatial_mvs(
        &self,
        grid: &NeighbourMvGrid,
        block: &MvBlockContext,
        probe: RelativeProbe,
        cell: &NeighbourCell,
    ) -> Option<[MotionVector; 2]> {
        self.context.tip_spatial_mvs(grid, block, probe, cell)
    }

    pub(in super::super) fn tip_spatial_single_candidates(
        &self,
        grid: &NeighbourMvGrid,
        block: &MvBlockContext,
        probe: RelativeProbe,
        cell: &NeighbourCell,
    ) -> Option<[(i8, MotionVector); 2]> {
        self.context
            .tip_spatial_single_candidates(grid, block, probe, cell)
    }

    pub(in super::super) fn derive_tip_base_mv(
        &self,
        references: [i8; 2],
        mvs: [MotionVector; 2],
    ) -> Option<MotionVector> {
        self.context.derive_tip_base_mv(references, mvs)
    }

    pub(in super::super) fn motion_field_mv(
        &self,
        ref_frame: i8,
        y8: usize,
        x8: usize,
    ) -> Option<MotionVector> {
        let ref_index = usize::try_from(ref_frame).ok()?;
        if let Some(mv) = self.trajectory_cell(ref_index, y8, x8) {
            return Some(mv);
        }
        let ref_to_dst = self.context.ref_relative_dist(ref_frame)?;
        let cell = self.context.projected_cell(y8, x8)?;
        if !cell.valid {
            return None;
        }
        Some(project_mv(cell.mv(), ref_to_dst, cell.ref_offset()))
    }

    pub(in super::super) fn derive_spatial_mv(
        &self,
        dst_ref: i8,
        candidate_ref: i8,
        candidate_mv: MotionVector,
        y8: usize,
        x8: usize,
    ) -> Option<MotionVector> {
        let dst = usize::try_from(dst_ref).ok()?;
        let candidate = usize::try_from(candidate_ref).ok()?;
        if let (Some(dst_mv), Some(candidate_trajectory)) = (
            self.trajectory_cell(dst, y8, x8),
            self.trajectory_cell(candidate, y8, x8),
        ) {
            return Some(derive_mv_from_trajectories(
                candidate_mv,
                dst_mv,
                candidate_trajectory,
            ));
        }

        self.context
            .order_hint_mv_context()
            .derive_spatial_mv(dst_ref, candidate_ref, candidate_mv)
    }

    pub(in super::super) fn derive_compound_spatial_mvs(
        &self,
        dst_refs: [i8; 2],
        candidate_ref: i8,
        candidate_mv: MotionVector,
        y8: usize,
        x8: usize,
    ) -> Option<[MotionVector; 2]> {
        let candidate = usize::try_from(candidate_ref).ok()?;
        let candidate_trajectory = self.trajectory_cell(candidate, y8, x8)?;
        let mut derived = [MotionVector::ZERO; 2];
        for (index, dst_ref) in dst_refs.into_iter().enumerate() {
            let dst = usize::try_from(dst_ref).ok()?;
            derived[index] = derive_mv_from_trajectories(
                candidate_mv,
                self.trajectory_cell(dst, y8, x8)?,
                candidate_trajectory,
            );
        }
        Some(derived)
    }

    pub(in super::super) fn single_ref_weight(&self, ref_frame: i8) -> Option<u32> {
        let dist = self.context.ref_relative_dist(ref_frame)?;
        Some(if dist.abs() <= 2 { 2 } else { 1 })
    }
}

/// Owns a band's trajectory grid while `resolve` runs, returning it to the
/// context's shared pool once the band finishes (or retains it on retry).
pub(crate) struct BandTrajectoriesGuard<'a> {
    pub(super) context: &'a TemporalMvContext,
    pub(super) band: usize,
    pub(super) trajectories: Option<OwnedTrajectoryFields>,
}

impl BandTrajectoriesGuard<'_> {
    pub(crate) fn view(&self) -> TemporalMvView<'_> {
        TemporalMvView {
            context: self.context,
            band_trajectories: self.trajectories.as_ref(),
        }
    }

    pub(crate) fn retain(mut self) {
        if let (Some(trajectories), Some(banded)) = (self.trajectories.take(), &self.context.banded)
            && let Some(slot) = banded.bands.get(self.band)
        {
            *slot.trajectories.lock() = Some(trajectories);
        }
    }
}

impl Drop for BandTrajectoriesGuard<'_> {
    fn drop(&mut self) {
        if let (Some(trajectories), Some(banded)) = (self.trajectories.take(), &self.context.banded)
            && let Some(shared) = &banded.buffers
        {
            shared.0.give_trajectory_fields(trajectories);
        }
    }
}
