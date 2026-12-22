// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use std::sync::atomic::Ordering;

use splot_recon::{HorizontalFilter, InterpolationFilter, PlaneId, PlaneRect};

use super::{
    BlockEvidenceState, BlockEvidenceStatus, BlockReference, CaptureState, MotionVector,
    intersection,
};

pub_structs! {
    /// One reference read in the selected native plane (border extension can repeat a coordinate).
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct PredictionOperand {
        /// Column after clipping to the reference.
        pub x: usize,
        /// Row after clipping to the reference.
        pub y: usize,
        pub value: u16,
    }
    /// Inputs to the prediction stage paired with its stage output evidence.
    #[derive(Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub struct PredictionEvidence {
        /// Prediction unit in samples of the selected plane.
        pub block: PlaneRect,
        pub operation: PredictionOperation,
        /// Input samples in edge or filter order.
        pub operands: Vec<PredictionOperand>,
    }
    pub(crate) struct Selection<'a> {
        pub(super) state: &'a BlockEvidenceState, pub(crate) plane: PlaneId, pub(crate) point: PlaneRect,
    }
}
pub_enums! {
    /// Arithmetic for the selected prediction, in AV2 sample units.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum PredictionOperation {
        /// Rounded average of the left edge (§ 7.13.2.10).
        DcLeft {
            /// Base-2 logarithm of the block height.
            shift: u8,
        },
        /// Rounded average of the above edge (§ 7.13.2.10).
        DcAbove {
            /// Base-2 logarithm of the block width.
            shift: u8,
        },
        /// Horizontal filter with an identity vertical pass (§ 7.13.3.18).
        Horizontal {
            reference: BlockReference,
            /// Displacement in eighths of a luma sample.
            vector: MotionVector,
            /// Signaled filter, before the adjustment for small blocks.
            interpolation: InterpolationFilter,
            /// Filter that the decoder applied to the plane.
            filter: HorizontalFilter,
        },
    }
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
