// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Crate-private AV2 tile-payload decode boundary planning.
//!
//! Feature tracking: `DECODE-TILE-PAYLOAD-BOUNDARY`.

pub mod block_decoded_state;
pub mod cdf;
pub mod coeff_loop;
pub mod coeff_state;
pub mod general_intra_block;
pub mod general_intra_residual;
mod input;
pub mod intra_joint_modes;
pub mod mi_size_state;
pub mod partition;
pub mod partition_allowed;
pub mod partition_size;
pub mod partition_traversal;
#[cfg(test)]
#[path = "tile_payload/test_support_tests.rs"]
mod test_support;
pub mod tile_frontier;

use core::fmt;
use std::sync::Arc;

pub use cdf::{TileCdfError, TileCdfPolicyInput, TileCdfWorkUnitBoundary, tile_cdf_save_policy};
use splot_core::headers::tile_group::{TileFramingDefect, TileGroupFraming};
use splot_core::segment::MAX_SEGMENTS;
use splot_core::span::{ByteOffset, ByteSpan};
use splot_core::symbol::CdfUpdateMode;
use splot_core::types::ObuType;

use crate::{DecodeLimitError, DecodeLimitName, DecodeLimitOp, DecodeLimits};

pub use block_decoded_state::{TileBlockDecodedState, TileBlockDecodedStateError};
#[cfg(test)]
pub use cdf::block_context::IntraJointMode;
pub use cdf::block_context::IntraYMode;
pub use cdf::block_context::SupportedChromaMode;
pub(crate) use cdf::block_context::{IntraYModeClass, MrlSelection, SupportedDirectionalLumaMode};
pub use cdf::block_read::BlockSymbolTraceReadError;
pub(crate) use cdf::block_read::{read_row, row_at};
pub(crate) use cdf::{COMPOUND_MODE_NON_JOINT_CDF_ROW_LEN, COMPOUND_MODE_SAME_REFS_CDF_ROW_LEN};
pub use cdf::{
    FrameCdfSubset, MvCdfSelector, PB_MV_PRECISION_CDF_ROW_LEN, TileCdfSelector, TileCdfSubset,
};
#[cfg(test)]
pub(crate) use coeff_loop::{
    CoeffLoopContextError, CoeffQuantPassError,
    ordinary_pass::{CoeffOrdinaryBranchError, CoeffOrdinaryPassError},
    quant_state::CoeffQuantStateWriteError,
    read_quant::CoeffReadQuantError,
};
pub(crate) use coeff_loop::{CoeffParseErrorClass, classify_coeff_parse_error};
pub use coeff_state::{CoeffContextReset, TileCoeffContextState, TileCoeffStateError};
#[cfg(test)]
pub(crate) use general_intra_block::GeneralIntraLumaBlockMode;
pub(crate) use general_intra_block::{
    CflMultiDirection, CflParams, GeneralIntraBlockModeError, GeneralIntraBlockModes,
    GeneralIntraChromaBlockMode, GeneralIntraChromaModeContext, GeneralIntraChromaToolConfig,
    decode_general_intra_block_modes_with_fsc_context, decode_general_intra_chroma_block_mode,
    read_lossless_luma_tx_size, read_lossless_tx_size,
};
pub use general_intra_residual::LumaTxPartition;
#[cfg(not(feature = "block-evidence"))]
pub(crate) use general_intra_residual::decode_general_intra_plane_coeffs;
#[cfg(feature = "block-evidence")]
pub(crate) use general_intra_residual::decode_general_intra_plane_coeffs_observed as decode_general_intra_plane_coeffs;
#[cfg(test)]
pub(crate) use general_intra_residual::reconstruct_general_intra_chroma_cctx_pair_with_predictions;
pub use general_intra_residual::{
    CoeffBlock, GeneralIntraResidualError, IntraIstSyntax, LumaCoeffBlock,
};
#[cfg(feature = "block-evidence")]
pub(crate) use general_intra_residual::{CoefficientCoding, evidence_dequant_params};
pub(crate) use general_intra_residual::{
    FrameQmScope, FrameQmSegmentScope, FrameQuantizerDeltasScope, FrameQuantizerSnapshot,
    FrameUserQmLevel, FrameUserQmLevels, FrameUserQmScope, LumaTransformPartitionContext,
    LumaTransformTypeContext, PlaneCoeffBlock, PositionedLumaCoeffBlock, ResidualScratch,
    TransformToolResidualPolicy, add_cctx_pair_residual_in_place_with,
    add_general_intra_coeff_block_residual_in_place_with, current_segment_lossless,
    is_cctx_geometry_allowed, luma_partition_record_fills_block,
    luma_transform_record_starts_in_frame, luma_transform_records_for_partition,
    read_intra_luma_tx_partition, read_luma_tx_partition_type,
    reconstruct_general_intra_coeff_block_rect_into_frame_with,
    reconstruct_general_intra_coeff_block_rect_with_prediction_into_with,
    reconstruct_inter_coeff_block_residual_rect_into_with, with_residual_scratch,
};
#[cfg(test)]
pub(crate) use general_intra_residual::{
    reconstruct_general_intra_coeff_block_rect_with_prediction_into, tx_size_from_dimensions,
};
#[cfg(test)]
pub(crate) use input::plan_derived_tile_payload_boundary;
pub(crate) use input::{
    FrameCandidateCdfFacts, FrameCandidateTileBoundaryError, FrameCandidateTileBoundaryInput,
    FrameCandidateTileFacts, FrameCandidateTileMalformed, FrameCandidateTileUnsupportedReason,
    TileFactsKind, TileGroupPositionFacts, plan_derived_tile_payload_boundary_with_scratch,
};
#[cfg(test)]
pub use intra_joint_modes::IntraNeighbours;
pub use intra_joint_modes::{
    FrameSegmentIdMap, LumaPalette, PALETTE_MAX_SIZE, TileSegmentIdState, TileSegmentIdStateError,
    neg_deinterleave,
};
#[cfg(test)]
pub use mi_size_state::{PartitionNeighbours, UvEdges};
#[cfg(test)]
pub use partition::PartitionDecisionError;
pub use partition::PartitionType;
#[doc(hidden)]
pub use partition_allowed::PartitionTreeType;
pub use partition_allowed::get_plane_residual_size;
pub use partition_size::BlockSize;
pub use partition_traversal::BRU_ACTIVE;
pub use partition_traversal::BRU_INACTIVE;
pub(crate) use partition_traversal::LeafDecoder;
pub use partition_traversal::LrUnitRestorationType;
pub use partition_traversal::TilePartitionCall;
pub use partition_traversal::TilePartitionTraversalUnsupported;
#[cfg(test)]
pub(crate) use partition_traversal::tests::make_work_unit as make_test_work_unit;
#[cfg(test)]
pub(crate) use partition_traversal::tests::make_work_unit_at as make_test_work_unit_at;
pub use partition_traversal::{
    ChromaRefGeometry, DecodeBlockFrontier, DecodeBlockPart, DecodedLeafPublication,
    GeneralIntraLeafMode, GeneralIntraPartitionTreeOutput, GeneralIntraTreeWalkError,
    LeafNeighbours, TileTraversalStorage, visit_bridge_partition_leaves,
};
pub use partition_traversal::{
    TilePartitionTraversalError, WienerNsLrSourceBlock, WienerNsLrUnitFilter,
};
#[cfg(test)]
pub(crate) use test_support::{
    encode_symbol_sequence, symbol_decoder, try_write_symbol, write_symbol,
};
pub use tile_frontier::{
    GeneralIntraMultiblockCursor, GeneralIntraMultiblockError, TilePartitionFrontierError,
    bridge_partition_frame_facts,
};

