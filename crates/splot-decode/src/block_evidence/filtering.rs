// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use std::sync::atomic::Ordering;

use splot_recon::{CcsoSample, PlaneId, PlaneRect};

use super::{
    BlockEvidenceState, BlockEvidenceStatus, CaptureState, DecodeStage, StageEvidence,
    StageEvidenceStatus,
};

/// The branch taken at one point within a CCSO stripe.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum CcsoEvidence {
    /// The stripe bypassed CCSO for this plane.
    PlaneDisabled,
    /// The plane was active but the unit flag was zero.
    UnitDisabled,
    /// The classifier selected this signed offset, including a possible zero.
    Applied(CcsoSample),
}

/// A single observed sample operation. The frame and stage records identify
/// the point, plane, bit depth and reference picture before display film grain.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum SampleCalculation {
    /// § 7.14.3 luma reconstruction before loop filters.
    Reconstruction {
        /// Native predicted value.
        prediction: i32,
        /// Signed inverse transform output. Absent for a skipped residual.
        residual: Option<i32>,
        /// Observed output after Clip1.
        result: i32,
    },
    /// § 7.19.1 cross-component sample offset.
    Ccso {
        /// Native sample after CDEF.
        input: i32,
        /// Local branch, independent of the plane-level stage status.
        operation: CcsoEvidence,
        /// Observed sample before restoration.
        result: i32,
    },
}

impl BlockEvidenceState {
    pub(crate) fn ccso_point(&self) -> Option<(PlaneId, PlaneRect)> {
        let selection = self.request.stage_samples?;
        if selection.operation != Some(DecodeStage::Ccso) {
            return None;
        }
        self.stage_region()
    }

    pub(crate) fn record_ccso(&self, evidence: CcsoEvidence) {
        let mut state = self.state.lock();
        if state.finished || state.stopped.is_some() {
            return;
        }
        if state.ccso.replace(evidence).is_some() {
            state.stopped = Some(BlockEvidenceStatus::Unavailable);
            self.stopped.store(true, Ordering::Relaxed);
        }
    }
}

impl CaptureState {
    pub(super) fn finish_calculation(
        &mut self,
        operation: Option<DecodeStage>,
        stages: &[StageEvidence],
        status: &mut BlockEvidenceStatus,
    ) -> Option<SampleCalculation> {
        let ccso = self.ccso.take();
        if *status != BlockEvidenceStatus::Complete {
            return None;
        }
        let target = operation?;
        if !matches!(target, DecodeStage::Reconstruction | DecodeStage::Ccso) {
            return None;
        }
        if self.remaining_events == 0 {
            *status = BlockEvidenceStatus::Truncated;
            return None;
        }
        let value = calculation(target, stages, ccso);
        if value.is_some() {
            self.remaining_events -= 1;
        } else {
            *status = BlockEvidenceStatus::Unavailable;
        }
        value
    }
}

fn calculation(
    target: DecodeStage,
    stages: &[StageEvidence],
    ccso: Option<CcsoEvidence>,
) -> Option<SampleCalculation> {
    use StageEvidenceStatus::{Applied, Skipped};
    let read = |id| {
        let stage = stages.iter().find(|s| s.stage == id)?;
        let [value] = stage.samples.as_slice() else {
            return None;
        };
        matches!(stage.status, Applied | Skipped).then_some((stage, *value))
    };
    let (out, result) = read(target)?;
    let agrees = |input: i32, delta: i32| {
        input
            .checked_add(delta)
            .is_some_and(|sum| sum.clamp(0, i32::from(out.bit_depth.max_sample())) == result)
    };
    match target {
        DecodeStage::Reconstruction if out.plane == PlaneId::Y && out.status == Applied => {
            let (source, prediction) = read(DecodeStage::Prediction)?;
            let (stage, delta) = read(DecodeStage::Residual)?;
            if source.status != Applied
                || (stage.status == Skipped && delta != 0)
                || !agrees(prediction, delta)
            {
                return None;
            }
            Some(SampleCalculation::Reconstruction {
                prediction,
                residual: (stage.status == Applied).then_some(delta),
                result,
            })
        }
        DecodeStage::Ccso => {
            let (_, input) = read(DecodeStage::Cdef)?;
            let operation = match (out.status, ccso) {
                (Skipped, Some(CcsoEvidence::PlaneDisabled)) => CcsoEvidence::PlaneDisabled,
                (Applied, Some(op @ (CcsoEvidence::Applied(_) | CcsoEvidence::UnitDisabled))) => op,
                _ => return None,
            };
            let delta = if let CcsoEvidence::Applied(sample) = operation {
                if i32::from(sample.input) != input {
                    return None;
                }
                i32::from(sample.offset)
            } else {
                0
            };
            agrees(input, delta).then_some(SampleCalculation::Ccso {
                input,
                operation,
                result,
            })
        }
        _ => None,
    }
}
