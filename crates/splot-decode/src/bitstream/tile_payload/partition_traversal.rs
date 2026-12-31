// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 5.20.3.1 partition traversal.

use splot_core::symbol::{CdfValidationMode, SymbolDecoder, SymbolDecoderConfig};

use super::DecodeTileWorkUnit;
use super::cdf::block_context::{IntraJointMode, IntraYMode, MrlSelection};
use super::cdf::context::{PartitionContextInput, SquareSplitContextInput};
use super::cdf::{self, TileCdfError};
use super::intra_joint_modes::{
    CollocatedLuma, IntraFacts, LumaPalette, TileIntraFactsState, TileIntraFactsStateError,
};
use super::mi_size_state::{TileMiSizeState, TileMiSizeStateError};
use super::partition::{self, PartitionDecisionError, PartitionType};
use super::partition_allowed::{
    PartitionAllowedError, PartitionAllowedInput, PartitionDecisionMemo, PartitionFeatureFlags,
    PartitionTreeType, derive_memo_facts,
};
use super::partition_size::{
    BlockSize, PartitionSizeError, h_partition_midsize, partition_subsize,
};
use crate::{DecodeLimitError, DecodeLimitName, DecodeLimits};

mod lr_records;
mod lr_syntax;
pub mod partition_children;
mod state_publication;
mod tree_walk;

pub use lr_records::{LrUnitRestorationType, WienerNsLrSourceBlock, WienerNsLrUnitFilter};
#[cfg(test)]
use lr_syntax::{WienerNsUnitFilterState, read_wiener_ns_unit_filter};
pub use lr_syntax::{pc_wiener_unit_source_blocks, superblock_lr_units};
pub(crate) use partition_children::child_calls_into;
pub use partition_children::{ChildCallSink, child_calls};
pub use state_publication::{DecodedLeafPublication, publish_intra_leaf_state};
pub(crate) use tree_walk::LeafDecoder;
use tree_walk::extended_sdp_allowed_for_child;
pub use tree_walk::{
    BRU_ACTIVE, BRU_INACTIVE, GeneralIntraPartitionTreeCursor, GeneralIntraTreeWalkError,
    INTRA_REGION, LeafNeighbours, MIXED_REGION, SdpPartitionState, TileTraversalStorage,
    decode_block_frontier, decode_block_part, extended_sdp_chroma_call, intra_region_context,
    is_intra_sdp_shared_root, partition_allowed_input, partition_context_error,
    partition_context_inputs, should_read_extended_sdp_region_type, updated_chroma_offset,
    valid_subsize, visit_bridge_partition_leaves,
};
#[cfg(test)]
use tree_walk::{
    partition_cdf_plane, read_extended_sdp_region_type, read_frontier_partition_decision,
};

pub(crate) const BLOCK_8X32: usize = 21;
pub(crate) const BLOCK_32X8: usize = 22;
const BLOCK_64X64: usize = 12;
const BLOCK_128X128: usize = 15;
const MAX_MI_DIMENSION: usize = 1 << 14;
/// § 5.20.4 seeds `decode_partition`'s propagated `hasChroma` with 1.
pub const ROOT_HAS_CHROMA: bool = true;

const CALL_CHROMA_OFFSET: u8 = 1;
const CALL_HAS_CHROMA: u8 = 1 << 1;
const CALL_INTRA_REGION: u8 = 1 << 2;
const CALL_HAS_PARENT: u8 = 1 << 3;
const CALL_CFL_ALLOWED_IN_SDP: u8 = 1 << 4;
const CALL_EXTENDED_SDP_ALLOWED: u8 = 1 << 5;
const CALL_EXTENDED_SDP_CHROMA_BLOCK: u8 = 1 << 6;
const CALL_PARENT_64X64: u8 = 1 << 7;

type Res<T> = Result<T, TilePartitionTraversalError>;
use TilePartitionTraversalErrorKind as E;