#[derive(Clone, Debug)]
pub(crate) struct TilePayloadBoundaryInput<'payload, 'facts> {
    payload: &'payload [u8],
    payload_base: ByteOffset,
    framing: &'facts TileGroupFraming,
    grid: TileGridFacts<'facts>,
    frame: TileFrameFacts,
    limits: DecodeLimits,
}

impl<'payload, 'facts> TilePayloadBoundaryInput<'payload, 'facts> {
    #[must_use]
    pub(crate) const fn new(
        payload: &'payload [u8],
        payload_base: ByteOffset,
        framing: &'facts TileGroupFraming,
        grid: TileGridFacts<'facts>,
        frame: TileFrameFacts,
        limits: DecodeLimits,
    ) -> Self {
        Self {
            payload,
            payload_base,
            framing,
            grid,
            frame,
            limits,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TileGridFacts<'a> {
    tile_cols: u32,
    tile_rows: u32,
    mi_col_starts: &'a [u32],
    mi_row_starts: &'a [u32],
}

impl<'a> TileGridFacts<'a> {
    #[must_use]
    pub(crate) const fn new(
        tile_cols: u32,
        tile_rows: u32,
        mi_col_starts: &'a [u32],
        mi_row_starts: &'a [u32],
    ) -> Self {
        Self {
            tile_cols,
            tile_rows,
            mi_col_starts,
            mi_row_starts,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TileFrameFacts {
    obu_type: ObuType,
    is_frame_intra: bool,
    is_last_tile_group: bool,
    coeff_frame_facts: TileCoeffFrameFacts,
    disable_cdf_update: bool,
    cdf_policy: TileCdfPolicyInput,
    initial_cdfs: Option<Arc<FrameCdfSubset>>,
}

impl TileFrameFacts {
    #[must_use]
    pub(crate) const fn new(
        obu_type: ObuType,
        is_frame_intra: bool,
        is_last_tile_group: bool,
        base_q_idx: u32,
        disable_cdf_update: bool,
    ) -> Self {
        Self {
            obu_type,
            is_frame_intra,
            is_last_tile_group,
            coeff_frame_facts: TileCoeffFrameFacts::default_for_base_q(base_q_idx),
            disable_cdf_update,
            cdf_policy: TileCdfPolicyInput::single_tile_default(),
            initial_cdfs: None,
        }
    }

    #[must_use]
    pub(crate) const fn with_coeff_frame_facts(
        mut self,
        coeff_frame_facts: TileCoeffFrameFacts,
    ) -> Self {
        self.coeff_frame_facts = coeff_frame_facts;
        self
    }

    #[must_use]
    pub(crate) const fn with_cdf_policy(mut self, cdf_policy: TileCdfPolicyInput) -> Self {
        self.cdf_policy = cdf_policy;
        self
    }

    #[must_use]
    pub(crate) fn with_initial_cdfs(mut self, initial_cdfs: Arc<FrameCdfSubset>) -> Self {
        self.initial_cdfs = Some(initial_cdfs);
        self
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TileCoeffFrameFacts {
    pub(crate) enable_fsc: bool,
    pub(crate) enable_intra_ist: bool,
    pub(crate) enable_inter_ist: bool,
    pub(crate) enable_chroma_dctonly: bool,
    pub(crate) enable_cctx: bool,
    pub(crate) reduced_tx_part_set: bool,
    pub(crate) reduced_tx_set: usize,
    pub(crate) lossless_array: [bool; MAX_SEGMENTS],
    pub(crate) allow_tcq: bool,
    pub(crate) allow_parity_hiding: bool,
    pub(crate) base_q_idx: u32,
}

impl TileCoeffFrameFacts {
    const fn default_for_base_q(base_q_idx: u32) -> Self {
        Self {
            enable_fsc: false,
            enable_intra_ist: false,
            enable_inter_ist: false,
            enable_chroma_dctonly: false,
            enable_cctx: false,
            reduced_tx_part_set: false,
            reduced_tx_set: 0,
            lossless_array: [false; MAX_SEGMENTS],
            allow_tcq: false,
            allow_parity_hiding: false,
            base_q_idx,
        }
    }

    #[must_use]
    pub(crate) const fn reduced_tx_part_set(self) -> bool {
        self.reduced_tx_part_set
    }

    #[must_use]
    pub(crate) fn lossless_for_segment(&self, segment_id: usize) -> Option<bool> {
        self.lossless_array.get(segment_id).copied()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DecodeTilePayloadPlan<'a> {
    payload: &'a [u8],
    extra_payloads: Vec<&'a [u8]>,
    work_units: Vec<DecodeTileWorkUnit>,
    reaches_last_tile_group: bool,
}

impl<'a> DecodeTilePayloadPlan<'a> {
    #[must_use]
    pub(crate) fn work_units(&self) -> &[DecodeTileWorkUnit] {
        &self.work_units
    }

    /// Records the § 5.19 `bru_tile_active` flags of tiles `tg_start..` in order.
    pub(crate) fn set_bru_tile_actives(&mut self, actives: &[bool]) {
        for (unit, active) in self.work_units.iter_mut().zip(actives) {
            unit.bru_tile_active = Some(*active);
        }
    }

    #[cfg(test)]
    pub(crate) fn work_units_mut(&mut self) -> &mut [DecodeTileWorkUnit] {
        &mut self.work_units
    }
    pub(crate) fn payloads_and_work_units_mut(
        &mut self,
    ) -> (&'a [u8], &[&'a [u8]], &mut [DecodeTileWorkUnit]) {
        (self.payload, &self.extra_payloads, &mut self.work_units)
    }

    /// Work unit `index` and its payload bytes.
    pub(crate) fn tile_mut(&mut self, index: usize) -> Option<(&'a [u8], &mut DecodeTileWorkUnit)> {
        let tile = self.work_units.get_mut(index)?;
        Some((tile.bytes(self.payload, &self.extra_payloads)?, tile))
    }

    #[cfg(test)]
    pub(crate) fn resolved_tile_bytes(&self, tile: &DecodeTileWorkUnit) -> Option<&'a [u8]> {
        tile.bytes(self.payload, &self.extra_payloads)
    }
    pub(crate) fn retire_into(mut self, scratch: &mut TilePayloadScratch) {
        retire_work_units(&mut self.work_units, scratch);
    }
    pub(crate) fn take_work_units(&mut self) -> Vec<DecodeTileWorkUnit> {
        core::mem::take(&mut self.work_units)
    }
    pub(crate) fn rebase_payload(
        &mut self,
        payload: &'a [u8],
        base: usize,
    ) -> Result<(), TilePayloadBoundaryError> {
        for tile in &mut self.work_units {
            tile.payload_range.start = tile.payload_range.start.checked_add(base).ok_or(
                DecodeLimitError::ArithmeticOverflow {
                    name: DecodeLimitName::MaxTilePayloadBytes,
                    op: DecodeLimitOp::Add,
                    left: tile.payload_range.start as u64,
                    right: base as u64,
                },
            )?;
            tile.payload_range.end = tile.payload_range.end.checked_add(base).ok_or(
                DecodeLimitError::ArithmeticOverflow {
                    name: DecodeLimitName::MaxTilePayloadBytes,
                    op: DecodeLimitOp::Add,
                    left: tile.payload_range.end as u64,
                    right: base as u64,
                },
            )?;
        }
        self.payload = payload;
        self.extra_payloads.clear();
        Ok(())
    }

    #[must_use]
    #[cfg(test)]
    pub(crate) const fn reaches_last_tile_group(&self) -> bool {
        self.reaches_last_tile_group
    }
    pub(crate) fn append_continuation(
        &mut self,
        mut continuation: DecodeTilePayloadPlan<'a>,
        retained: &mut Vec<DecodeTileWorkUnit>,
    ) -> Result<(), TilePayloadBoundaryError> {
        let expected = self
            .work_units
            .last()
            .and_then(|tile| tile.tile_num.checked_add(1));
        let actual = continuation.work_units.first().map(|tile| tile.tile_num);
        if self.reaches_last_tile_group || expected != actual {
            return Err(TilePayloadBoundaryError::Malformed(
                TilePayloadMalformed::NonContiguousTileGroups { expected, actual },
            ));
        }
        if core::ptr::eq(self.payload, continuation.payload)
            && continuation.extra_payloads.is_empty()
        {
            for tile in &mut continuation.work_units {
                tile.payload_index = 0;
            }
        } else {
            let payload_base = self.extra_payloads.len().saturating_add(1);
            self.extra_payloads.push(continuation.payload);
            self.extra_payloads.append(&mut continuation.extra_payloads);
            for tile in &mut continuation.work_units {
                tile.payload_index = tile.payload_index.saturating_add(payload_base);
            }
        }
        self.work_units.append(&mut continuation.work_units);
        self.reaches_last_tile_group = continuation.reaches_last_tile_group;
        core::mem::swap(retained, &mut continuation.work_units);
        Ok(())
    }
}

pub(crate) struct TilePayloadScratch {
    pub(crate) framing: TileGroupFraming,
    pub(crate) work_units: Vec<DecodeTileWorkUnit>,
    pub(crate) continuation_work_units: Vec<DecodeTileWorkUnit>,
    pub(crate) tile_cdfs: Vec<TileCdfSubset>,
}

impl Default for TilePayloadScratch {
    fn default() -> Self {
        Self {
            framing: TileGroupFraming::empty(),
            work_units: Vec::new(),
            continuation_work_units: Vec::new(),
            tile_cdfs: Vec::new(),
        }
    }
}

/// Keeps the work units' CDF storage and list for the next frame.
pub(crate) fn retire_work_units(
    work_units: &mut Vec<DecodeTileWorkUnit>,
    scratch: &mut TilePayloadScratch,
) {
    scratch.tile_cdfs.clear();
    for tile in work_units.drain(..) {
        scratch.tile_cdfs.push(tile.cdf.into_storage());
    }
    core::mem::swap(&mut scratch.work_units, work_units);
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DecodeTileWorkUnit {
    tile_num: u32,
    mi_row_range: core::ops::Range<u32>,
    mi_col_range: core::ops::Range<u32>,
    payload_range: core::ops::Range<usize>,
    payload_index: usize,
    tile_byte_span: ByteSpan,
    tile_size: u64,
    coeff_frame_facts: TileCoeffFrameFacts,
    cdf: TileCdfWorkUnitBoundary,
    /// § 5.19 `BruTileActives[ tileRow ][ tileCol ]` of a `use_bru == 1` frame; `None` when `use_bru == 0`.
    bru_tile_active: Option<bool>,
    #[cfg(feature = "block-evidence")]
    pub(crate) entropy_transform: Option<crate::block_evidence::BlockTransformId>,
}

impl DecodeTileWorkUnit {
    pub(crate) const fn bru_tile_active(&self) -> Option<bool> {
        self.bru_tile_active
    }

    #[cfg(test)]
    pub(crate) fn with_bru_tile_active(mut self, active: bool) -> Self {
        self.bru_tile_active = Some(active);
        self
    }
    pub(crate) const fn payload_index(&self) -> usize {
        self.payload_index
    }
    pub(crate) fn payload_range(&self) -> core::ops::Range<usize> {
        self.payload_range.clone()
    }

    fn bytes<'a>(&self, payload: &'a [u8], extra_payloads: &[&'a [u8]]) -> Option<&'a [u8]> {
        let source = match self.payload_index {
            0 => Some(payload),
            index => extra_payloads.get(index - 1).copied(),
        };
        source?.get(self.payload_range.clone())
    }
    #[must_use]
    pub(crate) const fn tile_num(&self) -> u32 {
        self.tile_num
    }

    #[must_use]
    pub(crate) fn mi_row_range(&self) -> core::ops::Range<u32> {
        self.mi_row_range.clone()
    }

    #[must_use]
    pub(crate) fn mi_col_range(&self) -> core::ops::Range<u32> {
        self.mi_col_range.clone()
    }

    #[must_use]
    pub(crate) const fn tile_byte_span(&self) -> ByteSpan {
        self.tile_byte_span
    }

    #[must_use]
    pub(crate) const fn tile_size(&self) -> u64 {
        self.tile_size
    }

    #[must_use]
    pub(crate) const fn coeff_frame_facts(&self) -> &TileCoeffFrameFacts {
        &self.coeff_frame_facts
    }

    #[must_use]
    pub const fn cdf(&self) -> &TileCdfWorkUnitBoundary {
        &self.cdf
    }
    pub(crate) fn cdf_mut(&mut self) -> &mut TileCdfWorkUnitBoundary {
        &mut self.cdf
    }
    pub(crate) fn frame_cdfs(&self) -> Arc<FrameCdfSubset> {
        self.cdf.frame_cdfs_shared()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TilePayloadUnsupportedReason {
    MissingTileFramingRecords,
    NonClosedLoopKey,
    NonIntraFrame,
}

crate::impl_reason_labels!(pub(crate) TilePayloadUnsupportedReason {
    MissingTileFramingRecords => "missing_tile_framing_records",
    NonClosedLoopKey => "non_closed_loop_key",
    NonIntraFrame => "non_intra_frame",
});

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TilePayloadUnsupported {
    reason: TilePayloadUnsupportedReason,
    byte_offset: ByteOffset,
    message: &'static str,
}

impl TilePayloadUnsupported {
    fn new(
        reason: TilePayloadUnsupportedReason,
        byte_offset: ByteOffset,
        message: &'static str,
    ) -> Self {
        Self {
            reason,
            byte_offset,
            message,
        }
    }

    #[must_use]
    #[cfg(test)]
    pub(crate) const fn reason(self) -> TilePayloadUnsupportedReason {
        self.reason
    }

    #[must_use]
    #[cfg(test)]
    pub(crate) const fn byte_offset(self) -> ByteOffset {
        self.byte_offset
    }

    #[must_use]
    #[cfg(test)]
    pub(crate) const fn message(self) -> &'static str {
        self.message
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TilePayloadMalformed {
    FramingDefect(TileFramingDefect),
    TileRangeOutOfBounds {
        tile_num: u32,
        tile_data_offset: u64,
        tile_size: u64,
        payload_len: u64,
    },
    InvalidTileGrid {
        tile_num: u32,
    },
    NonContiguousTileGroups {
        expected: Option<u32>,
        actual: Option<u32>,
    },
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum TilePayloadBoundaryError {
    #[error("tile payload boundary rejected by resource limit: {0}")]
    Limit(#[from] DecodeLimitError),
    #[error("malformed tile payload boundary: {0}")]
    Malformed(TilePayloadMalformed),
    #[error("unsupported tile payload boundary: {0}")]
    Unsupported(TilePayloadUnsupported),
    #[error("tile CDF boundary failed: {0}")]
    Cdf(#[from] TileCdfError),
    #[error("tile payload symbol initialization failed: {0}")]
    Symbol(#[from] splot_core::Error),
}

impl fmt::Display for TilePayloadMalformed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FramingDefect(defect) => {
                write!(f, "tile framing defect {}", defect.label())
            }
            Self::TileRangeOutOfBounds {
                tile_num,
                tile_data_offset,
                tile_size,
                payload_len,
            } => write!(
                f,
                "tile {tile_num} byte range [{tile_data_offset}, +{tile_size}) exceeds payload length {payload_len}"
            ),
            Self::InvalidTileGrid { tile_num } => {
                write!(f, "tile grid facts do not cover framed tile {tile_num}")
            }
            Self::NonContiguousTileGroups { expected, actual } => write!(
                f,
                "tile-group continuation starts at {actual:?}, expected {expected:?}"
            ),
        }
    }
}

impl fmt::Display for TilePayloadUnsupported {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} at byte {}: {}",
            self.reason.as_str(),
            self.byte_offset,
            self.message
        )
    }
}

#[cfg(any(test, feature = "fuzzing"))]
pub(crate) fn plan_tile_payload_boundary<'a>(
    input: &TilePayloadBoundaryInput<'a, '_>,
) -> Result<DecodeTilePayloadPlan<'a>, TilePayloadBoundaryError> {
    let mut scratch = TilePayloadScratch::default();
    plan_tile_payload_boundary_with_storage(input, &mut scratch.work_units, &mut scratch.tile_cdfs)
}

pub(crate) fn plan_tile_payload_boundary_with_storage<'a>(
    input: &TilePayloadBoundaryInput<'a, '_>,
    retained_work_units: &mut Vec<DecodeTileWorkUnit>,
    retained_tile_cdfs: &mut Vec<TileCdfSubset>,
) -> Result<DecodeTilePayloadPlan<'a>, TilePayloadBoundaryError> {
    input.limits.ensure_mul(
        DecodeLimitName::MaxTileCount,
        u64::from(input.grid.tile_cols),
        u64::from(input.grid.tile_rows),
    )?;
    for tile in &input.framing.tiles {
        input
            .limits
            .ensure(DecodeLimitName::MaxTilePayloadBytes, tile.tile_size)?;
    }
    if let Some(defect) = input.framing.defect {
        return Err(TilePayloadBoundaryError::Malformed(
            TilePayloadMalformed::FramingDefect(defect),
        ));
    }
    match (input.frame.obu_type, input.frame.is_frame_intra) {
        (
            ObuType::ClosedLoopKey
            | ObuType::OpenLoopKey
            | ObuType::LeadingTileGroup
            | ObuType::RegularTileGroup,
            true,
        )
        | (
            ObuType::LeadingTileGroup
            | ObuType::RegularTileGroup
            | ObuType::Switch
            | ObuType::RasFrame,
            false,
        ) => {}
        (ObuType::Switch | ObuType::RasFrame, true)
        | (ObuType::ClosedLoopKey | ObuType::OpenLoopKey, false) => {
            return Err(unsupported_boundary(
                TilePayloadUnsupportedReason::NonIntraFrame,
                input.payload_base,
                "the tile payload frame type does not match the OBU frame family.",
            ));
        }
        _ => {
            return Err(unsupported_boundary(
                TilePayloadUnsupportedReason::NonClosedLoopKey,
                input.payload_base,
                "the OBU type is not a supported intra or inter tile-group frame.",
            ));
        }
    }
    if input.framing.tiles.is_empty() {
        return Err(unsupported_boundary(
            TilePayloadUnsupportedReason::MissingTileFramingRecords,
            input.payload_base,
            "tile groups without tile framing records are outside the current tile payload boundary tier.",
        ));
    }
    let cdf_update_mode = if input.frame.disable_cdf_update {
        CdfUpdateMode::Disabled
    } else {
        CdfUpdateMode::Enabled
    };
    let frame_cdfs = match &input.frame.initial_cdfs {
        Some(cdfs) => Arc::clone(cdfs),
        None => Arc::new(FrameCdfSubset::default_for_base_q(
            input.frame.coeff_frame_facts.base_q_idx,
        )),
    };
    let cdf_policy = input
        .frame
        .cdf_policy
        .with_tile_grid(input.grid.tile_cols, input.grid.tile_rows);
    let mut work_units = core::mem::take(retained_work_units);
    work_units.clear();
    work_units
        .try_reserve(input.framing.tiles.len())
        .map_err(|_| DecodeLimitError::HostAllocationTooLarge {
            name: DecodeLimitName::MaxTileCount,
            actual: input.framing.tiles.len() as u64,
        })?;
    for tile in &input.framing.tiles {
        let (mi_row_range, mi_col_range) = grid_ranges(input.grid, tile.tile_num)?;
        let tile_bytes = tile_slice(
            input.payload,
            tile.tile_num,
            tile.tile_data_offset,
            tile.tile_size,
        )?;
        let absolute_tile_offset = checked_byte_offset(
            input.payload_base,
            tile.tile_data_offset,
            DecodeLimitName::MaxTilePayloadBytes,
        )?;
        let tile_byte_span = checked_byte_span(
            absolute_tile_offset,
            tile.tile_size,
            DecodeLimitName::MaxTilePayloadBytes,
        )?;
        let save_policy = tile_cdf_save_policy(cdf_policy, tile.tile_num)?;
        let cdf = TileCdfWorkUnitBoundary::with_storage(
            cdf_update_mode,
            save_policy,
            Arc::clone(&frame_cdfs),
            retained_tile_cdfs.pop(),
        );
        let payload_start = usize::try_from(tile.tile_data_offset).map_err(|_| {
            DecodeLimitError::HostAllocationTooLarge {
                name: DecodeLimitName::MaxTilePayloadBytes,
                actual: tile.tile_data_offset,
            }
        })?;
        let payload_end = payload_start.checked_add(tile_bytes.len()).ok_or(
            DecodeLimitError::ArithmeticOverflow {
                name: DecodeLimitName::MaxTilePayloadBytes,
                op: DecodeLimitOp::Add,
                left: payload_start as u64,
                right: tile_bytes.len() as u64,
            },
        )?;
        work_units.push(DecodeTileWorkUnit {
            tile_num: tile.tile_num,
            mi_row_range,
            mi_col_range,
            payload_range: payload_start..payload_end,
            payload_index: 0,
            tile_byte_span,
            tile_size: tile.tile_size,
            coeff_frame_facts: input.frame.coeff_frame_facts,
            cdf,
            bru_tile_active: None,
            #[cfg(feature = "block-evidence")]
            entropy_transform: None,
        });
    }
    Ok(DecodeTilePayloadPlan {
        payload: input.payload,
        extra_payloads: Vec::new(),
        work_units,
        reaches_last_tile_group: input.frame.is_last_tile_group,
    })
}

fn tile_slice(
    payload: &[u8],
    tile_num: u32,
    tile_data_offset: u64,
    tile_size: u64,
) -> Result<&[u8], TilePayloadBoundaryError> {
    let end =
        tile_data_offset
            .checked_add(tile_size)
            .ok_or(DecodeLimitError::ArithmeticOverflow {
                name: DecodeLimitName::MaxTilePayloadBytes,
                op: DecodeLimitOp::Add,
                left: tile_data_offset,
                right: tile_size,
            })?;
    if end > payload.len() as u64 {
        return Err(TilePayloadBoundaryError::Malformed(
            TilePayloadMalformed::TileRangeOutOfBounds {
                tile_num,
                tile_data_offset,
                tile_size,
                payload_len: payload.len() as u64,
            },
        ));
    }
    let start = tile_data_offset as usize;
    let end = end as usize;
    Ok(&payload[start..end])
}

fn grid_ranges(
    grid: TileGridFacts<'_>,
    tile_num: u32,
) -> Result<(core::ops::Range<u32>, core::ops::Range<u32>), TilePayloadBoundaryError> {
    if grid.tile_cols == 0 || grid.tile_rows == 0 {
        return Err(invalid_grid(tile_num));
    }
    let tile_count =
        grid.tile_cols
            .checked_mul(grid.tile_rows)
            .ok_or(DecodeLimitError::ArithmeticOverflow {
                name: DecodeLimitName::MaxTileCount,
                op: DecodeLimitOp::Mul,
                left: u64::from(grid.tile_cols),
                right: u64::from(grid.tile_rows),
            })?;
    if tile_num >= tile_count {
        return Err(invalid_grid(tile_num));
    }
    let row = (tile_num / grid.tile_cols) as usize;
    let col = (tile_num % grid.tile_cols) as usize;
    let Some((&mi_row_start, &mi_row_end)) = grid
        .mi_row_starts
        .get(row)
        .zip(grid.mi_row_starts.get(row + 1))
    else {
        return Err(invalid_grid(tile_num));
    };
    let Some((&mi_col_start, &mi_col_end)) = grid
        .mi_col_starts
        .get(col)
        .zip(grid.mi_col_starts.get(col + 1))
    else {
        return Err(invalid_grid(tile_num));
    };
    if mi_row_start >= mi_row_end || mi_col_start >= mi_col_end {
        return Err(invalid_grid(tile_num));
    }
    Ok((mi_row_start..mi_row_end, mi_col_start..mi_col_end))
}

fn invalid_grid(tile_num: u32) -> TilePayloadBoundaryError {
    TilePayloadBoundaryError::Malformed(TilePayloadMalformed::InvalidTileGrid { tile_num })
}

fn unsupported_boundary(
    reason: TilePayloadUnsupportedReason,
    byte_offset: ByteOffset,
    message: &'static str,
) -> TilePayloadBoundaryError {
    TilePayloadBoundaryError::Unsupported(TilePayloadUnsupported::new(reason, byte_offset, message))
}

fn checked_byte_offset(
    base: ByteOffset,
    delta: u64,
    name: DecodeLimitName,
) -> Result<ByteOffset, DecodeLimitError> {
    let offset = base
        .get()
        .checked_add(delta)
        .ok_or(DecodeLimitError::ArithmeticOverflow {
            name,
            op: DecodeLimitOp::Add,
            left: base.get(),
            right: delta,
        })?;
    Ok(ByteOffset::new(offset))
}

fn checked_byte_span(
    start: ByteOffset,
    len: u64,
    name: DecodeLimitName,
) -> Result<ByteSpan, DecodeLimitError> {
    checked_byte_offset(start, len, name)?;
    Ok(ByteSpan::new(start, len))
}

#[cfg(test)]
mod derived_tests;

#[cfg(test)]
mod tests;
