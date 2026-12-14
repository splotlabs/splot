// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use std::sync::atomic::Ordering;

use splot_recon::{HorizontalFilter, InterpolationFilter, PlaneId, PlaneRect};

use super::{BlockEvidenceState, BlockEvidenceStatus, BlockReference, MotionVector, intersection};

pub_structs! {
    /// One reference read in the selected native plane (border extension can repeat a coordinate).
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct PredictionOperand { pub x: usize, pub y: usize, pub value: u16 }
    /// Inputs to the prediction stage paired with its stage output evidence.
    #[derive(Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub struct PredictionEvidence {
        pub block: PlaneRect, pub operation: PredictionOperation,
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
        DcLeft { shift: u8 },
        DcAbove { shift: u8 },
        Horizontal {
            reference: BlockReference, vector: MotionVector,
            interpolation: InterpolationFilter, filter: HorizontalFilter,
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
        let state = &mut *self.state.state.lock();
        if state.finished || state.stopped.is_some() {
            return;
        }
        let Some(stages) = state.stages.as_ref() else {
            return;
        };
        let available = state.remaining_bytes.saturating_sub(stages.bytes());
        let mut operands = Vec::new();
        let stop = if state.prediction.is_some() || inputs.len() == 0 {
            BlockEvidenceStatus::Unavailable
        } else if state.remaining_events == 0
            || inputs.len() > available / size_of::<PredictionOperand>()
        {
            BlockEvidenceStatus::Truncated
        } else if operands.try_reserve_exact(inputs.len()).is_err() {
            BlockEvidenceStatus::AllocationFailed
        } else {
            operands.extend(inputs);
            state.remaining_events -= 1;
            state.remaining_bytes -= operands.capacity() * size_of::<PredictionOperand>();
            state.prediction = Some(PredictionEvidence {
                block,
                operation,
                operands,
            });
            return;
        };
        state.stopped = Some(stop);
        self.state.stopped.store(true, Ordering::Relaxed);
    }
}
