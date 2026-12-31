// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Crate-private AV2 tile CDF selection and lifecycle boundaries.

#[macro_use]
mod layout;

pub mod block_context;
pub(crate) mod block_read;
pub mod block_rows;
pub mod coeff_context;
mod coeff_rows;
pub mod context;
mod lifecycle;
pub(crate) mod partition_read;
mod util;

use core::fmt;
use std::sync::{Arc, LazyLock};

use splot_core::headers::frame::{MAX_CDEF_STRENGTH_SETS, floor_log2_u32};
use splot_core::symbol::CdfUpdateMode;
use splot_core::tables::cdf as d;

pub use self::block_rows::{
    BlockCdfRows, COMPOUND_MODE_NON_JOINT_CDF_ROW_LEN, COMPOUND_MODE_SAME_REFS_CDF_ROW_LEN,
    EobPtSize, MvCdfSelector, PB_MV_PRECISION_CDF_ROW_LEN,
};
pub use self::coeff_rows::{CoeffBaseRow, CoeffCdfRows, CoeffCdfSelector, CoeffLevelRows};

use self::util::{
    checked_context, checked_plane, checked_square_split_plane, tx_partition_type_array,
};

macro_rules! cdf_consts { ($($vis:vis $n:ident = $v:expr;)*) => { $($vis const $n: usize = $v;)* }; }
pub(crate) const CDF_PROB_SCALE: u32 = 1 << 15;
cdf_consts! {
    pub(crate) DO_SPLIT_PLANE_CONTEXTS = 2; pub(crate) DO_SQUARE_SPLIT_VALID_PLANE_CONTEXTS = 1;
    DO_SPLIT_CONTEXTS = 64; DO_EXT_PARTITION_CONTEXTS = 64; DO_UNEVEN_4WAY_PARTITION_CONTEXTS = 64;
    RECT_TYPE_CONTEXTS = 64; DO_SQUARE_SPLIT_CONTEXTS = 8; CDF_ROW_LEN = 3;
    TX_FSC_CONTEXTS = 2; TX_IS_INTER_CONTEXTS = 2; TXFM_SPLIT_GROUPS = 9;
    TX_2OR3_PARTITION_TYPE_CONTEXTS = 2; TX_PARTITION_TYPE_CONTEXTS = 14;
    TX_PARTITION_TYPE_ROW_LEN = 8; LOSSLESS_TX_SIZE_GROUPS = 4;
    LOSSLESS_TX_SIZE_IS_INTER_CONTEXTS = 2; DELTA_Q_CDF_ROW_LEN = 9;
    FSC_MODE_CONTEXTS = 4; FSC_BSIZE_CONTEXTS = 6; CDEF_STRENGTH_INDEX0_CONTEXTS = 4;
    CCSO_PLANES = 3; CCSO_CONTEXTS = 4; CDEF_INDEX_MINUS1_WITH3_ROW_LEN = 3;
    CDEF_INDEX_MINUS1_WITH4_ROW_LEN = 4; CDEF_INDEX_MINUS1_WITH5_ROW_LEN = 5;
    CDEF_INDEX_MINUS1_WITH6_ROW_LEN = 6; CDEF_INDEX_MINUS1_WITH7_ROW_LEN = 7;
    CDEF_INDEX_MINUS1_WITH8_ROW_LEN = MAX_CDEF_STRENGTH_SETS; INTRABC_CONTEXTS = 3;
    MORPH_PRED_CONTEXTS = 3; MRL_INDEX_CONTEXTS = 3; MRL_INDEX_ROW_LEN = 5;
    MRL_SEC_INDEX_ROW_LEN = 3; SEGMENT_ID_CONTEXTS = 3; SEGMENT_ID_ROW_LEN = 9;
    SEG_ID_EXT_FLAG_ROW_LEN = 3; INTER_SDP_BSIZE_GROUPS = 4;
}

pub_enums! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) enum CoeffCdfQContext { Q0, Q1, Q2, Q3 }
}
impl CoeffCdfQContext {
    crate_getters! {
        pub(crate) const fn from_base_q_idx(q: u32) -> Self => match q { 0..=90 => Self::Q0, 91..=140 => Self::Q1, 141..=190 => Self::Q2, _ => Self::Q3 };
        pub(crate) const fn index(self) -> usize => self as usize;
    }
}

pub_structs! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct TileCdfPolicyInput {
        tile_cols: u32, tile_rows: u32, enable_avg_cdf: bool, avg_cdf_type: bool,
        context_update_tile_id: u32,
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct TileCdfSavePolicy {
        pub(super) num_log2: u8, pub(super) copy_cdf: bool, pub(super) avg_cdf: bool,
    }
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct FrameCdfSubset { rows: Box<TileCdfRows> }
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct TileCdfSubset { rows: Box<TileCdfRows> }
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct TileCdfWorkUnitBoundary {
        update_mode: CdfUpdateMode, save_policy: TileCdfSavePolicy,
        frame_cdfs: Arc<FrameCdfSubset>, tile_cdfs: TileCdfSubset,
    }
}

impl TileCdfPolicyInput {
    pub_getters! {
        "Creates a tile CDF save-policy input." #[must_use]
        const fn new(tile_cols: u32, tile_rows: u32, enable_avg_cdf: bool, avg_cdf_type: bool, context_update_tile_id: u32) -> Self =>
            Self { tile_cols, tile_rows, enable_avg_cdf, avg_cdf_type, context_update_tile_id };
    }
    crate_getters! {
        #[must_use] pub(crate) const fn single_tile_default() -> Self => Self::new(1, 1, false, false, 0);
        #[must_use] pub(crate) const fn with_tile_grid(self, tile_cols: u32, tile_rows: u32) -> Self => Self { tile_cols, tile_rows, ..self };
    }
}

