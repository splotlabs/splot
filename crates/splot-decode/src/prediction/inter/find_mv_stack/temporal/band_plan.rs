// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Band-scheduled AV2 § 7.9 temporal motion projection and resolve-pass view.

use std::ops::Range;
use std::sync::OnceLock;

use parking_lot::Mutex;

use super::{
    ChunkLanes, DecodeBuffers, MotionFieldLayout, MotionVector, OwnedTrajectoryBand,
    OwnedTrajectoryFields, ProjectedFieldBand, ProjectedTemporalMotionCell,
    ProjectedTemporalMotionField, TemporalMotionBand, TemporalMvContext, TemporalProjectionConfig,
    TemporalProjectionSource, TipReferencePair, TrajectoryState, derive_mv_from_trajectories,
    fill_temporal_sampling_gaps, prepare_tip_field, project_mv, project_temporal_motion_field,
    selection, unpack_projected,
};

std::thread_local! {
    static TEMPORAL_CHUNK_LANES: std::cell::RefCell<Box<ChunkLanes>> = std::cell::RefCell::new(Box::default());
}

pub_structs! {
    /// Band projection plan for a frame's temporal motion field.
    pub struct TemporalBandPlan {
        pub(super) projections: splot_core::tile::InlineVec<Option<ScheduledTemporalProjection>, { selection::MFMV_STACK_SIZE }>,
        pub(super) config: TemporalProjectionConfig, pub(super) layout: MotionFieldLayout,
        pub(super) tip: Option<TipReferencePair>, pub(super) tip_mode: bool, pub(super) fill_tip_holes: bool,
    }
    /// Read-only resolve-pass view of a `TemporalMvContext`.
    #[derive(Clone, Copy)]
    pub struct TemporalMvView<'a> { pub(super) context: &'a TemporalMvContext, pub(super) trajectories: TrajectoryView<'a> }
    /// Owns a band's trajectory grid while `resolve` runs, returning it to the pool on drop.
    pub struct BandTrajectoriesGuard<'a> {
        pub(super) context: &'a TemporalMvContext, pub(super) band: usize, pub(super) trajectories: Option<OwnedTrajectoryFields>,
    }
}

fms_structs! {
    #[derive(Debug)]
    pub(super) struct BandedTemporalContext { pub(super) layout: MotionFieldLayout, pub(super) bands: Vec<TemporalBandSlot> }
    #[derive(Debug, Default)]
    pub(super) struct TemporalBandSlot {
        pub(super) published: OnceLock<Option<TemporalBandResult>>,
        pub(super) trajectories: Mutex<Option<OwnedTrajectoryFields>>,
        pub(super) spare: Mutex<Option<TemporalBandResult>>,
    }
    #[derive(Debug, Default)]
    pub(super) struct TemporalBandResult {
        pub(super) row_base8: usize, pub(super) field: Vec<ProjectedTemporalMotionCell>,
        pub(super) spare_trajectories: Option<OwnedTrajectoryFields>,
    }
    pub(super) struct ScheduledTemporalProjection {
        pub(super) slot: usize, pub(super) source: TemporalProjectionSource,
    }
}

