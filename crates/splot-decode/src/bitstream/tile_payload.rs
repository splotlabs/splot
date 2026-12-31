// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Crate-private AV2 tile-payload decode boundary planning.

macro_rules! boxed_error {
    ($vis:vis struct $name:ident($kind:ident) $(from [$($src:ty),* $(,)?])?;) => {
        #[derive(thiserror::Error)] #[error(transparent)] $vis struct $name(Box<$kind>);
        const _: () = assert!(core::mem::size_of::<$name>() <= core::mem::size_of::<usize>());
        debug_as_display! { $kind }
        impl $name { #[must_use] $vis fn kind(&self) -> &$kind { &self.0 } #[cfg(test)] #[must_use] $vis fn into_kind(self) -> $kind { *self.0 } }
        impl From<$kind> for $name { #[cold] #[inline(never)] fn from(k: $kind) -> Self { Self(Box::new(k)) } }
        $($(impl From<$src> for $name { #[cold] #[inline(never)] fn from(s: $src) -> Self { Self(Box::new($kind::from(s))) } })*)?
    };
}

macro_rules! error_enums {
    ($(
        $(#[$meta:meta])*
        $vis:vis enum $name:ident {
            $(
                $(#[$vmeta:meta])*
                $var:ident
                $( ( $( $(#[$tmeta:meta])* $tup:ty ),* $(,)? ) )?
                $( { $( $(#[$fmeta:meta])* $f:ident : $fty:ty ),* $(,)? } )?
            ),* $(,)?
        }
    )*) => {
        $(
            $(#[$meta])*
            $vis enum $name {
                $(
                    $(#[$vmeta])*
                    $var
                    $( ( $( $(#[$tmeta])* $tup ),* ) )?
                    $( { $( $(#[$fmeta])* $f: $fty ),* } )?,
                )*
            }
        )*
    };
}

macro_rules! crate_getters {
    () => {};
    ($(#[$m:meta])* $vis:vis const fn $n:ident($($a:tt)*) -> $t:ty => $b:expr; $($r:tt)*) => {
        #[inline] $(#[$m])* $vis const fn $n($($a)*) -> $t { $b }
        crate_getters! { $($r)* }
    };
    ($(#[$m:meta])* $vis:vis const fn $n:ident($($a:tt)*) -> $t:ty $b:block $($r:tt)*) => {
        #[inline] $(#[$m])* $vis const fn $n($($a)*) -> $t $b
        crate_getters! { $($r)* }
    };
    ($(#[$m:meta])* $vis:vis fn $n:ident $(<$($g:ident),+>)? ($($a:tt)*) -> $t:ty => $b:expr; $($r:tt)*) => {
        #[inline] $(#[$m])* $vis fn $n $(<$($g),+>)? ($($a)*) -> $t { $b }
        crate_getters! { $($r)* }
    };
    ($(#[$m:meta])* $vis:vis fn $n:ident $(<$($g:ident),+>)? ($($a:tt)*) -> $t:ty $b:block $($r:tt)*) => {
        #[inline] $(#[$m])* $vis fn $n $(<$($g),+>)? ($($a)*) -> $t $b
        crate_getters! { $($r)* }
    };
    ($(#[$m:meta])* $vis:vis fn $n:ident($($a:tt)*) => $b:expr; $($r:tt)*) => {
        #[inline] $(#[$m])* $vis fn $n($($a)*) { $b; }
        crate_getters! { $($r)* }
    };
    ($(#[$m:meta])* $vis:vis fn $n:ident($($a:tt)*) $b:block $($r:tt)*) => {
        #[inline] $(#[$m])* $vis fn $n($($a)*) $b
        crate_getters! { $($r)* }
    };
}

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
use std::ops::Range;
use std::sync::Arc;

use splot_core::headers::tile_group::{
    RecordedFrameHeaderBits, TileFramingDefect, TileGroupFraming,
};
use splot_core::segment::MAX_SEGMENTS;
use splot_core::span::{ByteOffset, ByteSpan};
use splot_core::symbol::CdfUpdateMode;
use splot_core::types::ObuType;

use super::byte_stream::SourceBytes;
use crate::{DecodeLimitError, DecodeLimitName, DecodeLimitOp, DecodeLimits};

pub use block_decoded_state::{TileBlockDecodedState, TileBlockDecodedStateError};
#[cfg(test)]
pub use cdf::block_context::IntraJointMode;
pub(crate) use cdf::block_context::IntraYModeClass;
#[cfg(test)]
pub(crate) use cdf::block_context::MrlSelection;
pub use cdf::block_context::{IntraYMode, SupportedChromaMode};
pub use cdf::block_read::BlockSymbolTraceReadError;
pub(crate) use cdf::block_read::{read_row, row_at};
pub(crate) use cdf::{COMPOUND_MODE_NON_JOINT_CDF_ROW_LEN, COMPOUND_MODE_SAME_REFS_CDF_ROW_LEN};
pub use cdf::{
    FrameCdfSubset, MvCdfSelector, PB_MV_PRECISION_CDF_ROW_LEN, TileCdfError, TileCdfPolicyInput,
    TileCdfSelector, TileCdfSubset, TileCdfWorkUnitBoundary, tile_cdf_save_policy,
};
pub(crate) use coeff_loop::{CoeffParseErrorClass, classify_coeff_parse_error};
pub use coeff_state::{
    CoeffContextReset, TileCoeffContextState, TileCoeffStateError, TileCoeffStateErrorKind,
};
#[cfg(test)]
pub(crate) use general_intra_block::GeneralIntraLumaBlockMode;
pub(crate) use general_intra_block::{
    CflMultiDirection, CflParams, GeneralIntraBlockModeError, GeneralIntraBlockModeErrorKind,
    GeneralIntraBlockModes, GeneralIntraChromaBlockMode, GeneralIntraChromaModeContext,
    GeneralIntraChromaToolConfig, decode_general_intra_block_modes_with_fsc_context,
    decode_general_intra_chroma_block_mode, read_lossless_luma_tx_size, read_lossless_tx_size,
};
#[cfg(feature = "block-evidence")]
pub(crate) use general_intra_residual::FrameQmSegmentScope;
#[cfg(not(feature = "block-evidence"))]
pub(crate) use general_intra_residual::decode_general_intra_plane_coeffs;
#[cfg(feature = "block-evidence")]
pub(crate) use general_intra_residual::decode_general_intra_plane_coeffs_observed as decode_general_intra_plane_coeffs;
pub(crate) use general_intra_residual::{
    BlockTarget, FrameQmScope, FrameQuantizerDeltasScope, FrameQuantizerSnapshot, FrameUserQmLevel,
    FrameUserQmLevels, FrameUserQmScope, LumaTransformPartitionContext, PlaneCoeffBlock,
    QuantizerContext, ResidualScratch, add_cctx_pair_residual_in_place_with,
    add_coeff_block_residual_with, coeff_block_site, is_cctx_geometry_allowed,
    read_intra_luma_tx_partition, read_luma_tx_partition_type, with_residual_scratch,
};
pub use general_intra_residual::{
    CoeffBlock, GeneralIntraResidualError, GeneralIntraResidualErrorKind, IntraIstSyntax,
    LumaCoeffBlock, LumaTransformTypeContext, LumaTxPartition, PositionedLumaCoeffBlock,
    TransformTool, luma_partition_record_fills_block, luma_transform_record_starts_in_frame,
    luma_transform_records_for_partition,
};
#[cfg(feature = "block-evidence")]
pub(crate) use general_intra_residual::{CoefficientCoding, evidence_dequant_params};
#[cfg(test)]
pub(crate) use general_intra_residual::{cctx_pair_residuals_with, tx_size_from_dimensions};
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
pub(crate) use partition_traversal::LeafDecoder;
pub(crate) use partition_traversal::symbol_decoder_for_work_unit;
#[cfg(test)]
pub(crate) use partition_traversal::tests::{
    make_work_unit as make_test_work_unit, make_work_unit_at as make_test_work_unit_at,
};
pub use partition_traversal::{
    BRU_ACTIVE, BRU_INACTIVE, ChromaRefGeometry, DecodeBlockFrontier, DecodeBlockPart,
    DecodedLeafPublication, GeneralIntraLeafMode, GeneralIntraPartitionTreeCursor,
    GeneralIntraTreeWalkError, LeafNeighbours, LrUnitRestorationType, TilePartitionCall,
    TilePartitionTraversalError, TilePartitionTraversalErrorKind,
    TilePartitionTraversalUnsupported, TileTraversalStorage, WienerNsLrSourceBlock,
    WienerNsLrUnitFilter, visit_bridge_partition_leaves,
};
#[cfg(test)]
pub(crate) use test_support::{
    encode_symbol_sequence, symbol_decoder, try_write_symbol, write_symbol,
};
pub use tile_frontier::{TilePartitionFrontierError, bridge_partition_frame_facts};

type Res<T> = Result<T, TilePayloadBoundaryError>;
use {TilePayloadBoundaryError as E, TilePayloadMalformed as M, TilePayloadUnsupportedReason as U};

pub_structs! {
    #[derive(Clone, Debug)]
    pub(crate) struct TilePayloadBoundaryInput<'payload, 'facts> {
        payload: &'payload [u8], payload_base: ByteOffset, framing: &'facts TileGroupFraming,
        grid: TileGridFacts<'facts>, frame: TileFrameFacts, limits: DecodeLimits,
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) struct TileGridFacts<'a> {
        tile_cols: u32, tile_rows: u32, mi_col_starts: &'a [u32], mi_row_starts: &'a [u32],
    }
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub(crate) struct TileFrameFacts {
        obu_type: ObuType, is_frame_intra: bool, is_last_tile_group: bool,
        coeff_frame_facts: TileCoeffFrameFacts, disable_cdf_update: bool,
        cdf_policy: TileCdfPolicyInput, initial_cdfs: Option<Arc<FrameCdfSubset>>,
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) struct TileCoeffFrameFacts {
        pub(crate) enable_fsc: bool, pub(crate) enable_intra_ist: bool, pub(crate) enable_inter_ist: bool,
        pub(crate) enable_chroma_dctonly: bool, pub(crate) enable_cctx: bool,
        pub(crate) reduced_tx_part_set: bool, pub(crate) reduced_tx_set: usize,
        pub(crate) lossless_array: [bool; MAX_SEGMENTS], pub(crate) allow_tcq: bool,
        pub(crate) allow_parity_hiding: bool, pub(crate) base_q_idx: u32,
    }
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub(crate) struct DecodeTilePayloadPlan<'a> {
        payload: SourceBytes<'a>, extra_payloads: Vec<SourceBytes<'a>>,
        work_units: Vec<DecodeTileWorkUnit>, reaches_last_tile_group: bool,
    }
    #[derive(Default)]
    pub(crate) struct TileCdfStorage {
        defaults: Option<(cdf::CoeffCdfQContext, Arc<FrameCdfSubset>)>,
        tiles: Vec<TileCdfSubset>,
    }
    pub(crate) struct TilePayloadScratch {
        pub(crate) header: RecordedFrameHeaderBits, pub(crate) framing: TileGroupFraming,
        pub(crate) work_units: Vec<DecodeTileWorkUnit>,
        pub(crate) continuation_work_units: Vec<DecodeTileWorkUnit>,
        pub(crate) tile_cdfs: TileCdfStorage,
    }
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub(crate) struct DecodeTileWorkUnit {
        tile_num: u32, mi_row_range: Range<u32>, mi_col_range: Range<u32>,
        payload_index: usize, tile_byte_span: ByteSpan, coeff_frame_facts: TileCoeffFrameFacts,
        cdf: TileCdfWorkUnitBoundary, bru_tile_active: Option<bool>,
        #[cfg(feature = "block-evidence")]
        pub(crate) entropy_transform: Option<crate::block_evidence::BlockTransformId>,
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) struct TilePayloadUnsupported {
        reason: TilePayloadUnsupportedReason, byte_offset: ByteOffset, message: &'static str,
    }
}

impl<'p, 'f> TilePayloadBoundaryInput<'p, 'f> {
    crate_getters! {
        #[must_use] pub(crate) const fn new(payload: &'p [u8], payload_base: ByteOffset, framing: &'f TileGroupFraming, grid: TileGridFacts<'f>, frame: TileFrameFacts, limits: DecodeLimits) -> Self =>
            Self { payload, payload_base, framing, grid, frame, limits };
    }
}

impl<'a> TileGridFacts<'a> {
    crate_getters! {
        #[must_use] pub(crate) const fn new(tile_cols: u32, tile_rows: u32, mi_col_starts: &'a [u32], mi_row_starts: &'a [u32]) -> Self =>
            Self { tile_cols, tile_rows, mi_col_starts, mi_row_starts };
    }
}

impl TileFrameFacts {
    crate_getters! {
        #[must_use] pub(crate) const fn new(obu_type: ObuType, is_frame_intra: bool, is_last_tile_group: bool, base_q_idx: u32, disable_cdf_update: bool) -> Self => Self {
            obu_type, is_frame_intra, is_last_tile_group,
            coeff_frame_facts: TileCoeffFrameFacts::default_for_base_q(base_q_idx),
            disable_cdf_update, cdf_policy: TileCdfPolicyInput::single_tile_default(), initial_cdfs: None,
        };
        #[must_use] pub(crate) fn with_coeff_frame_facts(self, coeff_frame_facts: TileCoeffFrameFacts) -> Self => Self { coeff_frame_facts, ..self };
        #[must_use] pub(crate) fn with_cdf_policy(self, cdf_policy: TileCdfPolicyInput) -> Self => Self { cdf_policy, ..self };
        #[must_use] pub(crate) fn with_initial_cdfs(self, cdfs: Arc<FrameCdfSubset>) -> Self => Self { initial_cdfs: Some(cdfs), ..self };
    }
}

impl TileCoeffFrameFacts {
    crate_getters! {
        const fn default_for_base_q(base_q_idx: u32) -> Self => Self {
            enable_fsc: false, enable_intra_ist: false, enable_inter_ist: false,
            enable_chroma_dctonly: false, enable_cctx: false, reduced_tx_part_set: false,
            reduced_tx_set: 0, lossless_array: [false; MAX_SEGMENTS],
            allow_tcq: false, allow_parity_hiding: false, base_q_idx,
        };
        #[must_use] pub(crate) const fn reduced_tx_part_set(self) -> bool => self.reduced_tx_part_set;
        #[must_use] pub(crate) fn lossless_for_segment(&self, seg: usize) -> Option<bool> => self.lossless_array.get(seg).copied();
    }
}

impl<'a> DecodeTilePayloadPlan<'a> {
    crate_getters! {
        #[must_use] pub(crate) fn work_units(&self) -> &[DecodeTileWorkUnit] => &self.work_units;
        pub(crate) fn work_units_mut(&mut self) -> &mut [DecodeTileWorkUnit] => &mut self.work_units;
        pub(crate) fn uses_only(&self, s: SourceBytes<'_>) -> bool => self.extra_payloads.is_empty() && self.payload.base() == s.base() && core::ptr::eq(self.payload.bytes(), s.bytes());
        pub(crate) fn tile_mut(&mut self, i: usize) -> Option<(&'a [u8], &mut DecodeTileWorkUnit)> {
            let t = self.work_units.get_mut(i)?;
            Some((t.bytes(self.payload, &self.extra_payloads)?, t))
        }
        #[cfg(any(test, feature = "fuzzing"))] pub(crate) fn resolved_tile_bytes(&self, t: &DecodeTileWorkUnit) -> Option<&'a [u8]> => t.bytes(self.payload, &self.extra_payloads);
        pub(crate) fn retire_into(mut self, scratch: &mut TilePayloadScratch) => retire_work_units(&mut self.work_units, scratch);
        pub(crate) fn take_work_units(&mut self) -> Vec<DecodeTileWorkUnit> => core::mem::take(&mut self.work_units);
        #[must_use] #[cfg(test)] pub(crate) const fn reaches_last_tile_group(&self) -> bool => self.reaches_last_tile_group;
    }

    pub(crate) fn set_bru_tile_actives(&mut self, actives: &[bool]) {
        for (unit, &active) in self.work_units.iter_mut().zip(actives) {
            unit.bru_tile_active = Some(active);
        }
    }

    pub(crate) fn append_continuation(
        &mut self,
        mut cont: DecodeTilePayloadPlan<'a>,
        retained: &mut Vec<DecodeTileWorkUnit>,
    ) -> Res<()> {
        let expected = self
            .work_units
            .last()
            .and_then(|t| t.tile_num.checked_add(1));
        let actual = cont.work_units.first().map(|t| t.tile_num);
        if self.reaches_last_tile_group || expected != actual {
            return Err(E::Malformed(M::NonContiguousTileGroups {
                expected,
                actual,
            }));
        }
        if !cont.uses_only(self.payload) {
            let base = self.extra_payloads.len().saturating_add(1);
            self.extra_payloads.push(cont.payload);
            self.extra_payloads.append(&mut cont.extra_payloads);
            for tile in &mut cont.work_units {
                tile.payload_index = tile.payload_index.saturating_add(base);
            }
        }
        self.work_units.append(&mut cont.work_units);
        self.reaches_last_tile_group = cont.reaches_last_tile_group;
        core::mem::swap(retained, &mut cont.work_units);
        Ok(())
    }
}

impl TileCdfStorage {
    fn defaults(
        defaults: &mut Option<(cdf::CoeffCdfQContext, Arc<FrameCdfSubset>)>,
        base_q: u32,
    ) -> &Arc<FrameCdfSubset> {
        let q = cdf::CoeffCdfQContext::from_base_q_idx(base_q);
        let (stored, frame) = defaults
            .get_or_insert_with(|| (q, Arc::new(FrameCdfSubset::default_for_base_q(base_q))));
        if *stored != q {
            if let Some(ex) = Arc::get_mut(frame) {
                ex.reset_to_defaults(base_q);
            } else {
                *frame = Arc::new(FrameCdfSubset::default_for_base_q(base_q));
            }
            *stored = q;
        }
        frame
    }
}

impl Default for TilePayloadScratch {
    fn default() -> Self {
        Self {
            header: RecordedFrameHeaderBits::from_parsed_prefix(Vec::new(), 0),
            framing: TileGroupFraming::empty(),
            work_units: Vec::new(),
            continuation_work_units: Vec::new(),
            tile_cdfs: TileCdfStorage::default(),
        }
    }
}

pub(crate) fn retire_work_units(
    work_units: &mut Vec<DecodeTileWorkUnit>,
    scratch: &mut TilePayloadScratch,
) {
    scratch.tile_cdfs.tiles.clear();
    scratch
        .tile_cdfs
        .tiles
        .extend(work_units.drain(..).map(|t| t.cdf.into_storage()));
    core::mem::swap(&mut scratch.work_units, work_units);
}

impl DecodeTileWorkUnit {
    pub_getters! { "Tile CDF boundary state." const fn cdf(&self) -> &TileCdfWorkUnitBoundary => &self.cdf; }
    crate_getters! {
        pub(crate) const fn bru_tile_active(&self) -> Option<bool> => self.bru_tile_active;
        #[cfg(test)] pub(crate) fn with_bru_tile_active(self, active: bool) -> Self => Self { bru_tile_active: Some(active), ..self };
        #[must_use] pub(crate) const fn tile_num(&self) -> u32 => self.tile_num;
        #[must_use] pub(crate) fn mi_row_range(&self) -> Range<u32> => self.mi_row_range.clone();
        #[must_use] pub(crate) fn mi_col_range(&self) -> Range<u32> => self.mi_col_range.clone();
        #[must_use] pub(crate) const fn tile_byte_span(&self) -> ByteSpan => self.tile_byte_span;
        #[must_use] pub(crate) const fn tile_size(&self) -> u64 => self.tile_byte_span.len;
        #[must_use] pub(crate) const fn coeff_frame_facts(&self) -> &TileCoeffFrameFacts => &self.coeff_frame_facts;
        pub(crate) fn cdf_mut(&mut self) -> &mut TileCdfWorkUnitBoundary => &mut self.cdf;
        pub(crate) fn frame_cdfs(&self) -> Arc<FrameCdfSubset> => self.cdf.frame_cdfs_shared();
    }
    fn bytes<'a>(&self, payload: SourceBytes<'a>, extra: &[SourceBytes<'a>]) -> Option<&'a [u8]> {
        let src = if self.payload_index == 0 {
            payload
        } else {
            *extra.get(self.payload_index - 1)?
        };
        src.get(
            self.tile_byte_span.start.get(),
            self.tile_byte_span.end().get(),
        )
    }
}

error_enums! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) enum TilePayloadUnsupportedReason {
        MissingTileFramingRecords, NonClosedLoopKey, NonIntraFrame,
    }
    #[derive(Clone, Copy, Eq, PartialEq, thiserror::Error)]
    pub(crate) enum TilePayloadMalformed {
        #[error("tile framing defect {}", .0.label())]
        FramingDefect(TileFramingDefect),
        #[error("tile {tile_num} byte range [{tile_data_offset}, +{tile_size}) exceeds payload length {payload_len}")]
        TileRangeOutOfBounds { tile_num: u32, tile_data_offset: u64, tile_size: u64, payload_len: u64 },
        #[error("tile grid facts do not cover framed tile {tile_num}")]
        InvalidTileGrid { tile_num: u32 },
        #[error("tile-group continuation starts at {actual:?}, expected {expected:?}")]
        NonContiguousTileGroups { expected: Option<u32>, actual: Option<u32> },
    }
    #[derive(thiserror::Error)]
    pub(crate) enum TilePayloadBoundaryError {
        #[error("tile payload boundary rejected by resource limit: {0}")] Limit(#[from] DecodeLimitError),
        #[error("malformed tile payload boundary: {0}")] Malformed(TilePayloadMalformed),
        #[error("unsupported tile payload boundary: {0}")] Unsupported(TilePayloadUnsupported),
        #[error("tile CDF boundary failed: {0}")] Cdf(#[from] TileCdfError),
        #[error("tile payload symbol initialization failed: {0}")] Symbol(#[from] splot_core::Error),
    }
}
debug_as_display! {
    TilePayloadMalformed, TilePayloadBoundaryError, cdf::TileCdfError, coeff_state::TileCoeffStateError,
    general_intra_block::GeneralIntraBlockModeError, general_intra_residual::GeneralIntraResidualError,
    partition_traversal::TilePartitionTraversalError, tile_frontier::TilePartitionFrontierError,
    partition_allowed::PartitionAllowedError, mi_size_state::TileMiSizeStateError,
    partition::PartitionDecisionError, partition_size::PartitionSizeError,
    block_decoded_state::TileBlockDecodedStateError, intra_joint_modes::TileSegmentIdStateError,
    intra_joint_modes::TileIntraFactsStateError, input::FrameCandidateTileBoundaryError,
    input::FrameCandidateTileMalformed, input::FrameCandidateTileUnsupportedReason,
    cdf::block_read::BlockSymbolTraceReadError, cdf::block_context::IntraModeStateError,
    cdf::partition_read::PartitionEntrySymbolReadError
}

crate::impl_reason_labels!(pub(crate) TilePayloadUnsupportedReason {
    MissingTileFramingRecords => "missing_tile_framing_records",
    NonClosedLoopKey => "non_closed_loop_key",
    NonIntraFrame => "non_intra_frame",
});

impl TilePayloadUnsupported {
    crate_getters! {
        #[must_use] #[cfg(test)] pub(crate) const fn reason(self) -> U => self.reason;
        #[must_use] #[cfg(test)] pub(crate) const fn byte_offset(self) -> ByteOffset => self.byte_offset;
        #[must_use] #[cfg(test)] pub(crate) const fn message(self) -> &'static str => self.message;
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
) -> Res<DecodeTilePayloadPlan<'a>> {
    let mut s = TilePayloadScratch::default();
    plan_tile_payload_boundary_with_storage(input, &mut s.work_units, &mut s.tile_cdfs)
}

pub(crate) fn plan_tile_payload_boundary_with_storage<'a>(
    input: &TilePayloadBoundaryInput<'a, '_>,
    retained_units: &mut Vec<DecodeTileWorkUnit>,
    retained_cdfs: &mut TileCdfStorage,
) -> Res<DecodeTilePayloadPlan<'a>> {
    let unsup = |reason, message| {
        E::Unsupported(TilePayloadUnsupported {
            reason,
            byte_offset: input.payload_base,
            message,
        })
    };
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
        return Err(E::Malformed(M::FramingDefect(defect)));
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
            return Err(unsup(
                U::NonIntraFrame,
                "the tile payload frame type does not match the OBU frame family.",
            ));
        }
        _ => {
            return Err(unsup(
                U::NonClosedLoopKey,
                "the OBU type is not a supported intra or inter tile-group frame.",
            ));
        }
    }
    if input.framing.tiles.is_empty() {
        return Err(unsup(
            U::MissingTileFramingRecords,
            "tile groups without tile framing records are outside the current tile payload boundary tier.",
        ));
    }
    let cdf_mode = if input.frame.disable_cdf_update {
        CdfUpdateMode::Disabled
    } else {
        CdfUpdateMode::Enabled
    };
    let frame_cdfs = input.frame.initial_cdfs.as_ref().unwrap_or_else(|| {
        TileCdfStorage::defaults(
            &mut retained_cdfs.defaults,
            input.frame.coeff_frame_facts.base_q_idx,
        )
    });
    let cdf_policy = input
        .frame
        .cdf_policy
        .with_tile_grid(input.grid.tile_cols, input.grid.tile_rows);
    let mut work_units = core::mem::take(retained_units);
    work_units.clear();
    work_units
        .try_reserve(input.framing.tiles.len())
        .map_err(|_| DecodeLimitError::HostAllocationTooLarge {
            name: DecodeLimitName::MaxTileCount,
            actual: input.framing.tiles.len() as u64,
        })?;
    for tile in &input.framing.tiles {
        let (mi_row_range, mi_col_range) = grid_ranges(input.grid, tile.tile_num)?;
        check_tile_range(
            input.payload,
            tile.tile_num,
            tile.tile_data_offset,
            tile.tile_size,
        )?;
        let abs = checked_byte_offset(
            input.payload_base,
            tile.tile_data_offset,
            DecodeLimitName::MaxTilePayloadBytes,
        )?;
        let tile_byte_span =
            checked_byte_span(abs, tile.tile_size, DecodeLimitName::MaxTilePayloadBytes)?;
        let save_policy = tile_cdf_save_policy(cdf_policy, tile.tile_num)?;
        let cdf = TileCdfWorkUnitBoundary::with_storage(
            cdf_mode,
            save_policy,
            Arc::clone(frame_cdfs),
            retained_cdfs.tiles.pop(),
        );
        work_units.push(DecodeTileWorkUnit {
            tile_num: tile.tile_num,
            mi_row_range,
            mi_col_range,
            payload_index: 0,
            tile_byte_span,
            coeff_frame_facts: input.frame.coeff_frame_facts,
            cdf,
            bru_tile_active: None,
            #[cfg(feature = "block-evidence")]
            entropy_transform: None,
        });
    }
    Ok(DecodeTilePayloadPlan {
        payload: SourceBytes::new(input.payload, input.payload_base.get()),
        extra_payloads: Vec::new(),
        work_units,
        reaches_last_tile_group: input.frame.is_last_tile_group,
    })
}

fn check_tile_range(
    payload: &[u8],
    tile_num: u32,
    tile_data_offset: u64,
    tile_size: u64,
) -> Res<()> {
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
        return Err(E::Malformed(M::TileRangeOutOfBounds {
            tile_num,
            tile_data_offset,
            tile_size,
            payload_len: payload.len() as u64,
        }));
    }
    Ok(())
}

fn grid_ranges(grid: TileGridFacts<'_>, tile_num: u32) -> Res<(Range<u32>, Range<u32>)> {
    let invalid = || E::Malformed(M::InvalidTileGrid { tile_num });
    if grid.tile_cols == 0 || grid.tile_rows == 0 {
        return Err(invalid());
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
        return Err(invalid());
    }
    let (row, col) = (
        (tile_num / grid.tile_cols) as usize,
        (tile_num % grid.tile_cols) as usize,
    );
    let (&r0, &r1) = grid
        .mi_row_starts
        .get(row)
        .zip(grid.mi_row_starts.get(row + 1))
        .ok_or_else(invalid)?;
    let (&c0, &c1) = grid
        .mi_col_starts
        .get(col)
        .zip(grid.mi_col_starts.get(col + 1))
        .ok_or_else(invalid)?;
    if r0 >= r1 || c0 >= c1 {
        return Err(invalid());
    }
    Ok((r0..r1, c0..c1))
}

crate_getters! {
    fn checked_byte_offset(base: ByteOffset, delta: u64, name: DecodeLimitName) -> Result<ByteOffset, DecodeLimitError> =>
        base.get().checked_add(delta).map(ByteOffset::new).ok_or(DecodeLimitError::ArithmeticOverflow { name, op: DecodeLimitOp::Add, left: base.get(), right: delta });
    fn checked_byte_span(start: ByteOffset, len: u64, name: DecodeLimitName) -> Result<ByteSpan, DecodeLimitError> { checked_byte_offset(start, len, name)?; Ok(ByteSpan::new(start, len)) }
}

#[cfg(test)]
mod derived_tests;
#[cfg(test)]
mod tests;