impl FrameCdfSubset {
    pub_getters! {
        "Default bank of `base_q_idx` 0." #[must_use] fn from_defaults() -> Self => Self::default_for_base_q(0);
        "Copies the frame CDFs for one tile." #[must_use] fn tile_copy(&self) -> TileCdfSubset => TileCdfSubset { rows: self.rows.clone() };
    }
    pub(crate) fn default_for_base_q(base_q_idx: u32) -> Self {
        let mut s = Self {
            rows: Box::new(default_cdfs().tile),
        };
        if let Some(q) = CoeffCdfQContext::from_base_q_idx(base_q_idx)
            .index()
            .checked_sub(1)
        {
            s.rows.block.coeff = default_cdfs().coeff[q];
        }
        s
    }
    pub(crate) fn reset_to_defaults(&mut self, base_q_idx: u32) {
        let d = default_cdfs();
        *self.rows = d.tile;
        if let Some(q) = CoeffCdfQContext::from_base_q_idx(base_q_idx)
            .index()
            .checked_sub(1)
        {
            self.rows.block.coeff = d.coeff[q];
        }
    }
    pub(crate) fn blend(&mut self, primary: &Self, saved: &Self) {
        self.rows.blend(&primary.rows, &saved.rows);
        #[cfg(any(debug_assertions, fuzzing))]
        assert!(
            self.rows.rows_valid(),
            "a blended CDF row left the § 8.2.6 invariants"
        );
    }
}

impl TileCdfSubset {
    crate_getters! {
        pub(crate) fn reset_from_frame(&mut self, frame: &FrameCdfSubset) => self.rows.clone_from(&frame.rows);
        #[cfg(test)] pub(crate) fn with_row_mut<R>(&mut self, sel: TileCdfSelector, f: impl FnOnce(&mut [u16]) -> R) -> Result<R, TileCdfError> => Ok(f(self.rows.row_mut(sel)?));
    }
    pub_getters! {
        "Mutable row slice." fn row_mut(&mut self, sel: TileCdfSelector) -> Result<&mut [u16], TileCdfError> => self.rows.row_mut(sel);
        "Copies every row of `other` in place." fn copy_from(&mut self, other: &Self) => self.rows.clone_from(&other.rows);
        "Address and `u16` length of the row table." fn rows_span(&self) -> (usize, usize) => (core::ptr::from_ref::<TileCdfRows>(&self.rows).addr(), size_of::<TileCdfRows>() / size_of::<u16>());
    }
    /// The `len` entries at `offset` of the row table of [`Self::rows_span`];
    /// `None` when they do not lie in one store of rows.
    #[inline]
    pub fn encoder_row_at(&mut self, offset: usize, len: usize) -> Option<&mut [u16]> {
        let (base, _) = self.rows_span();
        self.stores_mut().into_iter().find_map(|store| {
            let first = store.as_ptr().addr().checked_sub(base)? / size_of::<u16>();
            let start = offset.checked_sub(first)?;
            store.get_mut(start..start.checked_add(len)?)
        })
    }
    fn stores_mut(&mut self) -> [&mut [u16]; 4] {
        self.rows.stores_mut()
    }
    /// Copies the parts of the row table that `differ` names from `other`, each of `part` entries.
    pub fn copy_parts(&mut self, other: &Self, part: usize, differ: impl Fn(usize) -> bool) {
        let base = self.rows_span().0;
        for (to, from) in self.rows.stores_mut().into_iter().zip(other.rows.stores()) {
            let first = to.as_ptr().addr().wrapping_sub(base) / size_of::<u16>();
            for index in first / part..(first + to.len()).div_ceil(part) {
                let entries = (index * part).saturating_sub(first)
                    ..((index + 1) * part - first).min(to.len());
                if differ(index)
                    && let (Some(to), Some(from)) = (to.get_mut(entries.clone()), from.get(entries))
                {
                    to.copy_from_slice(from);
                }
            }
        }
    }
    /// Averages every row 3:1 with `other`.
    #[inline]
    pub fn blend_three_to_one(&mut self, other: &Self) {
        self.rows.average::<true>(&other.rows, 0, 2);
    }
}

impl TileCdfWorkUnitBoundary {
    pub(crate) fn with_storage(
        update_mode: CdfUpdateMode,
        save_policy: TileCdfSavePolicy,
        frame_cdfs: Arc<FrameCdfSubset>,
        mut tile_cdfs: Option<TileCdfSubset>,
    ) -> Self {
        let tile_cdfs = tile_cdfs.take().map_or_else(
            || frame_cdfs.tile_copy(),
            |mut c| {
                c.reset_from_frame(&frame_cdfs);
                c
            },
        );
        Self {
            update_mode,
            save_policy,
            frame_cdfs,
            tile_cdfs,
        }
    }
    crate_getters! {
        #[cfg(test)] #[must_use] pub(crate) fn new(m: CdfUpdateMode, p: TileCdfSavePolicy, f: Arc<FrameCdfSubset>) -> Self => Self::with_storage(m, p, f, None);
        pub(crate) fn into_storage(self) -> TileCdfSubset => self.tile_cdfs;
        #[must_use] pub(crate) const fn update_mode(&self) -> CdfUpdateMode => self.update_mode;
        #[must_use] pub(crate) const fn save_policy(&self) -> TileCdfSavePolicy => self.save_policy;
        #[must_use] pub(crate) const fn tile_cdfs(&self) -> &TileCdfSubset => &self.tile_cdfs;
        pub(crate) fn tile_cdfs_mut(&mut self) -> &mut TileCdfSubset => &mut self.tile_cdfs;
        pub(crate) fn frame_cdfs_shared(&self) -> Arc<FrameCdfSubset> => Arc::clone(&self.frame_cdfs);
    }
}

