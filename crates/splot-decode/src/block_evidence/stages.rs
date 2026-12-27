// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use splot_recon::{
    BitDepth, CurrentFrameSurface, IntraRectBlockSize, PlaneId, PlaneRect, ReconSample,
};

use super::{
    BlockEvidenceKind, BlockEvidenceRequest, BlockEvidenceState, BlockEvidenceStatus as S,
    StageSelection, intersection,
};
use DecodeStage as D;
use StageEvidenceStatus as E;

impl BlockEvidenceRequest {
    fn stages(self, selection: StageSelection) -> Self {
        let mut request = self.with_kind(BlockEvidenceKind::Stages);
        request.stage_samples = Some(selection);
        request
    }
    fn sample(
        self,
        plane: PlaneId,
        x: usize,
        y: usize,
        operation: DecodeStage,
    ) -> Result<Self, splot_recon::ReconError> {
        Ok(self.stages(StageSelection {
            plane,
            region: PlaneRect::new(x, y, 1, 1)?,
            operation: Some(operation),
        }))
    }
    pub_getters! {
        "Captures sample stages for one native plane region." #[must_use] fn with_stage_samples(self, plane: PlaneId, region: PlaneRect) -> Self => self.stages(StageSelection { plane, region, operation: None });
        "Captures stages and prediction operands for one native plane sample.\n\n# Errors\nReturns a geometry error if the sample rectangle cannot be represented." fn with_prediction_sample(self, plane: PlaneId, x: usize, y: usize) -> Result<Self, splot_recon::ReconError> => self.sample(plane, x, y, D::Prediction);
        "Captures stages and inverse-transform operands of one luma sample.\n\n# Errors\nReturns a geometry error if the sample rectangle cannot be represented." fn with_residual_sample(self, plane: PlaneId, x: usize, y: usize) -> Result<Self, splot_recon::ReconError> => self.sample(plane, x, y, D::Residual);
        "Captures § 7.14.3 luma prediction, signed residual and reconstruction at one point.\n\n# Errors\nReturns a geometry error if the sample rectangle cannot be represented." fn with_reconstruction_sample(self, plane: PlaneId, x: usize, y: usize) -> Result<Self, splot_recon::ReconError> => self.sample(plane, x, y, D::Reconstruction);
        "Captures § 7.19 CCSO branch and luma dependencies of one native plane sample.\n\n# Errors\nReturns a geometry error if the sample rectangle cannot be represented." fn with_ccso_sample(self, plane: PlaneId, x: usize, y: usize) -> Result<Self, splot_recon::ReconError> => self.sample(plane, x, y, D::Ccso);
    }
}

