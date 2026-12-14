// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use std::sync::atomic::Ordering;

use splot_recon::{HorizontalFilter, InterpolationFilter, PlaneId, PlaneRect};

use super::{
    BlockEvidenceState, BlockEvidenceStatus, BlockReference, CaptureState, MotionVector,
    intersection,
};

/// One reference read in the selected native plane. Border extension can repeat a coordinate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PredictionOperand {
    /// Reference column after clipping.
    pub x: usize,
    /// Reference row after clipping.
    pub y: usize,
    /// Reconstructed input sample.
    pub value: u16,
}

/// Arithmetic for the selected prediction, in AV2 sample units.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum PredictionOperation {
    /// § 7.13.2.10. Apply Round2 to the sum of the left edge.
    DcLeft {
        /// Log2 of the block height.
        shift: u8,
    },
    /// § 7.13.2.10. Apply Round2 to the sum of the above edge.
    DcAbove {
        /// Log2 of the block width.
        shift: u8,
    },
    /// § 7.13.3.18. Round the Q7 dot product, then round the result
    /// multiplied by 128 for the identity vertical pass and clip to bit depth.
    Horizontal {
        /// List entry and slot when the selected coded frame read its reference.
        reference: BlockReference,
        /// Displacement in eighths of a luma sample.
        vector: MotionVector,
        /// Signalled filter before small-block adjustments.
        interpolation: InterpolationFilter,
        /// Active filter in the plane's own grid.
        filter: HorizontalFilter,
    },
}

/// Inputs to the prediction stage. The corresponding stage gives the output
/// sample, plane, bit depth and exact selected position.
#[derive(Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct PredictionEvidence {
    /// Prediction unit in plane coordinates.
    pub block: PlaneRect,
    /// The branch that produced the sample.
    pub operation: PredictionOperation,
    /// Input samples in edge or filter order.
    pub operands: Vec<PredictionOperand>,
}

pub(crate) struct Selection<'a> {
    pub(super) state: &'a BlockEvidenceState,
    pub(crate) plane: PlaneId,
    pub(crate) point: PlaneRect,
}

impl Selection<'_> {
    pub(crate) fn inside(&self, block: PlaneRect) -> bool {
        intersection(self.point, block).is_some()
    }

    pub(crate) fn record(
        self,
        block: PlaneRect,
        operation: PredictionOperation,
        inputs: impl ExactSizeIterator<Item = PredictionOperand>,
    ) {
        self.store(
            |state| &mut state.prediction,
            |budget| {
                if inputs.len() == 0 {
                    return Err(BlockEvidenceStatus::Unavailable);
                }
                Ok(PredictionEvidence {
                    block,
                    operation,
                    operands: budget.collect(inputs)?,
                })
            },
        );
    }

    pub(super) fn store<T>(
        self,
        slot: fn(&mut CaptureState) -> &mut Option<T>,
        build: impl FnOnce(&mut OperandBudget) -> Result<T, BlockEvidenceStatus>,
    ) {
        let state = &mut *self.state.state.lock();
        if state.finished || state.stopped.is_some() {
            return;
        }
        let Some(stages) = state.stages.as_ref() else {
            return;
        };
        let available = state.remaining_bytes.saturating_sub(stages.bytes());
        let mut budget = OperandBudget(available);
        let stop = if slot(state).is_some() {
            BlockEvidenceStatus::Unavailable
        } else if state.remaining_events == 0 {
            BlockEvidenceStatus::Truncated
        } else {
            match build(&mut budget) {
                Ok(evidence) => {
                    state.remaining_bytes -= available - budget.0;
                    state.remaining_events -= 1;
                    *slot(state) = Some(evidence);
                    return;
                }
                Err(stop) => stop,
            }
        };
        state.stopped = Some(stop);
        self.state.stopped.store(true, Ordering::Relaxed);
    }
}

pub(super) struct OperandBudget(usize);

impl OperandBudget {
    pub(super) fn collect<T>(
        &mut self,
        input: impl ExactSizeIterator<Item = T>,
    ) -> Result<Vec<T>, BlockEvidenceStatus> {
        if input.len() > self.0 / size_of::<T>() {
            return Err(BlockEvidenceStatus::Truncated);
        }
        let mut values = Vec::new();
        values
            .try_reserve_exact(input.len())
            .map_err(|_| BlockEvidenceStatus::AllocationFailed)?;
        self.0 = self
            .0
            .checked_sub(values.capacity() * size_of::<T>())
            .ok_or(BlockEvidenceStatus::Truncated)?;
        values.extend(input);
        Ok(values)
    }
}