boxed_error!(pub struct TilePartitionTraversalError(TilePartitionTraversalErrorKind) from [std::collections::TryReserveError, DecodeLimitError, super::block_decoded_state::TileBlockDecodedStateError, TileIntraFactsStateError, TileMiSizeStateError, PartitionSizeError, PartitionAllowedError, PartitionDecisionError, splot_core::Error, TileCdfError, core::num::TryFromIntError];);
impl TilePartitionTraversalError {
    crate_getters! { pub(crate) fn into_inner(self) -> TilePartitionTraversalErrorKind => *self.0; }
}
error_enums! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) enum TilePartitionLoopRestorationState {
        NoSyntax, Frame(TilePartitionLoopRestorationFrameState), UnsupportedReadLrSyntax,
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum TilePartitionLoopRestorationPlaneTool { None, WienerNs, PcWiener, Switchable }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum DecodeBlockPart { Shared, LumaPart, ChromaPart { y_mode: IntraYMode, angle_delta_y: i8 } }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum TilePartitionTraversalUnsupported { ReadLoopRestoration }
    #[derive(thiserror::Error)]
    pub enum TilePartitionTraversalErrorKind {
        #[error("partition traversal allocation failed: {0}")] Allocation(#[from] std::collections::TryReserveError),
        #[error("partition traversal rejected by resource limit: {0}")] Limit(#[from] DecodeLimitError),
        #[error("partition traversal block-decoded state failed: {0}")] BlockDecoded(#[from] super::block_decoded_state::TileBlockDecodedStateError),
        #[error("partition traversal intra mode facts state failed: {0}")] IntraFactsState(#[from] TileIntraFactsStateError),
        #[error("partition traversal MI-size state failed: {0}")] MiSizeState(#[from] TileMiSizeStateError),
        #[error("partition traversal size lookup failed: {0}")] Size(#[from] PartitionSizeError),
        #[error("partition traversal allowed-set derivation failed: {0}")] Allowed(#[from] PartitionAllowedError),
        #[error("partition traversal decision failed: {0}")] Decision(#[from] PartitionDecisionError),
        #[error("partition traversal symbol initialization failed: {0}")] Symbol(#[from] splot_core::Error),
        #[error("loop-restoration syntax symbol read failed: {0}")] LoopRestorationSymbol(#[source] splot_core::Error),
        #[error("partition traversal CDF context failed: {0}")] Cdf(#[from] TileCdfError),
        #[error("partition traversal unsupported path: {0:?}")] Unsupported(TilePartitionTraversalUnsupported),
        #[error("{coordinate} coordinate underflow: {base} - {offset}")] CoordinateUnderflow { coordinate: &'static str, base: usize, offset: usize },
        #[error("{coordinate} coordinate overflow: {base} + {offset}")] CoordinateOverflow { coordinate: &'static str, base: usize, offset: usize },
        #[error("{coordinate} coordinate offset overflow: {left} * {right}")] CoordinateOffsetOverflow { coordinate: &'static str, left: usize, right: usize },
        #[error("The loop restoration coordinate or filter index is out of range.")] LoopRestorationRange(#[from] core::num::TryFromIntError),
        #[error("loop restoration plane {plane} has invalid unit size {unit_size}")] InvalidLoopRestorationUnitSize { plane: usize, unit_size: usize },
        #[error("partition traversal selected invalid child size for {partition:?} at bSize {b_size}")] InvalidPartitionSubsize { partition: PartitionType, b_size: usize },
        #[error("partition traversal decoded invalid extended SDP region type {value}")] InvalidRegionType { value: u8 },
        #[error("partition traversal produced more than four child calls")] TooManyChildCalls,
        #[error("partition traversal missing intra luma mode state at ({r}, {c})")] MissingIntraLumaModeState { r: usize, c: usize },
        #[error("partition traversal missing collocated SDP luma mode state at ({r}, {c})")] MissingSdpLumaModeState { r: usize, c: usize },
    }
}