pub_enums! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum TileCdfSelector {
        DoSplit { plane_start: usize, ctx: usize },
        DoExtPartition { plane_start: usize, ctx: usize },
        DoSquareSplit { plane_start: usize, ctx: usize },
        RectType { plane_start: usize, ctx: usize },
        DoUneven4WayPartition { plane_start: usize, ctx: usize },
        TxDoPartition { fsc_mode: usize, is_inter: usize, txfm_split_group: usize },
        Tx2Or3PartitionType { fsc_mode: usize, is_inter: usize, ctx: usize },
        TxPartitionType { fsc_mode: usize, is_inter: usize, ctx: usize, reduced: bool },
        LosslessTxSize { size_group: usize, is_inter: usize },
        LosslessInterTxType, DeltaQ, UseGdf, BruMode,
        CdefIndex0 { ctx: usize }, CcsoBlk { plane: usize, ctx: usize },
        CdefIndexMinus1 { strengths: usize }, Intrabc { ctx: usize },
        IntrabcMode, IntrabcPrecision, MorphPred { ctx: usize },
        FscMode { ctx: usize, bsize_group: usize },
        MrlIndex { ctx: usize }, MrlSecIndex { ctx: usize },
        SegIdExtFlag { ctx: usize }, SegmentId { ctx: usize, ext: bool },
        SegmentIdPredicted { ctx: usize }, RegionType { ctx: usize },
        UseDpcmY, DpcmModeY, UseDpcmUv, DpcmModeUv, YModeSet,
        YModeIndex { ctx: usize }, YModeOffset { ctx: usize },
        TxbSkip { plane_type: usize, tx_size: usize, ctx: usize },
        IntraTxTypeSet1 { tx_size_sqr: usize }, IntraTxTypeSet2 { tx_size_sqr: usize },
        IsLongSideDct { is_inter: usize }, IntraTxTypeLong { tx_size_sqr: usize },
        InterTxTypeLong { ctx: usize, tx_size_sqr: usize },
        InterTxTypeSet1 { ctx: usize, tx_size_sqr: usize }, InterTxTypeSet2 { ctx: usize },
        InterTxTypeIndexSet1 { ctx: usize }, InterTxTypeIndexSet2 { ctx: usize },
        InterTxTypeOffsetSet1 { ctx: usize }, InterTxTypeOffsetSet2 { ctx: usize },
        InterTxTypeSet3 { ctx: usize, tx_size_sqr: usize },
        InterTxTypeSet4 { ctx: usize, tx_size_sqr: usize },
        SecTxType { is_inter: usize, tx_size_sqr: usize },
        MostProbableStxSet, MostProbableStxSetAdst, CctxType, PaletteYMode, PaletteYSize,
        IdentityRowY { ctx: usize }, PaletteYColorIndex { palette_size: usize, ctx: usize },
        UvModeCflNotAllowed { ctx: usize }, IsCfl { ctx: usize },
        CflIndex, CflSign, CflAlpha { ctx: usize }, CflMhccp,
        CflMhDir { size_group: usize }, UseDip { ctx: usize }, DipMode,
        VTxbSkip { ctx: usize }, EobExtra, EobPt { size: EobPtSize, eob_ctx: usize },
        DcSign { plane_type: usize, group: usize, ctx: usize },
        IsInter { ctx: usize }, SkipMode { ctx: usize }, Skip { ctx: usize },
        SingleMode { ctx: usize }, IsWarp { ctx: usize }, WarpMv, WarpIdx { ctx: usize },
        WarpWithMvd, WarpPrecision { block_size: usize },
        WarpDeltaParamLow { index_type: usize }, WarpDeltaParamHigh { index_type: usize },
        WarpDeltaParamSign, WarpInterIntra { bsize_group: usize },
        InterIntra { bsize_group: usize }, InterIntraMode { bsize_group: usize },
        WedgeInterIntra, WedgeQuad, WedgeAngle { quad: usize }, WedgeDist1, WedgeDist2,
        DrlMode { idx: usize, ctx: usize }, SkipDrlMode { idx: usize },
        TipMode { ctx: usize }, TipPredMode, TipDrlMode { idx: usize },
        SingleRef { ctx: usize, ref_idx: usize }, CompMode { ctx: usize },
        IsJoint { ctx: usize }, JmvdScaleMode, JmvdAdaptiveScaleMode,
        CompoundModeNonJoint { ctx: usize }, CompoundModeSameRefs { ctx: usize },
        CompoundType, CompGroupIdx { ctx: usize }, CwpIdx { idx: usize },
        CompRef0 { ctx: usize, ref_idx: usize },
        CompRef1 { ctx: usize, bit_type: usize, ref_idx: usize },
        ReadMv(MvCdfSelector), InterpFilter { ctx: usize },
        UseAmvd { index: usize, ctx: usize }, UseOptflow { ctx: usize },
        UseRefinemv { ctx: usize }, UseExtendWarp { ctx: usize }, UseLocalWarp { ctx: usize },
        UseMostProbablePrecision { ctx: usize }, PbMvPrecision { ctx: usize, frame_ctx: usize },
        UseBawp, UseBawpChroma, ExplicitBawp { ctx: usize }, ExplicitBawpScale,
        UseWienerNs, UsePcWiener, FlexRestorationType { tool: usize, plane: usize },
        WienerNsLength { plane_ctx: usize }, WienerNsUvSym, WienerNsBase,
        #[cfg(test)] Coeff(CoeffCdfSelector),
    }
    #[derive(Clone, Copy, Eq, PartialEq, thiserror::Error)]
    pub enum TileCdfError {
        #[error("{array} selector {index_name}={actual} is outside 0..{max_exclusive}")]
        SelectorOutOfRange { array: TileCdfArray, index_name: CdfSelectorAxis, actual: u32, max_exclusive: u32 },
        #[error("tile count overflow for TileCols={tile_cols}, TileRows={tile_rows}")]
        TileCountOverflow { tile_cols: u32, tile_rows: u32 },
        #[error("tile count must be nonzero, got TileCols={tile_cols}, TileRows={tile_rows}")]
        InvalidTileCount { tile_cols: u32, tile_rows: u32 },
        #[error("TileNum={tile_num} is outside tile count {tile_count}")]
        TileNumOutOfRange { tile_num: u32, tile_count: u32 },
        #[error("context_update_tile_id={context_update_tile_id} is outside tile count {tile_count}")]
        ContextUpdateTileOutOfRange { context_update_tile_id: u32, tile_count: u32 },
        #[cfg(test)]
        #[error("bSize bSize={b_size} is outside 0..{max_exclusive}")]
        BlockSizeOutOfRange { b_size: u32, max_exclusive: u32 },
        #[cfg(test)]
        #[error("{}[{plane_start}][{index}] is unavailable; length {len}", if *is_above { "AboveMiSizes" } else { "LeftMiSizes" })]
        PartitionNeighborOutOfRange { is_above: bool, plane_start: u8, index: u32, len: u32 },
        #[error("tile CDF selector did not map to a tile-local or block selector")]
        UnexpectedSelector,
    }
}