#[derive(Clone, Copy)]
pub(super) enum TrajectoryView<'a> {
    None,
    Whole(&'a TrajectoryState),
    Band(&'a OwnedTrajectoryFields),
}

pub(super) fn recycle_fields(
    buffers: Option<&DecodeBuffers>,
    spare: &mut Option<OwnedTrajectoryFields>,
    mut fields: OwnedTrajectoryFields,
) {
    if let Some(b) = buffers {
        b.give_trajectory_fields(fields);
    } else {
        fields.clear();
        *spare = Some(fields);
    }
}

impl BandedTemporalContext {
    fms_fns! {
        fn band_index(&self, y8: usize) -> usize => y8 >> self.layout.band_rows8().trailing_zeros();
        pub(super) fn row(&self, y8: usize) -> Option<&[ProjectedTemporalMotionCell]> => {
            if y8 >= self.layout.height8() { return None; }
            let band = self.bands.get(self.band_index(y8))?.published.get()?.as_ref()?;
            let start = y8.checked_sub(band.row_base8)?.checked_mul(self.layout.width8())?;
            band.field.get(start..start.checked_add(self.layout.width8())?)
        };
        pub(super) fn cell(&self, y8: usize, x8: usize) -> Option<ProjectedTemporalMotionCell> => self.row(y8)?.get(x8).copied();
        fn fail(&self) => { for b in &self.bands { let _ = b.published.set(None); } };
    }
}

impl TemporalBandPlan {
    fms_fns! {
        pub(crate) fn len(&self) -> usize => self.layout.band_count();
        pub(crate) fn rows8(&self, index: usize) -> Range<usize> => self.layout.rows8(index);
        pub(crate) fn requirements(&self, index: usize) -> impl Iterator<Item = (usize, usize)> + '_ => self.projections.iter().flatten().enumerate().filter(move |(pos, p)| {
            index < p.source.layout.band_count()
                && !self.projections[..*pos].iter().flatten().any(|prev| prev.slot == p.slot && index < prev.source.layout.band_count())
        }).map(move |(_, p)| (p.slot, index));

        pub(crate) fn sources_settled(&self, index: usize, fields: &[Option<crate::prediction::inter::MotionFieldHandle>]) -> bool => {
            self.requirements(index).all(|(slot, band)| fields.get(slot).and_then(Option::as_ref).is_none_or(|f| f.band_settled(band)))
        };

        pub(crate) fn project['a](&self, backend: splot_core::simd::SimdBackend, context: &TemporalMvContext, index: usize, mut source_band: impl FnMut(usize, usize) -> Option<&'a TemporalMotionBand>) -> crate::Result<()> => {
            let err = || crate::DecodeHeaderStateError::InvalidInterTileSchedulingState;
            let band = context.banded.as_ref().ok_or_else(err)?.bands.get(index).ok_or_else(err)?;
            if let Some(pubd) = band.published.get() { return pubd.as_ref().map(|_| ()).ok_or_else(|| err().into()); }
            let rows = self.rows8(index);
            if rows.is_empty() { return Err(err().into()); }
            let (row_count, width8) = (rows.len(), self.layout.width8());
            let cells = width8.checked_mul(row_count).ok_or_else(err)?;
            let mut storage = band.spare.lock().take().unwrap_or_default();
            let mut field_cells = core::mem::take(&mut storage.field);
            field_cells.clear();
            field_cells.try_reserve_exact(cells).map_err(|_| crate::DecodeError::from(splot_recon::ReconError::WorkspaceAllocationFailed { plane: splot_recon::PlaneId::Y, context: "inter temporal motion band" }))?;
            field_cells.resize(cells, ProjectedTemporalMotionCell::default());
            let mut field = ProjectedTemporalMotionField { width8, height8: row_count, cells: field_cells };
            let buffers = context.buffers.as_deref();
            let mut scratch = self.config.enable_trajectory.then(|| buffers.map(DecodeBuffers::take_trajectory_scratch).unwrap_or_default());
            let mut spare_traj = storage.spare_trajectories.take();
            let outcome = (|| -> crate::Result<Option<OwnedTrajectoryFields>> {
                let mut trajectories = if let Some(s) = scratch.as_mut() {
                    let pooled = spare_traj.take().or_else(|| buffers.and_then(DecodeBuffers::take_trajectory_fields));
                    Some(OwnedTrajectoryBand::new(width8, self.layout.height8(), rows.start, row_count, context.ref_order_hints.len(), self.config.step, self.config.unit_size8, pooled, s)?)
                } else { None };
                let inner = (|| -> crate::Result<()> {
                    let mut output = ProjectedFieldBand { cells: &mut field.cells, width8, height8: self.layout.height8(), row_base: rows.start };
                    crate::support::reusable_scratch::with_reusable_scratch(&TEMPORAL_CHUNK_LANES, |lanes| -> crate::Result<()> {
                        for (pass, p) in self.projections.iter().flatten().enumerate() {
                            if index >= p.source.layout.band_count() { continue; }
                            let src = source_band(p.slot, index).ok_or_else(err)?;
                            if src.layout != p.source.layout || src.row_base8 != p.source.layout.rows8(index).start { return Err(err().into()); }
                            let mut traj = trajectories.as_mut().map(OwnedTrajectoryBand::as_band);
                            project_temporal_motion_field(backend, lanes, &p.source, src, rows.clone(), (self.config.step, self.config.unit_size8), traj.as_mut().map(|b| (b, pass != 0)), &mut output);
                        }
                        Ok(())
                    })?;
                    if self.tip_mode {
                        if let Some(refs) = self.tip { prepare_tip_field(backend, DecodeBuffers::kernels_of(context.buffers.as_ref()), &mut field, refs, self.config.step, self.config.unit_size8, self.fill_tip_holes)?; }
                    } else { fill_temporal_sampling_gaps(&mut field, self.config.step, self.config.unit_size8); }
                    Ok(())
                })();
                let finished = trajectories.map(OwnedTrajectoryBand::finish);
                if let Err(e) = inner {
                    if let Some(f) = finished { recycle_fields(buffers, &mut spare_traj, f); }
                    return Err(e);
                }
                Ok(finished)
            })();
            if let (Some(b), Some(s)) = (buffers, scratch) { b.give_trajectory_scratch(s); }
            let mut result = TemporalBandResult { row_base8: rows.start, field: core::mem::take(&mut field.cells), spare_trajectories: spare_traj };
            match outcome {
                Ok(fin) => {
                    *band.trajectories.lock() = fin;
                    if let Err(Some(mut res)) = band.published.set(Some(result)) {
                        if let Some(f) = band.trajectories.lock().take() { recycle_fields(buffers, &mut res.spare_trajectories, f); }
                        *band.spare.lock() = Some(res);
                    }
                    Ok(())
                }
                Err(e) => {
                    if let Some(f) = result.spare_trajectories.take() && let Some(b) = buffers { b.give_trajectory_fields(f); }
                    *band.spare.lock() = Some(result);
                    Err(e)
                }
            }
        };

        pub(crate) fn fail(context: &TemporalMvContext) => { if let Some(b) = &context.banded { b.fail(); } };
    }
}