pub_structs! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) struct TilePartitionLoopRestorationFrameState {
        plane_tool: [TilePartitionLoopRestorationPlaneTool; 3],
        frame_filters_on: [bool; 3], unit_size: [usize; 3],
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct TilePartitionFrameFacts {
        mi_rows: usize, mi_cols: usize, sb_size: BlockSize, num_planes: usize,
        pub(crate) subsampling_x: bool, pub(crate) subsampling_y: bool,
        frame_is_intra: bool, enable_sdp: bool, enable_extended_sdp: bool,
        disable_loopfilters_across_tiles: bool,
        loop_restoration: TilePartitionLoopRestorationState,
        features: PartitionFeatureFlags, max_pb_aspect_ratio: usize,
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[repr(C, align(8))]
    pub struct ChromaRefGeometry { row: u16, col: u16, size: BlockSize }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[repr(C, align(8))]
    pub struct TilePartitionCall {
        r: u16, c: u16, pub b_size: BlockSize, tree_type: PartitionTreeType, flags: u8,
    }
    #[expect(clippy::struct_field_names, reason = "the prefix names the unit")]
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct TilePartitionBounds {
        mi_row_start: usize, mi_row_end: usize, mi_col_start: usize, mi_col_end: usize,
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct DecodeBlockFrontier {
        pub r: usize, pub c: usize, pub b_size: BlockSize, pub has_chroma: bool,
        pub(crate) chroma_offset: bool, chroma_ref: ChromaRefGeometry,
        part: DecodeBlockPart, intra_region: bool, cfl_allowed_in_sdp: bool, bru_active: bool,
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct GeneralIntraLeafMode {
        luma: Option<IntraFacts>, palette_y: Option<LumaPalette>, uv: u8, intrabc: bool,
    }
}

impl TilePartitionLoopRestorationFrameState {
    crate_getters! {
        #[must_use] pub(crate) const fn new(plane_tool: [TilePartitionLoopRestorationPlaneTool; 3], frame_filters_on: [bool; 3], unit_size: [usize; 3]) -> Self =>
            Self { plane_tool, frame_filters_on, unit_size };
    }
}

impl TilePartitionFrameFacts {
    crate_getters! {
        pub(crate) fn new(
            mi_rows: usize, mi_cols: usize, sb_size: usize, num_planes: usize,
            subsampling_x: bool, subsampling_y: bool, frame_is_intra: bool, enable_sdp: bool,
            enable_extended_sdp: bool, disable_loopfilters_across_tiles: bool,
            loop_restoration: TilePartitionLoopRestorationState, features: PartitionFeatureFlags, max_pb_aspect_ratio: usize,
        ) -> Res<Self> {
            if mi_rows.max(mi_cols) > MAX_MI_DIMENSION {
                return Err(E::CoordinateOverflow { coordinate: "MiRows/MiCols", base: mi_rows.max(mi_cols), offset: 0 }.into());
            }
            Ok(Self {
                mi_rows, mi_cols, sb_size: BlockSize::new(sb_size)?, num_planes, subsampling_x, subsampling_y,
                frame_is_intra, enable_sdp, enable_extended_sdp, disable_loopfilters_across_tiles,
                loop_restoration, features, max_pb_aspect_ratio,
            })
        }
    }
    pub_getters! {
        "Collocated luma state for separate partition trees."
        fn intra_facts(&self, rows: core::ops::Range<usize>, cols: core::ops::Range<usize>, cells: Vec<CollocatedLuma>) -> Result<TileIntraFactsState, TileIntraFactsStateError> => {
            let enabled = if self.frame_is_intra { self.enable_sdp } else { self.enable_extended_sdp };
            if enabled || rows.is_empty() || cols.is_empty() { TileIntraFactsState::new_for_tile(rows, cols, self.sb_size.num_4x4_wide().max(1), cells) }
            else { Ok(TileIntraFactsState::disabled(cells)) }
        };
        "Superblock size." #[must_use] const fn sb_size(&self) -> BlockSize => self.sb_size;
        "Frame height in 4x4 units." #[must_use] const fn mi_rows(&self) -> usize => self.mi_rows;
        "Frame width in 4x4 units." #[must_use] const fn mi_cols(&self) -> usize => self.mi_cols;
    }
}

impl ChromaRefGeometry {
    crate_getters! { pub(crate) const fn new(row: usize, col: usize, size: BlockSize) -> Self => Self { row: row as u16, col: col as u16, size }; }
    pub_getters! {
        "Chroma reference row." const fn row(self) -> usize => self.row as usize;
        "Chroma reference col." const fn col(self) -> usize => self.col as usize;
        "Chroma reference block size." const fn size(self) -> BlockSize => self.size;
    }
}

impl TilePartitionCall {
    pub_getters! {
        "Row in 4x4 units." const fn r(self) -> usize => self.r as usize;
        "Col in 4x4 units." const fn c(self) -> usize => self.c as usize;
        "Partition tree type." const fn tree_type(self) -> PartitionTreeType => self.tree_type;
        "Own chroma reference." const fn own_chroma_ref(self) -> ChromaRefGeometry => ChromaRefGeometry { row: self.r, col: self.c, size: self.b_size };
        "Effective chroma reference." const fn chroma_ref(self, inherited: ChromaRefGeometry) -> ChromaRefGeometry => if !self.chroma_offset() && self.has_chroma() { self.own_chroma_ref() } else { inherited };
        "Sets tree type." #[must_use] const fn with_tree_type(self, tree_type: PartitionTreeType) -> Self => Self { tree_type, ..self };
        "Sets CfL-in-SDP flag." #[must_use] const fn with_cfl_allowed_in_sdp(self, v: bool) -> Self => self.with_flag(CALL_CFL_ALLOWED_IN_SDP, v);
        "Sets intra-region flag." #[must_use] const fn with_intra_region(self, v: bool) -> Self => self.with_flag(CALL_INTRA_REGION, v);
    }
    crate_getters! {
        pub const fn root(r: usize, c: usize, b_size: BlockSize, has_chroma: bool) -> Self => Self {
            r: r as u16, c: c as u16, b_size, tree_type: PartitionTreeType::Shared,
            flags: call_flag(has_chroma, CALL_HAS_CHROMA) | CALL_CFL_ALLOWED_IN_SDP | CALL_EXTENDED_SDP_ALLOWED,
        };
        pub(crate) const fn child(r: usize, c: usize, b_size: BlockSize, parent_size: Option<BlockSize>, chroma_offset: bool, has_chroma: bool, tree_type: PartitionTreeType, ext_sdp: bool, intra_region: bool) -> Self {
            let parent = match parent_size { Some(p) => CALL_HAS_PARENT | call_flag(p.index() == BLOCK_64X64, CALL_PARENT_64X64), None => 0 };
            Self {
                r: r as u16, c: c as u16, b_size, tree_type,
                flags: parent | call_flag(chroma_offset, CALL_CHROMA_OFFSET) | call_flag(has_chroma, CALL_HAS_CHROMA)
                    | CALL_CFL_ALLOWED_IN_SDP | call_flag(ext_sdp, CALL_EXTENDED_SDP_ALLOWED) | call_flag(intra_region, CALL_INTRA_REGION),
            }
        }
        const fn flag(self, flag: u8) -> bool => self.flags & flag != 0;
        const fn with_flag(self, flag: u8, v: bool) -> Self => Self { flags: self.flags & !flag | call_flag(v, flag), ..self };
        pub(crate) const fn chroma_offset(self) -> bool => self.flag(CALL_CHROMA_OFFSET);
        pub(crate) const fn has_chroma(self) -> bool => self.flag(CALL_HAS_CHROMA);
        const fn extended_sdp_allowed(self) -> bool => self.flag(CALL_EXTENDED_SDP_ALLOWED);
        const fn intra_region(self) -> bool => self.flag(CALL_INTRA_REGION);
        const fn is_extended_sdp_chroma_block(self) -> bool => self.flag(CALL_EXTENDED_SDP_CHROMA_BLOCK);
        pub(crate) const fn cfl_allowed_in_sdp(self) -> bool => self.flag(CALL_CFL_ALLOWED_IN_SDP);
        const fn at_child(self, r: usize, c: usize, b_size: BlockSize, chroma_offset: bool, has_chroma: bool) -> Self => Self {
            r: r as u16, c: c as u16, b_size,
            flags: self.flags & !(CALL_CHROMA_OFFSET | CALL_HAS_CHROMA)
                | call_flag(chroma_offset, CALL_CHROMA_OFFSET)
                | call_flag(has_chroma, CALL_HAS_CHROMA),
            ..self
        };
    }
}

impl TilePartitionBounds {
    pub_getters! {
        "Creates tile partition bounds."
        const fn new(rows: core::ops::Range<usize>, cols: core::ops::Range<usize>) -> Self =>
            Self { mi_row_start: rows.start, mi_row_end: rows.end, mi_col_start: cols.start, mi_col_end: cols.end };
    }
    crate_getters! {
        fn from_work_unit(wu: &DecodeTileWorkUnit) -> Self {
            let (rr, cr) = (wu.mi_row_range(), wu.mi_col_range());
            Self::new(rr.start as usize..rr.end as usize, cr.start as usize..cr.end as usize)
        }
        const fn avail_u(self, call: TilePartitionCall) -> bool => call.r() > self.mi_row_start;
        const fn avail_l(self, call: TilePartitionCall) -> bool => call.c() > self.mi_col_start;
    }
}

impl DecodeBlockFrontier {
    crate_getters! {
        pub(crate) const fn with_bru_active(self, bru_active: bool) -> Self => Self { bru_active, ..self };
        pub(crate) const fn bru_active(&self) -> bool => self.bru_active;
        pub(super) const fn tree_type(&self) -> PartitionTreeType => match self.part {
            DecodeBlockPart::Shared => PartitionTreeType::Shared,
            DecodeBlockPart::LumaPart => PartitionTreeType::LumaPart,
            DecodeBlockPart::ChromaPart { .. } => PartitionTreeType::ChromaPart,
        };
        #[cfg(test)] pub(crate) const fn shared_leaf(r: usize, c: usize, b_size: BlockSize) -> Self => Self {
            r, c, b_size, has_chroma: true, chroma_offset: false,
            chroma_ref: ChromaRefGeometry::new(r, c, b_size), part: DecodeBlockPart::Shared,
            intra_region: false, cfl_allowed_in_sdp: true, bru_active: true,
        };
    }
    pub_getters! {
        "Whether luma-only SDP part." const fn is_luma_part(&self) -> bool => matches!(self.part, DecodeBlockPart::LumaPart);
        "Whether chroma-only SDP part." const fn is_chroma_part(&self) -> bool => matches!(self.part, DecodeBlockPart::ChromaPart { .. });
        "Whether mixed region." const fn is_mixed_region(&self) -> bool => !self.intra_region;
        "Whether shared mixed chroma ref forces inter." const fn shared_mixed_chroma_ref_forces_inter(&self) -> bool => !self.is_luma_part() && !self.is_chroma_part() && self.is_mixed_region() && self.b_size.index() != self.chroma_ref.size.index();
        "Block part." const fn part(&self) -> DecodeBlockPart => self.part;
        "Whether CfL allowed in SDP." const fn cfl_allowed_in_sdp(&self) -> bool => self.cfl_allowed_in_sdp;
        "Chroma reference geometry." const fn chroma_ref_geometry(&self) -> ChromaRefGeometry => self.chroma_ref;
    }
}

impl GeneralIntraLeafMode {
    pub_getters! {
        "Builds an intra luma leaf mode." #[must_use]
        fn luma(jm: IntraJointMode, ym: IntraYMode, ad: i8, fsc: u8, mrl: MrlSelection) -> Self =>
            Self { luma: Some(IntraFacts::luma(jm, ym, ad, fsc, mrl)), palette_y: None, uv: 0, intrabc: false };
        "Leaf mode with no intra luma facts." #[must_use]
        const fn no_luma_mode() -> Self => Self { luma: None, palette_y: None, uv: 0, intrabc: false };
        "Marks leaf as IntraBC." #[must_use] const fn mark_intrabc(self) -> Self => Self { intrabc: true, ..self };
        "Attaches luma palette." #[must_use] const fn with_palette_y(self, palette_y: Option<LumaPalette>) -> Self => Self { palette_y, ..self };
        "Records `use_dip`." #[must_use] const fn with_use_dip(self, use_dip: u8) -> Self => Self {
            luma: match self.luma { Some(l) => Some(l.with_dip(use_dip != 0)), None => None }, ..self
        };
        "Sets chroma edge bits." #[must_use] const fn with_uv(self, uv: u8) -> Self => Self { uv, ..self };
    }
    crate_getters! {
        #[must_use] pub(crate) const fn is_intrabc(&self) -> bool => self.intrabc;
        #[must_use] pub(crate) const fn chroma(uv: u8) -> Self => Self::no_luma_mode().with_uv(uv);
    }
}

crate_getters! {
    const fn call_flag(value: bool, flag: u8) -> u8 => if value { flag } else { 0 };
    fn ensure_supported_traversal_frame(frame: TilePartitionFrameFacts) -> Res<()> {
        let unsup = matches!(frame.loop_restoration, TilePartitionLoopRestorationState::UnsupportedReadLrSyntax)
            || matches!(frame.loop_restoration, TilePartitionLoopRestorationState::Frame(lr) if (1..frame.num_planes.min(3)).any(|p| lr.plane_tool[p] == TilePartitionLoopRestorationPlaneTool::Switchable));
        if unsup { Err(E::Unsupported(TilePartitionTraversalUnsupported::ReadLoopRestoration).into()) } else { Ok(()) }
    }
    pub const fn call_in_frame(frame: &TilePartitionFrameFacts, call: TilePartitionCall) -> bool => call.r() < frame.mi_rows && call.c() < frame.mi_cols;
    fn checked_mul_shifted(coord: &'static str, v: usize, scale: usize, shift: usize) -> Res<usize> => Ok(checked_mul(coord, v, scale)? >> shift);
    fn plane_range_for_tree_type(tt: PartitionTreeType, num_planes: usize) -> (usize, usize) => match tt { PartitionTreeType::Shared => (0, num_planes.min(3)), PartitionTreeType::LumaPart => (0, num_planes.min(1)), PartitionTreeType::ChromaPart => (1, num_planes.min(3)) };
    pub(crate) fn checked_add(coordinate: &'static str, base: usize, offset: usize) -> Res<usize> => base.checked_add(offset).ok_or_else(|| E::CoordinateOverflow { coordinate, base, offset }.into());
    fn checked_sub(coordinate: &'static str, base: usize, offset: usize) -> Res<usize> => base.checked_sub(offset).ok_or_else(|| E::CoordinateUnderflow { coordinate, base, offset }.into());
    fn checked_mul(coordinate: &'static str, left: usize, right: usize) -> Res<usize> => left.checked_mul(right).ok_or_else(|| E::CoordinateOffsetOverflow { coordinate, left, right }.into());
    fn checked_shl(coordinate: &'static str, base: usize, shift: usize) -> Res<usize> {
        let s = u32::try_from(shift).map_err(|_| E::CoordinateOverflow { coordinate, base, offset: shift })?;
        base.checked_shl(s).ok_or_else(|| E::CoordinateOverflow { coordinate, base, offset: s as usize }.into())
    }
    #[cfg(test)] pub(crate) fn checked_scaled_add(coord: &'static str, base: usize, scale: usize, val: usize) -> Res<usize> => checked_add(coord, base, checked_mul(coord, scale, val)?);
}

pub(crate) fn symbol_decoder_for_work_unit<'p>(
    wu: &DecodeTileWorkUnit,
    tile_bytes: &'p [u8],
) -> Res<SymbolDecoder<'p>> {
    let cfg = SymbolDecoderConfig::new()
        .with_cdf_update_mode(wu.cdf().update_mode())
        .with_cdf_validation_mode(CdfValidationMode::Trusted);
    SymbolDecoder::with_base_and_config(tile_bytes, wu.tile_byte_span().start, cfg)
        .map_err(TilePartitionTraversalError::from)
}

#[cfg(test)]
#[path = "partition_traversal_tests.rs"]
pub(super) mod tests;