pub_enums! {
    /// Sample boundaries in the AV2 decoder.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum DecodeStage {
        Prediction, Residual,
        /// Samples before the in-loop filters.
        Reconstruction,
        Deblock, Cdef, Ccso, Restoration, Gdf,
        /// Final reference samples, before film grain.
        Reference,
    }
    /// Whether the decoder executed and captured this stage.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum StageEvidenceStatus {
        Applied,
        /// The decoder bypassed the stage in the whole region.
        Skipped,
        /// The decode path has no capture for the stage.
        Unsupported,
        /// The capture does not cover the region.
        Uncaptured,
    }
}
const STAGES: [D; 9] = [
    D::Prediction,
    D::Residual,
    D::Reconstruction,
    D::Deblock,
    D::Cdef,
    D::Ccso,
    D::Restoration,
    D::Gdf,
    D::Reference,
];
pub_structs! {
    /// Samples at one stage for a region in native plane coordinates.
    #[derive(Debug)]
    #[non_exhaustive]
    pub struct StageEvidence {
        pub stage: DecodeStage, pub status: StageEvidenceStatus, pub plane: PlaneId,
        /// Visible rectangle of the plane, in its own samples.
        pub plane_extent: PlaneRect,
        /// Captured rectangle, in samples of the plane; `None` when there are no samples.
        pub region: Option<PlaneRect>,
        pub bit_depth: BitDepth,
        /// Samples of `region` in raster order; only residual samples can be negative.
        pub samples: Vec<i32>,
    }
    #[derive(Default)]
    struct StageBuffer { samples: Vec<i32>, covered: usize, skipped: bool, applied: bool }
    pub(super) struct StageSamples {
        pub(super) plane: PlaneId, pub(super) region: PlaneRect,
        extent: PlaneRect, buffers: [StageBuffer; STAGES.len()],
    }
}
const UNCOVERED_SAMPLE: i32 = i32::MIN;
impl StageSamples {
    pub fn new(plane: PlaneId, region: PlaneRect, extent: PlaneRect) -> Self {
        Self {
            plane,
            region,
            extent,
            buffers: Default::default(),
        }
    }
    pub(super) fn bytes(&self) -> usize {
        self.buffers
            .iter()
            .map(|b| b.samples.capacity() * size_of::<i32>())
            .sum()
    }
    pub(super) fn record(
        &mut self,
        stage: D,
        source: PlaneRect,
        applied: bool,
        budget: usize,
        mut sample: impl FnMut(usize, usize) -> Option<i32>,
    ) -> Result<(), S> {
        let Some(overlap) = intersection(self.region, source) else {
            return Ok(());
        };
        let budget = budget.saturating_sub(self.bytes());
        let buf = &mut self.buffers[stage as usize];
        buf.applied |= applied;
        buf.skipped |= !applied;
        let count = self
            .region
            .width()
            .checked_mul(self.region.height())
            .ok_or(S::Truncated)?;
        if buf.samples.is_empty() {
            if count > budget / size_of::<i32>() {
                return Err(S::Truncated);
            }
            buf.samples
                .try_reserve_exact(count)
                .map_err(|_| S::AllocationFailed)?;
            buf.samples.resize(count, UNCOVERED_SAMPLE);
        }
        let (rx, ry, rw) = (self.region.x(), self.region.y(), self.region.width());
        for y in overlap.y()..(overlap.y() + overlap.height()) {
            for x in overlap.x()..(overlap.x() + overlap.width()) {
                let dst = (y - ry) * rw + x - rx;
                if let Some(value) = sample(x, y) {
                    buf.covered += usize::from(buf.samples[dst] == UNCOVERED_SAMPLE);
                    buf.samples[dst] = value;
                }
            }
        }
        Ok(())
    }
    pub(super) fn finish(
        self,
        bit_depth: BitDepth,
        walked: bool,
        interrupted: bool,
    ) -> Result<Vec<StageEvidence>, S> {
        let mut reports = Vec::new();
        reports
            .try_reserve_exact(STAGES.len())
            .map_err(|_| S::AllocationFailed)?;
        for (stage, buf) in STAGES.into_iter().zip(self.buffers) {
            let captured = !buf.samples.is_empty() && buf.covered == buf.samples.len();
            let status = if captured {
                if buf.applied { E::Applied } else { E::Skipped }
            } else if !interrupted
                && !buf.applied
                && !buf.skipped
                && (!walked || matches!(stage, D::Prediction | D::Residual))
            {
                E::Unsupported
            } else {
                E::Uncaptured
            };
            reports.push(StageEvidence {
                stage,
                status,
                plane: self.plane,
                plane_extent: self.extent,
                region: captured.then_some(self.region),
                bit_depth,
                samples: if captured { buf.samples } else { Vec::new() },
            });
        }
        Ok(reports)
    }
}
pub(super) fn reference<T: ReconSample>(
    state: &BlockEvidenceState,
    frame: &splot_recon::DecodedFrame<T>,
) {
    let Some(super::StageSelection { plane, .. }) = state.request.stage_samples else {
        return;
    };
    let Some(plane_ref) = frame.plane(plane) else {
        return;
    };
    let bounds = plane_ref.visible_rect();
    state.prepare_reference_stage(plane, bounds, frame.bit_depth());
    state.record_stage(D::Reference, plane, bounds, true, |x, y| {
        plane_ref
            .samples()
            .get(y * plane_ref.stride_samples() + x)
            .map(|v| i32::from(v.to_u16()))
    });
}
static ACTIVE_STAGE_CAPTURES: AtomicUsize = AtomicUsize::new(0);
thread_local! {
    static RECON_CAPTURE: RefCell<Option<Arc<BlockEvidenceState>>> = const { RefCell::new(None) };
}
pub(crate) struct ReconStageScope(Option<Arc<BlockEvidenceState>>);
impl ReconStageScope {
    pub(crate) fn install(capture: Arc<BlockEvidenceState>) -> Self {
        ACTIVE_STAGE_CAPTURES.fetch_add(1, Ordering::Relaxed);
        Self(RECON_CAPTURE.replace(Some(capture)))
    }
}
impl Drop for ReconStageScope {
    fn drop(&mut self) {
        RECON_CAPTURE.replace(self.0.take());
        ACTIVE_STAGE_CAPTURES.fetch_sub(1, Ordering::Relaxed);
    }
}
#[inline]
fn is_active() -> bool {
    ACTIVE_STAGE_CAPTURES.load(Ordering::Relaxed) != 0
}
pub(crate) fn selected_plane() -> Option<PlaneId> {
    is_active()
        .then(|| RECON_CAPTURE.with_borrow(|s| Some(s.as_ref()?.stage_region()?.0)))
        .flatten()
}
#[inline]
pub(crate) fn prediction(observe: impl FnOnce(super::operands::Selection<'_>)) {
    selection(D::Prediction, observe);
}

pub(crate) fn selection(stage: D, observe: impl FnOnce(super::operands::Selection<'_>)) {
    if is_active() {
        RECON_CAPTURE.with_borrow(|state| {
            if let Some(state) = state.as_ref()
                && state
                    .request
                    .stage_samples
                    .is_some_and(|s| s.operation == Some(stage))
                && let Some((plane, point)) = state.stage_region()
            {
                observe(super::operands::Selection {
                    state,
                    plane,
                    point,
                });
            }
        });
    }
}
pub(crate) fn captures_block(plane: PlaneId, rect: Option<PlaneRect>) -> bool {
    is_active()
        && RECON_CAPTURE.with_borrow(|s| {
            s.as_ref()
                .and_then(|s| s.stage_region())
                .is_some_and(|(sel, reg)| {
                    plane == sel && rect.and_then(|r| intersection(r, reg)).is_some()
                })
        })
}
pub(crate) fn block_rect(x: usize, y: usize, size: IntraRectBlockSize) -> Option<PlaneRect> {
    PlaneRect::new(x, y, size.width(), size.height()).ok()
}
pub(crate) fn transform_samples(
    stage: D,
    plane: PlaneId,
    rect: Option<PlaneRect>,
    applied: bool,
    mut sample: impl FnMut(usize, usize) -> Option<i32>,
) {
    if is_active()
        && let Some(rect) = rect
        && let Some(state) = RECON_CAPTURE.with_borrow(Clone::clone)
    {
        state.record_stage(stage, plane, rect, applied, |x, y| {
            sample(x - rect.x(), y - rect.y())
        });
    }
}
pub(crate) fn skip_inter_residual(
    block: &crate::prediction::inter::InterResidualBlock,
    (log2_w, log2_h): (u32, u32),
) {
    if is_active()
        && let Ok(size) = IntraRectBlockSize::new(log2_w as u8, log2_h as u8)
    {
        skip_residual(
            block.plane,
            block_rect(usize::from(block.x), usize::from(block.y), size),
        );
    }
}
pub(crate) fn skip_residual(plane: PlaneId, rect: Option<PlaneRect>) {
    transform_samples(D::Residual, plane, rect, false, |_, _| Some(0));
    if plane == PlaneId::Y
        && let Some(rect) = rect
    {
        selection(D::Residual, |s| {
            if s.plane == plane && s.inside(rect) {
                s.skip_residual(rect);
            }
        });
    }
}
/// Records the prediction that `sink` holds at `rect`, before the decoder adds a residual.
#[inline]
pub(crate) fn predicted_block<T: ReconSample>(
    sink: &CurrentFrameSurface<'_, T>,
    plane: PlaneId,
    rect: Option<PlaneRect>,
    has_residual: bool,
) {
    if !captures_block(plane, rect) {
        return;
    }
    if let Some(state) = RECON_CAPTURE.with_borrow(Clone::clone)
        && let Some((_, region)) = state.stage_region()
        && let Some(area) = rect.and_then(|rect| intersection(rect, region))
        && let Ok(mut rows) = sink.rect_rows(plane, area)
    {
        let mut row = rows.next();
        state.record_stage(D::Prediction, plane, area, true, |x, _| {
            let x = x - area.x();
            let value = row?.get(x).map(|v| i32::from(v.to_u16()));
            if x + 1 == area.width() {
                row = rows.next();
            }
            value
        });
    }
    if !has_residual {
        skip_residual(plane, rect);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn residual_requires_full_region_coverage() {
        let area = PlaneRect::new(0, 0, 2, 1).unwrap();
        let left = PlaneRect::new(0, 0, 1, 1).unwrap();
        let right = PlaneRect::new(1, 0, 1, 1).unwrap();
        for complete in [false, true] {
            let mut stages = StageSamples::new(PlaneId::Y, area, area);
            for _ in 0..2 {
                stages
                    .record(DecodeStage::Residual, left, false, 8, |_, _| Some(0))
                    .unwrap();
            }
            if complete {
                stages
                    .record(DecodeStage::Residual, right, true, 8, |_, _| Some(-8))
                    .unwrap();
            }
            let reports = stages.finish(BitDepth::Ten, true, false).unwrap();
            let residual = reports
                .iter()
                .find(|record| record.stage == DecodeStage::Residual)
                .unwrap();
            if complete {
                assert_eq!(residual.status, StageEvidenceStatus::Applied);
                assert_eq!(residual.samples, [0, -8]);
                assert_eq!(residual.region, Some(area));
            } else {
                assert_eq!(residual.status, StageEvidenceStatus::Uncaptured);
                assert!(residual.samples.is_empty());
                assert!(residual.region.is_none());
            }
        }
    }
}