impl core::ops::Deref for TemporalMvView<'_> {
    type Target = TemporalMvContext;
    #[inline]
    fn deref(&self) -> &Self::Target {
        self.context
    }
}

impl TemporalMvView<'_> {
    #[cfg(test)]
    pub(super) fn band_trajectories(&self) -> Option<&OwnedTrajectoryFields> {
        match self.trajectories {
            TrajectoryView::Band(fields) => Some(fields),
            TrajectoryView::None | TrajectoryView::Whole(_) => None,
        }
    }

    fms_fns! {
        #[inline]
        pub(super) fn trajectory_cell(&self, reference: usize, y8: usize, x8: usize) -> Option<MotionVector> => match self.trajectories {
            TrajectoryView::None => None,
            TrajectoryView::Whole(s) => s.trajectory_cell(reference, y8, x8),
            TrajectoryView::Band(f) => f.cell(reference, y8, x8),
        };

        #[inline]
        pub(in super::super) fn motion_field_mv(&self, ref_frame: i8, y8: usize, x8: usize) -> Option<MotionVector> => {
            if let Some(mv) = self.trajectory_cell(usize::try_from(ref_frame).ok()?, y8, x8) { return Some(mv); }
            let dist = self.context.ref_relative_dist(ref_frame)?;
            let (mv, offset) = unpack_projected(self.context.projected_cell(y8, x8)?)?;
            Some(project_mv(mv, dist, offset))
        };

        pub(in super::super) fn derive_spatial_mv(&self, dst_ref: i8, cand_ref: i8, cand_mv: MotionVector, y8: usize, x8: usize) -> Option<MotionVector> => {
            let (dst, cand) = (usize::try_from(dst_ref).ok()?, usize::try_from(cand_ref).ok()?);
            if let (Some(dmv), Some(ct)) = (self.trajectory_cell(dst, y8, x8), self.trajectory_cell(cand, y8, x8)) {
                return Some(derive_mv_from_trajectories(cand_mv, dmv, ct));
            }
            self.context.order_hint_mv_context().derive_spatial_mv(dst_ref, cand_ref, cand_mv)
        };

        pub(in super::super) fn derive_compound_spatial_mvs(&self, dst_refs: [i8; 2], cand_ref: i8, cand_mv: MotionVector, y8: usize, x8: usize) -> Option<[MotionVector; 2]> => {
            let ct = self.trajectory_cell(usize::try_from(cand_ref).ok()?, y8, x8)?;
            let mut out = [MotionVector::ZERO; 2];
            for (i, dr) in dst_refs.into_iter().enumerate() {
                out[i] = derive_mv_from_trajectories(cand_mv, self.trajectory_cell(usize::try_from(dr).ok()?, y8, x8)?, ct);
            }
            Some(out)
        };

        #[inline]
        pub(in super::super) fn single_ref_weight(&self, ref_frame: i8) -> Option<u32> => Some(if self.context.ref_relative_dist(ref_frame)?.abs() <= 2 { 2 } else { 1 });
    }
}

impl BandTrajectoriesGuard<'_> {
    fms_fns! {
        pub(crate) fn view(&self) -> TemporalMvView<'_> => TemporalMvView {
            context: self.context,
            trajectories: match &self.trajectories { Some(f) => TrajectoryView::Band(f), None => TrajectoryView::None },
        };
        pub(crate) fn retain(mut self) => {
            if let (Some(t), Some(b)) = (self.trajectories.take(), &self.context.banded) && let Some(s) = b.bands.get(self.band) {
                *s.trajectories.lock() = Some(t);
            }
        };
    }
}

impl Drop for BandTrajectoriesGuard<'_> {
    fn drop(&mut self) {
        let Some(t) = self.trajectories.take() else {
            return;
        };
        if let Some(shared) = &self.context.buffers {
            shared.give_trajectory_fields(t);
        } else if let Some(slot) = self
            .context
            .banded
            .as_ref()
            .and_then(|b| b.bands.get(self.band))
        {
            recycle_fields(
                None,
                &mut slot
                    .spare
                    .lock()
                    .get_or_insert_with(Default::default)
                    .spare_trajectories,
                t,
            );
        }
    }
}