macro_rules! tile_cdf_arrays {
    ($($variant:ident => $label:literal),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub enum TileCdfArray { $($variant),+ }
        crate::impl_reason_labels!(TileCdfArray { $($variant => $label),+ });
    };
}
tile_cdf_arrays! {
    DoSplit => "TileDoSplitCdf", DoExtPartition => "TileDoExtPartitionCdf",
    DoSquareSplit => "TileDoSquareSplitCdf", RectType => "TileRectTypeCdf",
    DoUneven4WayPartition => "TileDoUneven4wayPartitionCdf", TxDoPartition => "TileTxDoPartitionCdf",
    Tx2Or3PartitionType => "TileTx2or3PartitionTypeCdf", TxPartitionType => "TileTxPartitionTypeCdf",
    TxPartitionTypeReduced => "TileTxPartitionTypeReducedCdf", LosslessTxSize => "TileLosslessTxSizeCdf",
    CdefIndex0 => "TileCdefIndex0Cdf", CcsoBlk => "TileCcsoBlkCdf",
    CdefIndexMinus1 => "TileCdefIndexMinus1Cdf", Intrabc => "TileIntrabcCdf",
    MorphPred => "TileMorphPredCdf", FscMode => "TileFscModeCdf",
    MrlIndex => "TileMrlIndexCdf", MrlSecIndex => "TileMrlSecIndexCdf",
    SegIdExtFlag => "TileSegIdExtFlagCdf", SegmentId => "TileSegmentIdCdf",
    SegmentIdPredicted => "TileSegmentIdPredictedCdf", RegionType => "TileRegionTypeCdf",
    YModeIndex => "TileYModeIndexCdf", YModeOffset => "TileYModeOffsetCdf",
    TxbSkip => "TileTxbSkipCdf", IntraTxTypeSet1 => "TileIntraTxTypeSet1Cdf",
    IntraTxTypeSet2 => "TileIntraTxTypeSet2Cdf", IsLongSideDct => "TileIsLongSideDctCdf",
    IntraTxTypeLong => "TileIntraTxTypeLongCdf", InterTxTypeLong => "TileInterTxTypeLongCdf",
    InterTxTypeSet1 => "TileInterTxTypeSet1Cdf", InterTxTypeSet2 => "TileInterTxTypeSet2Cdf",
    InterTxTypeIndexSet1 => "TileInterTxTypeIndexSet1Cdf", InterTxTypeIndexSet2 => "TileInterTxTypeIndexSet2Cdf",
    InterTxTypeOffsetSet1 => "TileInterTxTypeOffsetSet1Cdf", InterTxTypeOffsetSet2 => "TileInterTxTypeOffsetSet2Cdf",
    InterTxTypeSet3 => "TileInterTxTypeSet3Cdf", InterTxTypeSet4 => "TileInterTxTypeSet4Cdf",
    SecTxType => "TileSecTxTypeCdf", UvModeCflNotAllowed => "TileUvModeCflNotAllowedCdf",
    IsCfl => "TileIsCflCdf", CflAlpha => "TileCflAlphaCdf", CflMhDir => "TileCflMhDirCdf",
    UseDip => "TileUseDipCdf", VTxbSkip => "TileVTxbSkipCdf", EobPt => "TileEobPtCdf",
    DcSign => "TileDcSignCdf", CoeffBase => "TileCoeffBaseCdf", CoeffBasePh => "TileCoeffBasePhCdf",
    CoeffBaseUv => "TileCoeffBaseUvCdf", CoeffBaseLf => "TileCoeffBaseLfCdf",
    CoeffBaseLfUv => "TileCoeffBaseLfUvCdf", CoeffBaseEob => "TileCoeffBaseEobCdf",
    CoeffBaseEobUv => "TileCoeffBaseEobUvCdf", CoeffBaseBob => "TileCoeffBaseBobCdf",
    CoeffBaseIdtx => "TileCoeffBaseIdtxCdf", CoeffBaseLfEob => "TileCoeffBaseLfEobCdf",
    CoeffBaseLfEobUv => "TileCoeffBaseLfEobUvCdf", CoeffBr => "TileCoeffBrCdf",
    CoeffBrUv => "TileCoeffBrUvCdf", CoeffBrLf => "TileCoeffBrLfCdf",
    CoeffBrIdtx => "TileCoeffBrIdtxCdf", IdtxSign => "TileIdtxSignCdf", IsInter => "TileIsInterCdf",
    SkipMode => "TileSkipModeCdf", Skip => "TileSkipCdf", SingleMode => "TileSingleModeCdf",
    IsWarp => "TileIsWarpCdf", WarpIdx => "TileWarpIdxCdf", WarpPrecision => "TileWarpPrecisionCdf",
    WarpDeltaParamLow => "TileWarpDeltaParamLowCdf", WarpDeltaParamHigh => "TileWarpDeltaParamHighCdf",
    WarpInterIntra => "TileWarpInterIntraCdf", InterIntra => "TileInterIntraCdf",
    InterIntraMode => "TileInterIntraModeCdf", WedgeAngle => "TileWedgeAngleCdf",
    DrlMode => "TileDrlModeCdf", SkipDrlMode => "TileSkipDrlModeCdf", TipMode => "TileTipModeCdf",
    TipDrlMode => "TileTipDrlModeCdf", SingleRef => "TileSingleRefCdf",
    CompMode => "TileCompModeCdf", IsJoint => "TileIsJointCdf",
    CompoundModeNonJoint => "TileCompoundModeNonJointCdf",
    CompoundModeSameRefs => "TileCompoundModeSameRefsCdf", CompGroupIdx => "TileCompGroupIdxCdf",
    CwpIdx => "TileCwpIdxCdf", CompRef0 => "TileCompRef0Cdf", CompRef1 => "TileCompRef1Cdf",
    UseAmvd => "TileUseAmvdCdf", UseOptflow => "TileUseOptflowCdf",
    UseRefinemv => "TileUseRefinemvCdf", UseExtendWarp => "TileUseExtendWarpCdf",
    UseLocalWarp => "TileUseLocalWarpCdf", UseMostProbablePrecision => "TileUseMostProbablePrecisionCdf",
    PbMvPrecision => "TilePbMvPrecisionCdf", ExplicitBawp => "TileExplicitBawpCdf",
    AmvdIndex => "TileAmvdIndexCdf", JointShell6Class => "TileJointShell6ClassCdf",
    ShellOffsetLowClass => "TileShellOffsetLowClassCdf", ShellOffsetOtherClass => "TileShellOffsetOtherClassCdf",
    ColMvGreater => "TileColMvGreaterCdf", ColMvIndex => "TileColMvIndexCdf",
    InterpFilter => "TileInterpFilterCdf", FlexRestorationType => "TileFlexRestorationTypeCdf",
    WienerNsLength => "TileWienerNsLengthCdf", IdentityRowY => "TileIdentityRowYCdf",
    PaletteYColorIndex => "TilePaletteYColorIndexCdf",
}

