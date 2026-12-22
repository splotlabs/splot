// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use std::sync::Arc;

use splot_core::symbol::{EntropyCaptureStop, EntropyObserver};
pub use splot_core::symbol::{
    EntropyCdf, EntropyCoding, EntropyCost, EntropyCosts, EntropyState, EntropySymbol,
    EntropySyntax,
};
use splot_core::tables::conversion::{TX_HEIGHT, TX_WIDTH};
use splot_recon::{PlaneId, PlaneRect};

use super::{
    BlockEvidenceData, BlockEvidenceId, BlockEvidenceStatus, BlockEvidenceTile, BlockTransformId,
};
use crate::bitstream::tile_payload::DecodeBlockFrontier;

/// The AV2 revision for captured entropy operations.
pub const ENTROPY_SPEC_VERSION: &str = "1.0.0";
/// The version of the symbol observation schema and its syntax keys.
pub const ENTROPY_SCHEMA_VERSION: u16 = 2;

pub_enums! {
    /// An entropy observation scope within the selected coded frame.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum BlockEntropyScope {
        /// Reads of one coding block, without its parent partition.
        Block(BlockEvidenceId),
        /// Coefficient reads of one transform, without the transform partition syntax.
        Transform(BlockTransformId),
    }
}
impl BlockEntropyScope {
    fn block(self) -> BlockEvidenceId {
        match self {
            Self::Block(block) => block,
            Self::Transform(transform) => transform.block,
        }
    }
}
pub_structs! {
    /// Entropy observations for one scope within the report's coded frame.
    #[derive(Debug)]
    #[non_exhaustive]
    pub struct BlockEntropyEvidence {
        pub scope: BlockEntropyScope,
        /// Size of the tile payload that contains the scope.
        pub tile_payload_bytes: u64,
        /// Reads in decode order, from the requested start ordinal.
        pub symbols: Vec<EntropySymbol>,
        /// Exclusive end ordinal of the scope, also when the budget left out some symbols.
        pub end_ordinal: u64,
        stopped: Option<EntropyCaptureStop>,
    }
}
impl BlockEntropyEvidence {
    /// Returns the transform that owns the read at `symbol_index`, if any.
    #[must_use]
    pub fn transform_for(&self, symbol_index: usize) -> Option<BlockTransformId> {
        let [plane, x, y, size] = self.symbols.get(symbol_index)?.scope_tag()?;
        let plane = match plane {
            0 => PlaneId::Y,
            1 => PlaneId::U,
            2 => PlaneId::V,
            _ => return None,
        };
        let width = *TX_WIDTH.get(size as usize)? as usize;
        let height = *TX_HEIGHT.get(size as usize)? as usize;
        let coded = PlaneRect::new(x as usize, y as usize, width, height).ok()?;
        Some(BlockTransformId::new(self.scope.block(), plane, coded))
    }
    pub(super) fn status(&self) -> Option<BlockEvidenceStatus> {
        Some(match self.stopped? {
            EntropyCaptureStop::Limit => BlockEvidenceStatus::Truncated,
            EntropyCaptureStop::Cancelled => BlockEvidenceStatus::Cancelled,
            EntropyCaptureStop::AllocationFailed => BlockEvidenceStatus::AllocationFailed,
            _ => BlockEvidenceStatus::Unavailable,
        })
    }
}
impl BlockEvidenceTile<'_> {
    pub(crate) fn start_entropy(
        self,
        frontier: &DecodeBlockFrontier,
    ) -> Option<(BlockEntropyScope, EntropyObserver)> {
        let state = &self.recorder.state;
        if state.request.entropy_costs {
            let scope = BlockEntropyScope::Block(self.block_id(frontier)?);
            return Some((scope, EntropyObserver::new(0, 0, || false)));
        }
        let scope = state.request.entropy?;
        if scope.block().tile != self.tile || self.block_id(frontier)? != scope.block() {
            return None;
        }
        let capture = state.state.lock();
        let owner = Arc::clone(state);
        let observer = EntropyObserver::new(
            capture.remaining_events,
            capture.remaining_bytes,
            move || owner.cancelled(),
        )
        .with_start(state.request.entropy_start);
        Some((scope, observer))
    }
    pub(crate) fn finish_entropy(
        self,
        scope: BlockEntropyScope,
        tile_payload_bytes: u64,
        observer: EntropyObserver,
    ) {
        let capture = observer.into_capture();
        if self.recorder.state.request.entropy_costs {
            let block = scope.block();
            let costs = BlockEvidenceData::EntropyCosts(capture.costs);
            return self.record(block, None, block.coded, costs);
        }
        if matches!(scope, BlockEntropyScope::Transform(_)) && capture.end_ordinal == 0 {
            return;
        }
        let state = &mut *self.recorder.state.state.lock();
        if state.finished || state.frames_selected != self.recorder.frame_number {
            return;
        }
        state.entropy = Some(BlockEntropyEvidence {
            scope,
            tile_payload_bytes,
            symbols: capture.symbols,
            end_ordinal: capture.end_ordinal,
            stopped: capture.stopped,
        });
    }
}