macro_rules! cdf_selector_axes {
    ($($(#[$meta:meta])* $variant:ident => $name:literal,)*) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        #[repr(u8)]
        pub enum CdfSelectorAxis { $($(#[$meta])* $variant,)* }
        impl CdfSelectorAxis {
            pub(crate) const fn as_str(self) -> &'static str {
                match self { $($(#[$meta])* Self::$variant => $name,)* }
            }
        }
    };
}
cdf_selector_axes! {
    BitType => "bit_type", BlockSize => "block_size", BsizeGroup => "bsize_group", Comp => "comp",
    Ctx => "ctx", EobCtx => "eob_ctx", FrameCtx => "frame_ctx", FscMode => "fsc_mode",
    Group => "group", I => "i", Idx => "idx", Index => "index", IndexType => "index_type",
    IsInter => "is_inter", MvCtx => "mv_ctx", PaletteSize => "palette_size", Plane => "plane",
    PlaneCtx => "plane_ctx", PlaneStart => "plane_start", PlaneType => "plane_type",
    Precision => "precision", Quad => "quad", Ref => "ref", ShellClass => "shell_class",
    ShellSet => "shell_set", SizeGroup => "size_group", Strengths => "strengths",
    #[cfg(test)] TcqCtx => "tcq_ctx", Tool => "tool", TxSize => "tx_size",
    TxSizeCtx => "tx_size_ctx", TxSizeSqr => "tx_size_sqr", TxfmSplitGroup => "txfm_split_group",
}

impl fmt::Display for CdfSelectorAxis {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}
impl fmt::Display for TileCdfArray {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl TileCdfError {
    #[inline]
    pub(crate) fn selector_out_of_range(
        array: TileCdfArray,
        index_name: CdfSelectorAxis,
        actual: usize,
        max_exclusive: usize,
    ) -> Self {
        let [actual, max_exclusive] =
            [actual, max_exclusive].map(|v| u32::try_from(v).unwrap_or(u32::MAX));
        Self::SelectorOutOfRange {
            array,
            index_name,
            actual,
            max_exclusive,
        }
    }
}

pub fn tile_cdf_save_policy(
    input: TileCdfPolicyInput,
    tile_num: u32,
) -> Result<TileCdfSavePolicy, TileCdfError> {
    use TileCdfError as E;
    let (tile_cols, tile_rows) = (input.tile_cols, input.tile_rows);
    let tile_count = tile_cols
        .checked_mul(tile_rows)
        .ok_or(E::TileCountOverflow {
            tile_cols,
            tile_rows,
        })?;
    if tile_count == 0 {
        return Err(E::InvalidTileCount {
            tile_cols,
            tile_rows,
        });
    }
    if tile_num >= tile_count {
        return Err(E::TileNumOutOfRange {
            tile_num,
            tile_count,
        });
    }
    let num_log2 = floor_log2_u32(tile_count).min(3) as u8;
    let (mut copy_cdf, mut avg_cdf) = (false, false);
    if input.enable_avg_cdf && input.avg_cdf_type {
        avg_cdf = tile_num < (1u32 << num_log2);
    } else {
        let context_update_tile_id = input.context_update_tile_id;
        if context_update_tile_id >= tile_count {
            return Err(E::ContextUpdateTileOutOfRange {
                context_update_tile_id,
                tile_count,
            });
        }
        copy_cdf = tile_num == context_update_tile_id;
    }
    Ok(TileCdfSavePolicy {
        num_log2,
        copy_cdf,
        avg_cdf,
    })
}

cdf_rows! {
    /// `Copy` so resetting a boxed table is one copy into place.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) struct TileCdfRows[TileCdfElement]() {
        do_split[DO_SPLIT_PLANE_CONTEXTS][DO_SPLIT_CONTEXTS]: CDF_ROW_LEN = d::DEFAULT_DO_SPLIT_CDF,
        do_ext_partition[DO_SPLIT_PLANE_CONTEXTS][DO_EXT_PARTITION_CONTEXTS]: CDF_ROW_LEN = d::DEFAULT_DO_EXT_PARTITION_CDF,
        do_square_split[DO_SPLIT_PLANE_CONTEXTS][DO_SQUARE_SPLIT_CONTEXTS]: CDF_ROW_LEN = d::DEFAULT_DO_SQUARE_SPLIT_CDF,
        rect_type[DO_SPLIT_PLANE_CONTEXTS][RECT_TYPE_CONTEXTS]: CDF_ROW_LEN = d::DEFAULT_RECT_TYPE_CDF,
        do_uneven_4way_partition[DO_SPLIT_PLANE_CONTEXTS][DO_UNEVEN_4WAY_PARTITION_CONTEXTS]: CDF_ROW_LEN = d::DEFAULT_DO_UNEVEN_4WAY_PARTITION_CDF,
        tx_do_partition[TX_FSC_CONTEXTS][TX_IS_INTER_CONTEXTS][TXFM_SPLIT_GROUPS]: CDF_ROW_LEN = d::DEFAULT_TX_DO_PARTITION_CDF,
        tx_2or3_partition_type[TX_FSC_CONTEXTS][TX_IS_INTER_CONTEXTS][TX_2OR3_PARTITION_TYPE_CONTEXTS]: CDF_ROW_LEN = d::DEFAULT_TX_2OR3_PARTITION_TYPE_CDF,
        tx_partition_type[TX_FSC_CONTEXTS][TX_IS_INTER_CONTEXTS][TX_PARTITION_TYPE_CONTEXTS]: TX_PARTITION_TYPE_ROW_LEN = d::DEFAULT_TX_PARTITION_TYPE_CDF,
        tx_partition_type_reduced[TX_FSC_CONTEXTS][TX_IS_INTER_CONTEXTS][TX_PARTITION_TYPE_CONTEXTS]: TX_PARTITION_TYPE_ROW_LEN = d::DEFAULT_TX_PARTITION_TYPE_REDUCED_CDF,
        lossless_tx_size[LOSSLESS_TX_SIZE_GROUPS][LOSSLESS_TX_SIZE_IS_INTER_CONTEXTS]: CDF_ROW_LEN = d::DEFAULT_LOSSLESS_TX_SIZE_CDF,
        lossless_inter_tx_type: CDF_ROW_LEN = d::DEFAULT_LOSSLESS_INTER_TX_TYPE_CDF,
        delta_q: DELTA_Q_CDF_ROW_LEN = d::DEFAULT_DELTA_Q_CDF,
        use_gdf: CDF_ROW_LEN = d::DEFAULT_USE_GDF_CDF,
        bru_mode: 4 = d::DEFAULT_BRU_MODE_CDF,
        cdef_index0[CDEF_STRENGTH_INDEX0_CONTEXTS]: CDF_ROW_LEN = d::DEFAULT_CDEF_INDEX0_CDF,
        ccso_blk[CCSO_PLANES][CCSO_CONTEXTS]: CDF_ROW_LEN = d::DEFAULT_CCSO_BLK_CDF,
        cdef_index_minus1_with3: CDEF_INDEX_MINUS1_WITH3_ROW_LEN = d::DEFAULT_CDEF_INDEX_MINUS1_WITH3_CDF,
        cdef_index_minus1_with4: CDEF_INDEX_MINUS1_WITH4_ROW_LEN = d::DEFAULT_CDEF_INDEX_MINUS1_WITH4_CDF,
        cdef_index_minus1_with5: CDEF_INDEX_MINUS1_WITH5_ROW_LEN = d::DEFAULT_CDEF_INDEX_MINUS1_WITH5_CDF,
        cdef_index_minus1_with6: CDEF_INDEX_MINUS1_WITH6_ROW_LEN = d::DEFAULT_CDEF_INDEX_MINUS1_WITH6_CDF,
        cdef_index_minus1_with7: CDEF_INDEX_MINUS1_WITH7_ROW_LEN = d::DEFAULT_CDEF_INDEX_MINUS1_WITH7_CDF,
        cdef_index_minus1_with8: CDEF_INDEX_MINUS1_WITH8_ROW_LEN = d::DEFAULT_CDEF_INDEX_MINUS1_WITH8_CDF,
        intrabc[INTRABC_CONTEXTS]: CDF_ROW_LEN = d::DEFAULT_INTRABC_CDF,
        intrabc_mode: CDF_ROW_LEN = d::DEFAULT_INTRABC_MODE_CDF,
        intrabc_precision: CDF_ROW_LEN = d::DEFAULT_INTRABC_PRECISION_CDF,
        morph_pred[MORPH_PRED_CONTEXTS]: CDF_ROW_LEN = d::DEFAULT_MORPH_PRED_CDF,
        fsc_mode[FSC_MODE_CONTEXTS][FSC_BSIZE_CONTEXTS]: CDF_ROW_LEN = d::DEFAULT_FSC_MODE_CDF,
        mrl_index[MRL_INDEX_CONTEXTS]: MRL_INDEX_ROW_LEN = d::DEFAULT_MRL_INDEX_CDF,
        mrl_sec_index[MRL_INDEX_CONTEXTS]: MRL_SEC_INDEX_ROW_LEN = d::DEFAULT_MRL_SEC_INDEX_CDF,
        seg_id_ext_flag[SEGMENT_ID_CONTEXTS]: SEG_ID_EXT_FLAG_ROW_LEN = d::DEFAULT_SEG_ID_EXT_FLAG_CDF,
        segment_id[SEGMENT_ID_CONTEXTS]: SEGMENT_ID_ROW_LEN = d::DEFAULT_SEGMENT_ID_CDF,
        segment_id_ext[SEGMENT_ID_CONTEXTS]: SEGMENT_ID_ROW_LEN = d::DEFAULT_SEGMENT_ID_EXT_CDF,
        segment_id_predicted[SEGMENT_ID_CONTEXTS]: CDF_ROW_LEN = d::DEFAULT_SEGMENT_ID_PREDICTED_CDF,
        region_type[INTER_SDP_BSIZE_GROUPS]: CDF_ROW_LEN = d::DEFAULT_REGION_TYPE_CDF,
        ..
        block: BlockCdfRows = BlockCdfRows::from_defaults(),
    }
}

macro_rules! selected_cdf_row {
    ($rows:expr, $index:expr, $array:expr, $index_name:expr) => {{
        let max_exclusive = $rows.len();
        match $rows.get_mut($index) {
            Some(row) => Ok(row.as_mut_slice()),
            None => Err(TileCdfError::selector_out_of_range(
                $array,
                $index_name,
                $index,
                max_exclusive,
            )),
        }
    }};
}

macro_rules! tile_row_match {
    (
        $self:ident, $sel:ident;
        flat: { $($fv:ident => $fm:ident),* $(,)? };
        plane_ctx: { $($pv:ident => $pm:ident),* $(,)? };
        ctx1: { $($cv:ident => $cm:ident),* $(,)? };
        ctx2: { $($dv:ident { $df1:ident: $da1:ident < $dl1:expr, $df2:ident: $da2:ident } => $dm:ident),* $(,)? };
        extra: { $($extra:tt)* }
    ) => {
        match $sel {
            $(TileCdfSelector::$fv => Ok($self.$fm().as_mut_slice()),)*
            $(TileCdfSelector::$pv { plane_start, ctx } => {
                let p = checked_plane(TileCdfArray::$pv, plane_start)?;
                selected_cdf_row!($self.$pm()[p], ctx, TileCdfArray::$pv, CdfSelectorAxis::Ctx)
            })*
            $(TileCdfSelector::$cv { ctx } => selected_cdf_row!($self.$cm(), ctx, TileCdfArray::$cv, CdfSelectorAxis::Ctx),)*
            $(TileCdfSelector::$dv { $df1, $df2 } => {
                let i = checked_context(TileCdfArray::$dv, CdfSelectorAxis::$da1, $df1, $dl1)?;
                selected_cdf_row!($self.$dm()[i], $df2, TileCdfArray::$dv, CdfSelectorAxis::$da2)
            })*
            $($extra)*
        }
    };
}

const ENTRY_OFFS: [usize; 5] = {
    let l = [
        CoeffCdfRows::STORE_LEN,
        BlockCdfRows::STORE_LEN,
        block_rows::MvCdfRows::STORE_LEN,
        TileCdfRows::STORE_LEN,
    ];
    [
        0,
        l[0],
        l[0] + l[1],
        l[0] + l[1] + l[2],
        l[0] + l[1] + l[2] + l[3],
    ]
};
pub_structs! { struct DefaultCdfs { tile: TileCdfRows, coeff: [CoeffCdfRows; 3], entries: [layout::Entry; ENTRY_OFFS[4]] } }
impl DefaultCdfs {
    crate_getters! {
        fn entries(&self) -> [&[layout::Entry]; 4] => core::array::from_fn(|i| &self.entries[ENTRY_OFFS[i]..ENTRY_OFFS[i + 1]]);
    }
}
const fn emit_byte(out: &mut [u8], pos: &mut usize, b: u8) {
    if !out.is_empty() {
        out[*pos] = b;
    }
    *pos += 1;
}
const fn pack_store(out: &mut [u8], pos: &mut usize, src: &[u16], prev: &[u16]) {
    let mut i = 0;
    while i < src.len() {
        let mut run = 0;
        while i + run < src.len()
            && run < 64
            && src[i + run] == if prev.is_empty() { 0 } else { prev[i + run] }
        {
            run += 1;
        }
        if run > 0 {
            emit_byte(out, pos, (run - 1) as u8);
            i += run;
            continue;
        }
        let (v, base) = (src[i], if prev.is_empty() { 0 } else { prev[i] });
        let d = v as i32 - base as i32;
        assert!(v <= 32768);
        match d {
            -31..=30 => emit_byte(out, pos, (d + 95) as u8),
            _ if v == 0 => emit_byte(out, pos, 126),
            _ if v == 16384 => emit_byte(out, pos, 127),
            _ => {
                emit_byte(out, pos, 0x80 | ((v - 1) >> 8) as u8);
                emit_byte(out, pos, (v - 1) as u8);
            }
        }
        i += 1;
    }
}
const fn pack_default_cdfs(out: &mut [u8]) -> usize {
    let (tile, mut pos) = (TileCdfRows::from_defaults(), 0);
    let q1 = CoeffCdfRows::from_defaults(CoeffCdfQContext::Q1);
    let q2 = CoeffCdfRows::from_defaults(CoeffCdfQContext::Q2);
    let q3 = CoeffCdfRows::from_defaults(CoeffCdfQContext::Q3);
    let pairs: [(&[u16], &[u16]); 7] = [
        (&tile.block.coeff.store, &[]),
        (&tile.block.store, &[]),
        (&tile.block.read_mv.store, &[]),
        (&tile.store, &[]),
        (&q1.store, &tile.block.coeff.store),
        (&q2.store, &q1.store),
        (&q3.store, &q2.store),
    ];
    let mut i = 0;
    while i < 7 {
        pack_store(out, &mut pos, pairs[i].0, pairs[i].1);
        i += 1;
    }
    pos
}
const PACKED_CDFS_LEN: usize = pack_default_cdfs(&mut []);
static PACKED_CDFS: [u8; PACKED_CDFS_LEN] = {
    let mut b = [0; PACKED_CDFS_LEN];
    pack_default_cdfs(&mut b);
    b
};
#[inline(never)]
fn unpack_store(pos: &mut usize, dst: &mut [u16], prev: &[u16]) {
    let (mut i, mut p) = (0, *pos);
    while i < dst.len() {
        let b = PACKED_CDFS[p];
        p += 1;
        if b < 64 {
            let run = usize::from(b) + 1;
            if !prev.is_empty() {
                dst[i..i + run].copy_from_slice(&prev[i..i + run]);
            }
            i += run;
        } else {
            dst[i] = match b {
                64..=125 => {
                    (if prev.is_empty() {
                        0
                    } else {
                        i32::from(prev[i])
                    } + i32::from(b)
                        - 95) as u16
                }
                126 => 0,
                127 => 16384,
                _ => {
                    let lo = PACKED_CDFS[p];
                    p += 1;
                    ((u16::from(b & 0x7f) << 8) | u16::from(lo)) + 1
                }
            };
            i += 1;
        }
    }
    *pos = p;
}
fn default_cdfs() -> &'static DefaultCdfs {
    static CDFS: LazyLock<Box<DefaultCdfs>> = LazyLock::new(|| {
        let mut pos = 0;
        let mut out = Box::new(DefaultCdfs {
            tile: TileCdfRows::zeroed(),
            coeff: [CoeffCdfRows::zeroed(); 3],
            entries: [layout::Entry::Probability; ENTRY_OFFS[4]],
        });
        for s in out.tile.stores_mut() {
            unpack_store(&mut pos, s, &[]);
        }
        let [c0, c1, c2] = &mut out.coeff;
        unpack_store(&mut pos, &mut c0.store, &out.tile.block.coeff.store);
        unpack_store(&mut pos, &mut c1.store, &c0.store);
        unpack_store(&mut pos, &mut c2.store, &c1.store);
        let b = [
            &CoeffCdfRows::BOUNDS,
            &BlockCdfRows::BOUNDS,
            &block_rows::MvCdfRows::BOUNDS,
            &TileCdfRows::BOUNDS,
        ];
        for i in 0..4 {
            layout::fill_entries(b[i], &mut out.entries[ENTRY_OFFS[i]..ENTRY_OFFS[i + 1]]);
        }
        out
    });
    &CDFS
}

impl TileCdfRows {
    crate_getters! {
        fn stores(&self) -> [&[u16]; 4] => [&self.block.coeff.store, &self.block.store, &self.block.read_mv.store, &self.store];
        fn stores_mut(&mut self) -> [&mut [u16]; 4] => [&mut self.block.coeff.store, &mut self.block.store, &mut self.block.read_mv.store, &mut self.store];
        pub(super) fn blend(&mut self, p: &Self, s: &Self) {
            for (((d, p), s), e) in self.stores_mut().into_iter().zip(p.stores()).zip(s.stores()).zip(default_cdfs().entries()) { util::blend_cdf_store(d, p, s, e); }
        }
        pub(super) fn scale_counts_for_frame_end_update(&mut self) {
            for (d, e) in self.stores_mut().into_iter().zip(default_cdfs().entries()) { util::scale_cdf_store(d, e); }
        }
    }
    pub(super) fn average<const EDGE: bool>(&mut self, tile: &Self, index: u32, shift: u8) {
        for ((d, s), e) in self
            .stores_mut()
            .into_iter()
            .zip(tile.stores())
            .zip(default_cdfs().entries())
        {
            util::average::<EDGE>(d, s, e, index, shift);
        }
    }
    #[inline(always)]
    fn row_mut(&mut self, selector: TileCdfSelector) -> Result<&mut [u16], TileCdfError> {
        use {CdfSelectorAxis as X, TileCdfArray as A, TileCdfSelector as S};
        tile_row_match! {
            self, selector;
            flat: { LosslessInterTxType => lossless_inter_tx_type, DeltaQ => delta_q, UseGdf => use_gdf, BruMode => bru_mode, IntrabcMode => intrabc_mode, IntrabcPrecision => intrabc_precision };
            plane_ctx: { DoSplit => do_split, DoExtPartition => do_ext_partition, RectType => rect_type, DoUneven4WayPartition => do_uneven_4way_partition };
            ctx1: { CdefIndex0 => cdef_index0, Intrabc => intrabc, MorphPred => morph_pred, MrlIndex => mrl_index, MrlSecIndex => mrl_sec_index, SegIdExtFlag => seg_id_ext_flag, SegmentIdPredicted => segment_id_predicted, RegionType => region_type };
            ctx2: {
                LosslessTxSize { size_group: SizeGroup < LOSSLESS_TX_SIZE_GROUPS, is_inter: IsInter } => lossless_tx_size,
                CcsoBlk { plane: Plane < CCSO_PLANES, ctx: Ctx } => ccso_blk,
                FscMode { ctx: Ctx < FSC_MODE_CONTEXTS, bsize_group: BsizeGroup } => fsc_mode,
            };
            extra: {
                S::DoSquareSplit { plane_start, ctx } => {
                    let p = checked_square_split_plane(plane_start)?;
                    selected_cdf_row!(self.do_square_split()[p], ctx, A::DoSquareSplit, X::Ctx)
                }
                S::TxDoPartition { fsc_mode, is_inter, txfm_split_group } => {
                    let (f, i) = (checked_context(A::TxDoPartition, X::FscMode, fsc_mode, TX_FSC_CONTEXTS)?, checked_context(A::TxDoPartition, X::IsInter, is_inter, TX_IS_INTER_CONTEXTS)?);
                    selected_cdf_row!(self.tx_do_partition()[f][i], txfm_split_group, A::TxDoPartition, X::TxfmSplitGroup)
                }
                S::Tx2Or3PartitionType { fsc_mode, is_inter, ctx } => {
                    let (f, i) = (checked_context(A::Tx2Or3PartitionType, X::FscMode, fsc_mode, TX_FSC_CONTEXTS)?, checked_context(A::Tx2Or3PartitionType, X::IsInter, is_inter, TX_IS_INTER_CONTEXTS)?);
                    selected_cdf_row!(self.tx_2or3_partition_type()[f][i], ctx, A::Tx2Or3PartitionType, X::Ctx)
                }
                S::TxPartitionType { fsc_mode, is_inter, ctx, reduced } => {
                    let a = tx_partition_type_array(reduced);
                    let (f, i) = (checked_context(a, X::FscMode, fsc_mode, TX_FSC_CONTEXTS)?, checked_context(a, X::IsInter, is_inter, TX_IS_INTER_CONTEXTS)?);
                    selected_cdf_row!(if reduced { self.tx_partition_type_reduced() } else { self.tx_partition_type() }[f][i], ctx, a, X::Ctx)
                }
                S::CdefIndexMinus1 { strengths } => Ok(match strengths {
                    3 => self.cdef_index_minus1_with3().as_mut_slice(), 4 => self.cdef_index_minus1_with4().as_mut_slice(),
                    5 => self.cdef_index_minus1_with5().as_mut_slice(), 6 => self.cdef_index_minus1_with6().as_mut_slice(),
                    7 => self.cdef_index_minus1_with7().as_mut_slice(), MAX_CDEF_STRENGTH_SETS => self.cdef_index_minus1_with8().as_mut_slice(),
                    actual => return Err(TileCdfError::selector_out_of_range(A::CdefIndexMinus1, X::Strengths, actual, MAX_CDEF_STRENGTH_SETS + 1)),
                }),
                S::SegmentId { ctx, ext } => selected_cdf_row!(if ext { self.segment_id_ext() } else { self.segment_id() }, ctx, A::SegmentId, X::Ctx),
                sel => self.block.row_mut(sel),
            }
        }
    }
}

#[cfg(test)]
mod tests;
