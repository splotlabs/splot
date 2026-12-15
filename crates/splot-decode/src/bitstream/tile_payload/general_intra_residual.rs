// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! General intra transform-block coefficient decode.

use core::cell::Cell;
use core::cmp::Ordering;
use core::marker::PhantomData;
use core::ops::{Deref, Range};
use std::{cell::RefCell, sync::Arc};

use splot_core::Error as CoreError;
use splot_core::symbol::SymbolDecoder;
use splot_core::tables::conversion::{
    MD_IDX_TO_TYPE, MODE_TO_ANGLE, NUM_4X4_BLOCKS_HIGH, NUM_4X4_BLOCKS_WIDE, SIZE_CLASS,
    SIZE_TO_TX_PART_GROUP_LOOKUP, SIZE_TO_TX_TYPE_GROUP_VERT_AND_HORZ,
    SIZE_TO_TX_TYPE_GROUP_VERT_OR_HORZ, TX_HEIGHT, TX_SIZE_SQR, TX_SIZE_SQR_UP, TX_WIDTH,
};
use splot_recon::{
    BitDepth, DequantBlockParams, DpcmDirection, InverseTransform2dOuter, PlaneId, QM_OFFSET,
    QmDequant, QmFrameLevels, QmUserPlane, QuantizerDeltas, ReconError, TransformClass,
    ac_quantizer, dc_quantizer, tx_size_index,
};

use super::cdf::block_context::{IntraYMode, txb_skip_ctx_luma, v_txb_skip_ctx};
use super::cdf::block_read::{BlockSymbolTraceReadError, read_row, row_at};
use super::cdf::{BlockCdfRows, TileCdfSelector as S};
use super::coeff_loop::fsc_block::{CoeffFscBranchError, decode_fsc_transform_block};
use super::coeff_loop::ordinary_pass::CoeffOrdinaryBranchError;
use super::coeff_loop::ordinary_pass::geometry::{
    CoeffOrdinaryBranchModeToTxfmBaseConfig, CoeffOrdinaryBranchTxSetBaseConfig,
    CoeffOrdinaryTxSizeGeometryConfig, lossless_plane_tx_type, read_lossless_inter_plane_tx_type,
    resolve_mode_to_txfm_plane_tx_type,
};
use super::coeff_loop::transform_block::{
    CoeffTransformBlockInput, decode_ordinary_transform_block, scan_extent,
};
use super::coeff_loop::{
    CoeffLoopContextError, TX_GEOMETRY, TxGeometry, read_nonzero_coeff_block_start,
};
use super::coeff_state::{
    CUL_LEVEL_MASK, CoeffBlockLines, TileCoeffContextState, TileCoeffStateError,
};
use super::{BlockSize, DecodeTileWorkUnit, TileCdfSubset, TileCoeffFrameFacts};

#[cfg(feature = "block-evidence")]
macro_rules! residual_capture_path {
    ($n:expr, $i:expr) => {
        $i
    };
}
#[cfg(not(feature = "block-evidence"))]
macro_rules! residual_capture_path {
    ($n:expr, $i:expr) => {
        $n
    };
}
macro_rules! usize_consts {
    ($($(#[$m:meta])* $vis:vis $n:ident = $v:expr;)*) => { $($(#[$m])* $vis const $n: usize = $v;)* };
}

pub mod cctx;
mod luma_transform_partition;
pub mod reconstruct;

pub(crate) use cctx::add_cctx_pair_residual_in_place_with;
#[cfg(test)]
pub(crate) use cctx::reconstruct_general_intra_chroma_cctx_pair_with_predictions;
pub use luma_transform_partition::{LumaTransformPartitionContext, LumaTransformPartitionUnits};
#[cfg(test)]
pub(crate) use reconstruct::reconstruct_general_intra_coeff_block_rect_with_prediction_into;
pub(crate) use reconstruct::{
    add_general_intra_coeff_block_residual_in_place_with,
    reconstruct_general_intra_coeff_block_rect_into_frame_with,
    reconstruct_general_intra_coeff_block_rect_with_prediction_into_with,
    reconstruct_inter_coeff_block_residual_rect_into_with,
};

type Res<T> = Result<T, GeneralIntraResidualError>;
use GeneralIntraResidualError as E;

usize_consts! {
    TX_4X4 = 0; TX_8X8 = 1; #[cfg(test)] TX_16X16 = 2; TX_32X32 = 3;
    #[cfg(test)] TX_64X64 = 4; #[cfg(test)] TX_8X4 = 6; #[cfg(test)] TX_8X16 = 7;
    IST_4X4_HEIGHT = 8; IST_8X8_HEIGHT_RED = 20; IST_8X8_HEIGHT = 32;
    DCT_DCT = 0; ADST_DCT = 1; DCT_ADST = 2; ADST_ADST = 3;
    FLIPADST_DCT = 4; DCT_FLIPADST = 5; FLIPADST_FLIPADST = 6;
    ADST_FLIPADST = 7; FLIPADST_ADST = 8; IDTX = 9;
    V_DCT = 10; H_DCT = 11; V_ADST = 12; H_ADST = 13; V_FLIPADST = 14; H_FLIPADST = 15;
    NUM_CUSTOM_QMS = 15; H_PRED = 2; D45_PRED = 3; D157_PRED = 6; D203_PRED = 7;
    D67_PRED = 8; SMOOTH_H_PRED = 11; BLOCK_4X4 = 0; MI_SIZE = 4;
    TX_SET_DCTONLY = 0; pub TX_SET_WIDE_64 = 1; pub TX_SET_HIGH_64 = 2;
    pub TX_SET_WIDE_32 = 3; pub TX_SET_HIGH_32 = 4; TX_SET_INTRA_1 = 5;
    pub TX_SET_INTRA_2 = 6; TX_SET_INTER_1 = 5; TX_SET_INTER_2 = 6;
    TX_SET_DCT_IDTX = 7; TX_SET_DCT_IDTX_IDDCT = 8;
    INTER_TX_TYPE_INDEX_COUNT = 8; pub IST_DIR_SIZE = 7; IST_REDUCE_SET_SIZE_ADST_ADST = 4;
    MAX_ADJUSTED_COEFFS = 32 * 32; MAX_ORIGINAL_SAMPLES = 64 * 64;
}
const ANGLE_STEP: i32 = 3;
const MRL_INDEX_TO_DELTA: [i32; 4] = [0, 1, -1, 0];
const WAIP_WH_RATIO_THRESHOLDS: [(usize, i32); 4] = [(2, 61), (4, 73), (8, 82), (16, 86)];
pub const ZERO_QUANTIZER_DELTAS: QuantizerDeltas = QuantizerDeltas {
    y_dc: 0,
    u_dc: 0,
    v_dc: 0,
    u_ac: 0,
    v_ac: 0,
};

pub type FrameUserQmLevels = Arc<[Option<FrameUserQmLevel>; NUM_CUSTOM_QMS]>;

pub_structs! {
    #[derive(Clone, Debug)]
    pub struct FrameUserQmLevel { pub transforms: [[Option<QmUserPlane>; 3]; 3] }
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub struct TransformToolResidualPolicy { pub(crate) luma: Option<LumaTransformTypeContext> }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct IntraIstSyntax { pub sec_tx_type: u8, pub most_probable_stx_set: Option<u8> }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct LumaTransformPartitionRecord { pub x: usize, pub y: usize, pub tx_size: usize, pub middle: bool }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct LongTxSetShape { wide_or_high: usize, pub long_side_dct_is_forced: bool }
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct PositionedLumaCoeffBlock {
        pub(crate) x: u32, pub(crate) y: u32, pub(crate) tx_size: u8,
        pub(crate) middle: bool, pub(crate) coeffs: LumaCoeffBlock,
    }
    /// One transform block's parsed coefficients as a span of its row's arena.
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct LumaCoeffBlock {
        pub quant_start: u32, pub quant_len: u16, pub eob: u16, pub zero_tail: u16,
        pub plane_tx_type: u8, pub cctx_type: Option<u8>, pub intra_ist: Option<IntraIstSyntax>,
        pub scan_order: bool, #[cfg(feature = "block-evidence")] pub coding: CoefficientCoding,
        pub use_tcq: bool, pub lossless: bool,
    }
    /// One transform block of a plane residual (§ 5.20.7.27) at plane sample `(x, y)`.
    #[derive(Clone, Copy, Debug)]
    pub struct PlaneCoeffBlock {
        pub(crate) plane: usize, pub(crate) tx_size: usize, pub(crate) x: usize, pub(crate) y: usize,
        pub(crate) tx_fills_block: bool, pub(crate) eob_u_nonzero: bool, pub(crate) uv_mode: usize,
        pub(crate) angle_delta_uv: i32, pub(crate) chroma_inter_tx_type: usize,
        pub(crate) is_inter: bool, pub(crate) fsc_mode: bool, pub(crate) txb_skip_fsc_mode: bool,
        pub(crate) cctx_allowed: bool, pub(crate) policy: TransformToolResidualPolicy,
        pub(crate) segment_lossless: Option<bool>,
    }
    #[derive(Clone, Debug)]
    pub struct FrameQuantizerSnapshot {
        deltas: QuantizerDeltas, qm: Option<QmFrameLevels>, user_qm: Option<FrameUserQmLevels>,
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct LumaTransformTypeContext {
        y_mode: IntraYMode, angle_delta_y: i8, mrl_index: u8, dpcm: Option<DpcmDirection>,
    }
    /// A parsed block paired with the arena holding its coefficients.
    #[derive(Clone, Copy, Debug)]
    pub struct CoeffBlock<'a> { block: &'a LumaCoeffBlock, pub(crate) quant: &'a [i32] }
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    struct TransformToolResidualMetadata {
        intra_ist: Option<IntraIstSyntax>, luma_tx_type: usize, cctx_type: Option<usize>,
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    struct TransformToolResidualInput<'f> {
        frame_facts: &'f TileCoeffFrameFacts, plane: usize, tx_size: usize, tx_set: usize,
        is_inter: bool, lossless: bool, fsc_mode: bool, eob: usize, cctx_allowed: bool,
        luma_transform_type_context: Option<LumaTransformTypeContext>,
    }
    #[derive(Clone, Debug, Default)]
    struct FrameQuantizerCache {
        active: bool, deltas: QuantizerDeltas, qm: Option<QmFrameLevels>,
        segment_id: usize, user_qm: Option<FrameUserQmLevels>, cache: [[u32; 3]; 3],
    }
    pub struct ResidualScratch {
        dequant: [i32; MAX_ADJUSTED_COEFFS], dequant_pair: [i32; MAX_ADJUSTED_COEFFS],
        residual: [i32; MAX_ORIGINAL_SAMPLES], transform: splot_recon::InverseTransformAddScratch,
        quantizers: FrameQuantizerCache,
    }
}

error_enums! {
    /// AV2 § 6.19.6.3 Table 6.23 `TX_PARTITION_*` values.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum LumaTxPartition { None, Split, Horz, Vert, Horz4, Vert4, Horz5, Vert5 }
    #[cfg(feature = "block-evidence")]
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum CoefficientCoding { Ordinary, ForwardSkip, HiddenDcParity }
    #[derive(Debug, thiserror::Error)]
    pub enum GeneralIntraResidualError {
        #[error("transform block coefficient span lies outside its row arena")]
        CoeffSpanOutOfRange,
        #[error("general intra luma coefficient context state failed: {source}")]
        CoeffContextState { source: TileCoeffStateError },
        #[error("general intra luma staged nonzero EOB read failed: {source}")]
        NonZeroStart { source: CoeffLoopContextError },
        #[error("general intra luma staged nonzero coefficient pass failed: {source}")]
        StagedNonZeroPass { source: CoeffOrdinaryBranchError },
        #[error("general intra luma staged FSC coefficient pass failed: {source}")]
        StagedFscPass { source: CoeffFscBranchError },
        #[error("general intra luma transform partition symbol read failed: {source}")]
        TransformPartitionRead { source: BlockSymbolTraceReadError },
        #[error("general intra luma transform partition table {table} has invalid index {index}")]
        TransformPartitionGeometry { table: &'static str, index: usize },
        #[error("general intra luma transform partition produced invalid dimensions {width}x{height}")]
        InvalidTransformPartitionDimensions { width: usize, height: usize },
        #[error("general intra luma transform_type symbol read failed: {source}")]
        TransformTypeRead { source: BlockSymbolTraceReadError },
        #[error("general intra luma palette token symbol read failed: {source}")]
        PaletteSymbolRead { source: BlockSymbolTraceReadError },
        #[error("general intra luma palette token literal read failed for {reason}: {source}")]
        PaletteLiteral { reason: &'static str, source: CoreError },
        #[error("general intra luma palette identity-row copy is invalid on the first row")]
        PaletteInvalidIdentityRow,
        #[error("general intra luma palette color index {color_index} is outside palette size {palette_size}")]
        PaletteColorIndex { color_index: usize, palette_size: usize },
        #[error("general intra reconstruction state is invalid: {context}")]
        InvalidReconstructionState { context: &'static str },
        #[error("general intra luma reconstruction expected {expected} quant entries, got {actual}")]
        QuantLength { expected: usize, actual: usize },
        #[error("general intra reconstruction expected {expected} prediction samples, got {actual}")]
        PredictionLength { expected: usize, actual: usize },
        #[error("general intra luma reconstruction failed: {source}")]
        Reconstruct { #[from] source: ReconError },
        #[error("general intra directional edge state is invalid")]
        InvalidDirectionalEdgeState,
    }
}

pub_structs! {
    struct FrameQuantizerTls {
        deltas: Cell<QuantizerDeltas>, qm: Cell<Option<QmFrameLevels>>,
        segment_id: Cell<usize>, cache: [Cell<[u32; 3]>; 3],
    }
}
impl FrameQuantizerTls {
    const fn new() -> Self {
        Self {
            deltas: Cell::new(ZERO_QUANTIZER_DELTAS),
            qm: Cell::new(None),
            segment_id: Cell::new(0),
            cache: [const { Cell::new([0; 3]) }; 3],
        }
    }
    fn clear_cache(&self) {
        self.cache.iter().for_each(|s| s.set([0; 3]));
    }
}
thread_local! {
    static FRAME_QUANTIZER_TLS: FrameQuantizerTls = const { FrameQuantizerTls::new() };
    static FRAME_USER_QM: RefCell<Option<FrameUserQmLevels>> = const { RefCell::new(None) };
    static RESIDUAL_SCRATCH: Cell<Option<Box<ResidualScratch>>> = const { Cell::new(None) };
}

macro_rules! frame_cell_scope {
    ($name:ident, $field:ident, $value:ty $(, clear_cache: $clear:tt)?) => {
        pub struct $name($value, PhantomData<*const ()>);
        impl $name {
            #[inline]
            pub fn install(value: $value) -> Self {
                FRAME_QUANTIZER_TLS.with(|tls| { $( let _ = $clear; tls.clear_cache(); )? Self(tls.$field.replace(value), PhantomData) })
            }
        }
        impl Drop for $name {
            #[inline]
            fn drop(&mut self) {
                FRAME_QUANTIZER_TLS.with(|tls| { $( let _ = $clear; tls.clear_cache(); )? tls.$field.set(self.0); });
            }
        }
    };
}
frame_cell_scope!(FrameQmScope, qm, Option<QmFrameLevels>);
frame_cell_scope!(FrameQmSegmentScope, segment_id, usize);
frame_cell_scope!(FrameQuantizerDeltasScope, deltas, QuantizerDeltas, clear_cache: true);

pub struct FrameUserQmScope(Option<FrameUserQmLevels>, PhantomData<*const ()>);
impl FrameUserQmScope {
    crate_getters! { pub fn install(levels: Option<FrameUserQmLevels>) -> Self => Self(FRAME_USER_QM.with(|c| c.replace(levels)), PhantomData); }
}
impl Drop for FrameUserQmScope {
    fn drop(&mut self) {
        let _ = FRAME_USER_QM.with(|c| c.replace(self.0.take()));
    }
}

crate_getters! {
    const fn plane_index(plane: PlaneId) -> usize => match plane { PlaneId::Y => 0, PlaneId::U => 1, PlaneId::V => 2 };
    #[cfg(feature = "block-evidence")]
    pub fn evidence_dequant_params(qindex: u32, plane: PlaneId, (w, h): (usize, usize), tx: usize, use_tcq: bool, bd: BitDepth) -> Res<DequantBlockParams> => reconstruct::reconstruct_block_setup(None, (w * h, qindex, plane, bd), (w.ilog2(), h.ilog2(), tx), (use_tcq, false, false, None)).map(|s| s.params);
    pub fn luma_partition_record_fills_block(fills: bool, count: usize, rec: LumaTransformPartitionRecord, sx: usize, sy: usize) -> bool => fills && count == 1 && rec.x == sx && rec.y == sy;
    pub fn luma_transform_record_starts_in_frame(rec: &LumaTransformPartitionRecord, fw: usize, fh: usize) -> bool => rec.x < fw && rec.y < fh;
    pub fn luma_transform_records_for_partition(sx: usize, sy: usize, tx: usize, part: LumaTxPartition) -> Res<LumaTransformPartitionUnits> => LumaTransformPartitionUnits::new(sx & !(MI_SIZE - 1), sy & !(MI_SIZE - 1), tx, part);
    pub fn block_size_table_usize(table: &[i32], name: &'static str, index: usize) -> Res<usize> => table.get(index).and_then(|&v| usize::try_from(v).ok()).ok_or(E::TransformPartitionGeometry { table: name, index });
    fn plane_coeff_tx_size(block: &PlaneCoeffBlock, lossless: bool) -> usize => if lossless && !block.is_inter && !block.fsc_mode { TX_4X4 } else { block.tx_size };
    pub const fn is_cctx_geometry_allowed(is_420: bool, w: usize, h: usize) -> bool => is_420 || w < 32 || h < 32;
    fn inter_ist_can_read_sec_tx(tx_size: usize, eob: usize) -> Res<bool> {
        let tx = TX_GEOMETRY.get(tx_size).ok_or_else(|| invalid_reconstruction_state_error("transform size"))?;
        Ok(tx.width >= 16 && tx.height >= 16 && eob <= IST_8X8_HEIGHT)
    }
    fn most_probable_stx_uses_adst(tx_size: usize, luma_tx: usize) -> Res<bool> { let (tw, th) = tx_size_dimensions(tx_size)?; Ok(luma_tx == ADST_ADST && tw >= 8 && th >= 8) }
    pub fn ist_eob_limit(tx_size: usize, tx_type: usize) -> Res<usize> {
        let (tw, th) = tx_size_dimensions(tx_size)?;
        Ok(if tw < 8 || th < 8 { IST_4X4_HEIGHT } else if tx_size == TX_8X8 || tx_type == ADST_ADST { IST_8X8_HEIGHT_RED } else { IST_8X8_HEIGHT })
    }
    pub const fn long_tx_set_shape(tx_set: usize) -> LongTxSetShape => LongTxSetShape { wide_or_high: matches!(tx_set, TX_SET_HIGH_64 | TX_SET_HIGH_32) as usize, long_side_dct_is_forced: matches!(tx_set, TX_SET_WIDE_64 | TX_SET_HIGH_64) };
    fn read_long_side_dct_symbol(rows: &mut BlockCdfRows, symbols: &mut SymbolDecoder<'_>, shape: LongTxSetShape, is_inter: usize) -> usize => if shape.long_side_dct_is_forced { 1 } else { read_row(symbols, row_at(rows.is_long_side_dct(), is_inter)) };
    pub const fn long_tx_type_from_index(shape: LongTxSetShape, is_long_dct: usize, tx_type: usize) -> usize => TX_TYPE_INV_LONG[(is_long_dct != 0) as usize][(shape.wide_or_high != 0) as usize][if tx_type < 3 { tx_type } else { 3 }];
    fn tx_size_table_usize(table: &[i32], name: &'static str, tx_size: usize) -> Res<usize> => usize::try_from(*table.get(tx_size).ok_or_else(|| invalid_reconstruction_state_error("transform size"))?).map_err(|_| invalid_reconstruction_state_error(name));
    fn tx_size_dimensions(tx_size: usize) -> Res<(usize, usize)> => Ok((tx_size_table_usize(&TX_WIDTH, "Tx_Width", tx_size)?, tx_size_table_usize(&TX_HEIGHT, "Tx_Height", tx_size)?));
    #[cfg(test)]
    pub fn tx_size_from_dimensions(w: usize, h: usize) -> Option<usize> => (w.is_power_of_two() && h.is_power_of_two()).then(|| tx_size_index(w.trailing_zeros(), h.trailing_zeros()).ok()).flatten();
    const fn invalid_reconstruction_state_error(context: &'static str) -> E => E::InvalidReconstructionState { context };
    pub fn intra_chroma_plane_tx_type(plane: usize, tx_size: usize, uv_mode: usize, angle_delta_uv: i32, chroma_dct: bool) -> Res<usize> => chroma_plane_tx_type(plane, tx_size, false, uv_mode, angle_delta_uv, DCT_DCT, chroma_dct);
    pub fn inter_chroma_plane_tx_type(plane: usize, tx_size: usize, chroma_inter_tx: usize, chroma_dct: bool) -> Res<usize> => chroma_plane_tx_type(plane, tx_size, true, 0, 0, chroma_inter_tx, chroma_dct);
    pub fn txb_skip_tx_size_ctx(tx_size: usize) -> usize => TX_GEOMETRY.get(tx_size).map_or(0, |tx| usize::from(tx.size_ctx));
}

#[inline]
fn cached_quantizer_lookup(
    slot: &mut [u32; 3],
    plane: PlaneId,
    qindex: u32,
    bit_depth: BitDepth,
    deltas: impl FnOnce() -> QuantizerDeltas,
) -> (u32, u32) {
    let key = qindex.wrapping_add(1) & 0xFF_FFFF | u32::from(bit_depth.bits()) << 24;
    if slot[0] == key && qindex < 0xFF_FFFF {
        return (slot[1], slot[2]);
    }
    let deltas = deltas();
    let (dc, ac) = (
        dc_quantizer(plane, qindex, deltas, bit_depth),
        ac_quantizer(plane, qindex, deltas, bit_depth),
    );
    *slot = [key, dc, ac];
    (dc, ac)
}

#[inline]
pub(super) fn current_quantizers(plane: PlaneId, qindex: u32, bit_depth: BitDepth) -> (u32, u32) {
    FRAME_QUANTIZER_TLS.with(|tls| {
        let cell = &tls.cache[plane_index(plane)];
        let mut slot = cell.get();
        let res = cached_quantizer_lookup(&mut slot, plane, qindex, bit_depth, || tls.deltas.get());
        cell.set(slot);
        res
    })
}

impl FrameQuantizerSnapshot {
    crate_getters! {
        pub(crate) fn capture() -> Self {
            let (deltas, qm) = FRAME_QUANTIZER_TLS.with(|t| (t.deltas.get(), t.qm.get()));
            Self { deltas, qm, user_qm: FRAME_USER_QM.with(|c| c.borrow().clone()) }
        }
        pub(crate) fn install_frame(&self) -> (FrameQuantizerDeltasScope, FrameQmScope, FrameUserQmScope) => (
            FrameQuantizerDeltasScope::install(self.deltas), FrameQmScope::install(self.qm), FrameUserQmScope::install(self.user_qm.clone()),
        );
    }
}

#[inline]
fn select_qm_level(
    levels: QmFrameLevels,
    segment_id: usize,
    plane_id: PlaneId,
    tx: usize,
    tw: usize,
    th: usize,
) -> Option<(usize, usize)> {
    if tx >= IDTX {
        return None;
    }
    let pi = plane_index(plane_id);
    let lvl = usize::from(if tw > 8 || th > 8 {
        levels.levels_gt8[pi]
    } else {
        levels
            .levels_le8
            .get(segment_id)
            .map_or(NUM_CUSTOM_QMS as u8, |l| l[pi])
    });
    (lvl < NUM_CUSTOM_QMS).then_some((lvl, pi))
}

#[inline]
fn build_qm_dequant(
    seg_level: usize,
    pi: usize,
    tw: usize,
    th: usize,
    lw: u32,
    lh: u32,
    user_qm: Option<&FrameUserQmLevels>,
) -> Option<QmDequant> {
    let qm_offset = usize::try_from(*QM_OFFSET.get(tx_size_index(lw, lh).ok()?)?).ok()?;
    let transform = match tw.cmp(&th) {
        Ordering::Less => 2,
        Ordering::Greater => 1,
        Ordering::Equal => 0,
    };
    let user = (tw <= 8 && th <= 8)
        .then(|| user_qm?[seg_level].as_ref()?.transforms[transform][pi].clone())
        .flatten();
    Some(QmDequant {
        seg_level,
        plane_is_chroma: pi != 0,
        qm_offset,
        user,
    })
}

#[inline]
fn block_qm_level(plane_id: PlaneId, tx: usize, tw: usize, th: usize) -> Option<(usize, usize)> {
    FRAME_QUANTIZER_TLS
        .with(|tls| select_qm_level(tls.qm.get()?, tls.segment_id.get(), plane_id, tx, tw, th))
}

#[inline]
fn resolve_block_qm(
    plane_id: PlaneId,
    tx: usize,
    tw: usize,
    th: usize,
    lw: u32,
    lh: u32,
) -> Option<QmDequant> {
    let (seg_level, pi) = block_qm_level(plane_id, tx, tw, th)?;
    if tw <= 8 && th <= 8 {
        FRAME_USER_QM.with(|c| build_qm_dequant(seg_level, pi, tw, th, lw, lh, c.borrow().as_ref()))
    } else {
        build_qm_dequant(seg_level, pi, tw, th, lw, lh, None)
    }
}

impl ResidualScratch {
    crate_getters! {
        pub(crate) fn boxed() -> Box<Self> => Box::new(Self {
            dequant: [0; MAX_ADJUSTED_COEFFS], dequant_pair: [0; MAX_ADJUSTED_COEFFS],
            residual: [0; MAX_ORIGINAL_SAMPLES], transform: [[0; MAX_ADJUSTED_COEFFS]; 2],
            quantizers: FrameQuantizerCache::default(),
        });
        pub(crate) fn quantizer_cache_active(&self) -> bool => self.quantizers.active;
        pub(crate) fn set_segment_id(&mut self, segment_id: usize) { self.quantizers.segment_id = segment_id; }
        pub(crate) fn sync_from_tls(&mut self) {
            let (deltas, qm) = FRAME_QUANTIZER_TLS.with(|t| (t.deltas.get(), t.qm.get()));
            let user_qm = qm.is_some().then(|| FRAME_USER_QM.with(|c| c.borrow().clone())).flatten();
            self.quantizers = FrameQuantizerCache { active: true, deltas, qm, segment_id: 0, user_qm, cache: [[0; 3]; 3] };
        }
        pub(super) fn quantizers(&mut self, plane: PlaneId, qindex: u32, bit_depth: BitDepth) -> (u32, u32) {
            if !self.quantizers.active { return current_quantizers(plane, qindex, bit_depth); }
            let deltas = self.quantizers.deltas;
            cached_quantizer_lookup(&mut self.quantizers.cache[plane_index(plane)], plane, qindex, bit_depth, || deltas)
        }
        pub(super) fn block_qm_level(&self, plane_id: PlaneId, tx: usize, tw: usize, th: usize) -> Option<(usize, usize)> =>
            if !self.quantizers.active { block_qm_level(plane_id, tx, tw, th) }
            else { select_qm_level(self.quantizers.qm?, self.quantizers.segment_id, plane_id, tx, tw, th) };
        pub(super) fn resolve_block_qm(&self, plane_id: PlaneId, tx: usize, tw: usize, th: usize, lw: u32, lh: u32) -> Option<QmDequant> {
            if !self.quantizers.active { return resolve_block_qm(plane_id, tx, tw, th, lw, lh); }
            let (seg_level, pi) = self.block_qm_level(plane_id, tx, tw, th)?;
            build_qm_dequant(seg_level, pi, tw, th, lw, lh, self.quantizers.user_qm.as_ref())
        }
    }
}

impl LumaTxPartition {
    /// Maps a `TxPartitionType` symbol (every type except `None`).
    pub const fn from_partition_type_symbol(symbol: u8) -> Self {
        const P: [LumaTxPartition; 7] = [
            LumaTxPartition::Split,
            LumaTxPartition::Horz,
            LumaTxPartition::Vert,
            LumaTxPartition::Horz4,
            LumaTxPartition::Vert4,
            LumaTxPartition::Horz5,
            LumaTxPartition::Vert5,
        ];
        P[if (symbol as usize) < 6 {
            symbol as usize
        } else {
            6
        }]
    }
}

#[rustfmt::skip]
const TX_TYPE_INV_LONG: [[[usize; 4]; 2]; 2] = [
    [[V_DCT, V_ADST, V_FLIPADST, IDTX], [H_DCT, H_ADST, H_FLIPADST, IDTX]],
    [[DCT_DCT, ADST_DCT, FLIPADST_DCT, H_DCT], [DCT_DCT, DCT_ADST, DCT_FLIPADST, V_DCT]],
];
#[rustfmt::skip]
const TX_TYPE_INTER_INV_SET1: [usize; 16] = [
    IDTX, V_DCT, H_DCT, V_ADST, H_ADST, V_FLIPADST, H_FLIPADST, DCT_DCT,
    ADST_DCT, DCT_ADST, FLIPADST_DCT, DCT_FLIPADST, ADST_ADST, FLIPADST_FLIPADST, ADST_FLIPADST, FLIPADST_ADST,
];
#[rustfmt::skip]
const TX_TYPE_INTER_INV_SET2: [usize; 12] = [
    IDTX, V_DCT, H_DCT, DCT_DCT, ADST_DCT, DCT_ADST, FLIPADST_DCT, DCT_FLIPADST,
    ADST_ADST, FLIPADST_FLIPADST, ADST_FLIPADST, FLIPADST_ADST,
];
const TX_TYPE_INTER_INV_SET3: [usize; 2] = [IDTX, DCT_DCT];
const TX_TYPE_INTER_INV_SET4: [usize; 4] = [DCT_DCT, V_DCT, H_DCT, IDTX];
#[rustfmt::skip]
const INV_MOST_PROBABLE_STX_MAPPING: [[u8; IST_DIR_SIZE]; 12] = [
    [6, 1, 0, 5, 4, 3, 2], [1, 6, 0, 4, 2, 5, 3], [1, 6, 0, 4, 2, 5, 3], [2, 6, 0, 5, 1, 4, 3],
    [3, 4, 6, 1, 0, 2, 5], [4, 1, 3, 6, 0, 5, 2], [4, 1, 3, 6, 0, 5, 2], [5, 0, 6, 2, 1, 4, 3],
    [5, 0, 6, 2, 1, 4, 3], [6, 1, 0, 5, 4, 3, 2], [1, 6, 0, 4, 2, 5, 3], [1, 6, 0, 4, 2, 5, 3],
];
#[rustfmt::skip]
const INV_MOST_PROBABLE_STX_MAPPING_ADST: [[u8; IST_REDUCE_SET_SIZE_ADST_ADST]; 12] = [
    [3, 1, 0, 2], [1, 3, 0, 2], [1, 3, 0, 2], [1, 3, 0, 2], [0, 2, 3, 1], [2, 1, 0, 3],
    [2, 1, 0, 3], [1, 0, 3, 2], [1, 0, 3, 2], [3, 1, 0, 2], [1, 3, 0, 2], [1, 3, 0, 2],
];

impl LumaTransformTypeContext {
    crate_getters! {
        #[must_use] pub(crate) const fn new(y_mode: IntraYMode, angle_delta_y: i8) -> Self => Self::with_mrl_indices(y_mode, angle_delta_y, 0, None);
        #[must_use] pub(crate) const fn with_mrl_indices(y_mode: IntraYMode, angle_delta_y: i8, mrl_index: u8, dpcm: Option<DpcmDirection>) -> Self => Self { y_mode, angle_delta_y, mrl_index, dpcm };
        #[must_use] pub(crate) const fn mrl_index(self) -> u8 => self.mrl_index;
        #[must_use] pub(crate) const fn angle_delta_y(self) -> i8 => self.angle_delta_y;
    }
    pub_getters! { "Luma intra prediction mode." #[must_use] const fn y_mode(self) -> IntraYMode => self.y_mode; }
}

impl LumaCoeffBlock {
    /// A block with no coefficients of its own.
    pub const fn empty(plane_tx_type: usize, lossless: bool) -> Self {
        Self {
            quant_start: 0,
            quant_len: 0,
            eob: 0,
            zero_tail: 0,
            plane_tx_type: plane_tx_type as u8,
            cctx_type: None,
            intra_ist: None,
            scan_order: false,
            #[cfg(feature = "block-evidence")]
            coding: CoefficientCoding::Ordinary,
            use_tcq: false,
            lossless,
        }
    }
    crate_getters! {
        pub(crate) const fn eob(&self) -> usize => self.eob as usize;
        pub(crate) const fn plane_tx_type(&self) -> usize => self.plane_tx_type as usize;
        pub(crate) fn cctx_type(&self) -> Option<usize> => self.cctx_type.map(usize::from);
        pub(crate) fn quant_range(&self) -> Range<usize> { let s = self.quant_start as usize; s..s + usize::from(self.quant_len) }
        pub(crate) fn with_span(mut self, span: Range<usize>, dense_len: usize) -> Option<Self> {
            self.quant_start = u32::try_from(span.start).ok()?;
            self.quant_len = u16::try_from(span.len()).ok()?;
            self.zero_tail = u16::try_from(dense_len.checked_sub(span.len())?).ok()?;
            Some(self)
        }
    }
    #[cfg(test)]
    pub(crate) fn with_coeffs(self, arena: &mut Vec<i32>, quant: &[i32]) -> Self {
        let (start, end) = (
            arena.len(),
            quant.iter().rposition(|&v| v != 0).map_or(0, |i| i + 1),
        );
        arena.extend_from_slice(&quant[..end]);
        self.clone()
            .with_span(start..arena.len(), quant.len())
            .unwrap_or(self)
    }
    #[cfg(test)]
    pub(crate) fn view<'a>(&'a self, arena: &'a [i32]) -> CoeffBlock<'a> {
        CoeffBlock {
            block: self,
            quant: arena.get(self.quant_range()).unwrap_or(&[]),
        }
    }
}

impl<'a> CoeffBlock<'a> {
    crate_getters! {
        /// Pairs a block with its coefficients.
        pub fn new(block: &'a LumaCoeffBlock, arena: &'a [i32]) -> Res<Self> => Ok(Self { block, quant: arena.get(block.quant_range()).ok_or(E::CoeffSpanOutOfRange)? });
        fn dense_len(self) -> usize => self.quant.len().saturating_add(usize::from(self.zero_tail));
    }
}
impl Deref for CoeffBlock<'_> {
    type Target = LumaCoeffBlock;
    fn deref(&self) -> &Self::Target {
        self.block
    }
}

impl PositionedLumaCoeffBlock {
    pub fn new(
        x: usize,
        y: usize,
        tx_size: usize,
        middle: bool,
        coeffs: LumaCoeffBlock,
    ) -> Res<Self> {
        let coord = |_| invalid_reconstruction_state_error("transform unit coordinate");
        Ok(Self {
            x: u32::try_from(x).map_err(coord)?,
            y: u32::try_from(y).map_err(coord)?,
            tx_size: u8::try_from(tx_size).map_err(|_| E::TransformPartitionGeometry {
                table: "Tx_Width_Log2",
                index: tx_size,
            })?,
            middle,
            coeffs,
        })
    }
}

pub(crate) fn read_intra_luma_tx_partition(
    wu: &mut DecodeTileWorkUnit,
    symbols: &mut SymbolDecoder<'_>,
    ctx: LumaTransformPartitionContext,
    fsc_mode: bool,
) -> Res<LumaTxPartition> {
    let Some((horz, vert)) = luma_tx_partition_allows(ctx)? else {
        return Ok(LumaTxPartition::None);
    };
    let reduced = wu.coeff_frame_facts().reduced_tx_part_set();
    read_luma_tx_partition_type(
        wu.cdf_mut().tile_cdfs_mut(),
        symbols,
        ctx.block_size().index(),
        fsc_mode,
        false,
        horz,
        vert,
        reduced,
    )
}

#[inline]
pub fn luma_tx_partition_allows(ctx: LumaTransformPartitionContext) -> Res<Option<(bool, bool)>> {
    let mi = ctx.block_size().index();
    if mi == BLOCK_4X4 {
        return Ok(None);
    }
    let bw = block_size_table_usize(&NUM_4X4_BLOCKS_WIDE, "Num_4x4_Blocks_Wide", mi)? * MI_SIZE;
    let bh = block_size_table_usize(&NUM_4X4_BLOCKS_HIGH, "Num_4x4_Blocks_High", mi)? * MI_SIZE;
    if (bw >> 6) > 1 || (bh >> 6) > 1 {
        return Ok(None);
    }
    let (tw, th) = tx_size_dimensions(ctx.max_tx_size())?;
    let (ah, av) = (th > MI_SIZE, tw > MI_SIZE);
    Ok((ah || av).then_some((ah, av)))
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn read_luma_tx_partition_type(
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    mi: usize,
    fsc_mode: bool,
    is_inter: bool,
    allow_horz: bool,
    allow_vert: bool,
    reduced: bool,
) -> Res<LumaTxPartition> {
    let read_p = |c: &mut TileCdfSubset, s: &mut SymbolDecoder<'_>, sel| {
        c.read_block_symbol(sel, s)
            .map_err(|source| E::TransformPartitionRead { source })
    };
    let (fsc, inter) = (usize::from(fsc_mode), usize::from(is_inter));
    let grp = block_size_table_usize(
        &SIZE_TO_TX_PART_GROUP_LOOKUP,
        "Size_To_Tx_Part_Group_Lookup",
        mi,
    )?;
    if read_p(
        cdfs,
        symbols,
        S::TxDoPartition {
            fsc_mode: fsc,
            is_inter: inter,
            txfm_split_group: grp,
        },
    )? == 0
    {
        return Ok(LumaTxPartition::None);
    }
    if allow_horz && allow_vert {
        let ctx = block_size_table_usize(
            &SIZE_TO_TX_TYPE_GROUP_VERT_AND_HORZ,
            "Size_To_Tx_Type_Group_Vert_And_Horz",
            mi,
        )?;
        return Ok(LumaTxPartition::from_partition_type_symbol(read_p(
            cdfs,
            symbols,
            S::TxPartitionType {
                fsc_mode: fsc,
                is_inter: inter,
                ctx,
                reduced,
            },
        )?));
    }
    let vh = block_size_table_usize(
        &SIZE_TO_TX_TYPE_GROUP_VERT_OR_HORZ,
        "Size_To_Tx_Type_Group_Vert_Or_Horz",
        mi,
    )?;
    let split4 = vh > 0
        && !reduced
        && read_p(
            cdfs,
            symbols,
            S::Tx2Or3PartitionType {
                fsc_mode: fsc,
                is_inter: inter,
                ctx: vh - 1,
            },
        )? != 0;
    Ok(match (allow_horz, split4) {
        (true, true) => LumaTxPartition::Horz4,
        (true, false) => LumaTxPartition::Horz,
        (false, true) => LumaTxPartition::Vert4,
        (false, false) => LumaTxPartition::Vert,
    })
}

#[cfg(feature = "block-evidence")]
#[expect(
    clippy::inline_always,
    reason = "measured: the caller's descriptor stays in its frame"
)]
#[inline(always)]
pub(crate) fn decode_general_intra_plane_coeffs_observed(
    wu: &mut DecodeTileWorkUnit,
    symbols: &mut SymbolDecoder<'_>,
    ctx: &mut TileCoeffContextState,
    arena: &mut Vec<i32>,
    block: &PlaneCoeffBlock,
) -> Res<LumaCoeffBlock> {
    let tx_size = plane_coeff_tx_size(block, block.segment_lossless.unwrap_or(false));
    let scoped = wu.entropy_transform.is_some_and(|t| {
        t.plane.index() == block.plane
            && t.coded.x() == block.x
            && t.coded.y() == block.y
            && Some(t.coded.width()) == TX_WIDTH.get(tx_size).map(|&w| w as usize)
            && Some(t.coded.height()) == TX_HEIGHT.get(tx_size).map(|&h| h as usize)
    });
    if scoped {
        symbols.set_entropy_observation_active(true);
    }
    let rec = symbols.observes_entropy();
    if rec {
        let _ = symbols.replace_entropy_scope_tag(Some([
            block.plane as u32,
            block.x as u32,
            block.y as u32,
            tx_size as u32,
        ]));
    }
    let result = decode_general_intra_plane_coeffs(wu, symbols, ctx, arena, block);
    if rec {
        let _ = symbols.replace_entropy_scope_tag(None);
    }
    if scoped {
        symbols.set_entropy_observation_active(false);
    }
    result
}

#[expect(
    clippy::inline_always,
    reason = "measured: the caller's descriptor stays in its frame"
)]
#[inline(always)]
pub(crate) fn decode_general_intra_plane_coeffs(
    wu: &mut DecodeTileWorkUnit,
    symbols: &mut SymbolDecoder<'_>,
    context: &mut TileCoeffContextState,
    arena: &mut Vec<i32>,
    block: &PlaneCoeffBlock,
) -> Res<LumaCoeffBlock> {
    let lossless = block.segment_lossless.unwrap_or(false);
    let tx_size = plane_coeff_tx_size(block, lossless);
    let Some(tx) = TX_GEOMETRY.get(tx_size) else {
        return Err(invalid_reconstruction_state_error("transform size"));
    };
    let lines = context
        .block_lines(
            block.plane,
            [block.x >> 2, block.y >> 2, tx.w4.into(), tx.h4.into()],
        )
        .map_err(|source| E::CoeffContextState { source })?;
    let ctx = txb_skip_ctx(
        context,
        &lines,
        [
            block.tx_fills_block,
            block.eob_u_nonzero,
            block.fsc_mode && wu.coeff_frame_facts().enable_fsc,
        ],
    );
    let cdfs = wu.cdf.tile_cdfs_mut();
    let rows = cdfs.coeff_rows_mut();
    #[cfg(feature = "block-evidence")]
    if symbols.observes_entropy() {
        use splot_core::symbol::EntropySyntax;
        let syn = if block.plane == 2 {
            EntropySyntax::new("all_zero", "v_txb_skip_ctx", [ctx as u16, 0, 0])
        } else {
            let pt = usize::from(block.is_inter || block.txb_skip_fsc_mode);
            EntropySyntax::new(
                "all_zero",
                "plane_type,tx_size_ctx,txb_skip_ctx",
                [pt as u16, u16::from(tx.size_ctx), ctx as u16],
            )
        };
        symbols.annotate_entropy(syn);
    }
    let row = if block.plane == 2 {
        row_at(rows.v_txb_skip(), ctx)
    } else {
        let pt = usize::from(block.is_inter || block.txb_skip_fsc_mode);
        row_at(row_at(row_at(rows.txb_skip(), pt), tx.size_ctx.into()), ctx)
    };
    if read_row(symbols, row) != 0 {
        context.commit_block(&lines, 0, 0);
        return Ok(if lossless {
            const { LumaCoeffBlock::empty(DCT_DCT, true) }
        } else {
            const { LumaCoeffBlock::empty(DCT_DCT, false) }
        });
    }
    decode_nonzero_plane_coeffs(
        cdfs,
        &wu.coeff_frame_facts,
        symbols,
        context,
        arena,
        block,
        (tx, tx_size, block.segment_lossless, &lines),
    )
}

#[expect(clippy::too_many_arguments)]
#[inline]
pub fn txb_skip_selector(
    context: &TileCoeffContextState,
    plane: usize,
    tx_size: usize,
    block: [usize; 4],
    tx_fills_block: bool,
    eob_u_nonzero: bool,
    txb_skip_intra_inter: usize,
    fsc_active: bool,
) -> Result<S, TileCoeffStateError> {
    let lines = context.block_lines(plane, block)?;
    let ctx = txb_skip_ctx(context, &lines, [tx_fills_block, eob_u_nonzero, fsc_active]);
    Ok(if plane == 2 {
        S::VTxbSkip { ctx }
    } else {
        S::TxbSkip {
            plane_type: txb_skip_intra_inter,
            tx_size: txb_skip_tx_size_ctx(tx_size),
            ctx,
        }
    })
}

#[expect(clippy::inline_always, reason = "measured: once per transform block")]
#[inline(always)]
fn txb_skip_ctx(
    context: &TileCoeffContextState,
    lines: &CoeffBlockLines,
    [fills, eob_u, fsc]: [bool; 3],
) -> usize {
    if lines.plane == 0 && (fills || fsc) {
        return txb_skip_ctx_luma(0, 0, fills, fsc);
    }
    let [above_or, left_or] = context.line_or(lines);
    let (above_nz, left_nz) = (above_or != 0, left_or != 0);
    match lines.plane {
        0 => txb_skip_ctx_luma(
            u32::from(above_or & CUL_LEVEL_MASK),
            u32::from(left_or & CUL_LEVEL_MASK),
            false,
            false,
        ),
        2 => v_txb_skip_ctx(above_nz, left_nz, !fills, eob_u),
        _ => usize::from(above_nz) + usize::from(left_nz) + 6,
    }
}

#[inline(never)]
fn decode_nonzero_plane_coeffs(
    cdfs: &mut TileCdfSubset,
    facts: &TileCoeffFrameFacts,
    symbols: &mut SymbolDecoder<'_>,
    context: &mut TileCoeffContextState,
    arena: &mut Vec<i32>,
    block: &PlaneCoeffBlock,
    (tx, tx_size, seg_lossless, lines): (
        &'static TxGeometry,
        usize,
        Option<bool>,
        &CoeffBlockLines,
    ),
) -> Res<LumaCoeffBlock> {
    let (plane, geom) = (
        block.plane,
        CoeffOrdinaryTxSizeGeometryConfig {
            plane: block.plane,
            tx_size,
        },
    );
    let start = read_nonzero_coeff_block_start(cdfs, symbols, tx, plane, block.is_inter)
        .map_err(|source| E::NonZeroStart { source })?;
    let eob = start.eob_read();
    let lossless =
        seg_lossless.ok_or_else(|| invalid_reconstruction_state_error("residual segment id"))?;
    let tx_set = if lossless {
        0
    } else {
        transform_set_from_flags(
            facts.reduced_tx_set,
            facts.enable_chroma_dctonly,
            plane,
            tx_size,
            block.is_inter,
        )?
    };
    let meta = ensure_transform_tool_residual_handoff(
        cdfs,
        symbols,
        TransformToolResidualInput {
            frame_facts: facts,
            plane,
            tx_size,
            tx_set,
            is_inter: block.is_inter,
            lossless,
            fsc_mode: block.fsc_mode || (plane > 0 && block.txb_skip_fsc_mode),
            eob,
            cctx_allowed: block.cctx_allowed,
            luma_transform_type_context: block.policy.luma,
        },
    )?;
    let use_fsc = facts.enable_fsc
        && meta.luma_tx_type == IDTX
        && plane == 0
        && (block.fsc_mode || block.is_inter);
    let mut cfg = staged_transform_tool_lossless_base_config(
        facts,
        plane,
        block.uv_mode,
        block.angle_delta_uv,
        block.chroma_inter_tx_type,
        lossless,
        meta,
    );
    if use_fsc {
        cfg.use_tcq = false;
    }
    let plane_tx_type =
        staged_transform_tool_plane_tx_type(geom, block.is_inter, lossless, tx_set, cfg)?;
    let (start_idx, coeff_count) = (arena.len(), start.coeff_count());
    let scan_order =
        !use_fsc && plane == 0 && meta.intra_ist.is_some_and(|ist| ist.sec_tx_type != 0);
    #[cfg(feature = "block-evidence")]
    let coding;
    if use_fsc {
        arena.resize(start_idx + coeff_count, 0);
        let qend = decode_fsc_transform_block(
            context,
            cdfs,
            symbols,
            &start,
            lines,
            &mut arena[start_idx..],
        );
        arena.truncate(start_idx + qend.as_ref().map_or(0, |&end| end));
        qend.map_err(|source| E::StagedFscPass { source })?;
        #[cfg(feature = "block-evidence")]
        {
            coding = CoefficientCoding::ForwardSkip;
        }
    } else {
        let tx_class = splot_recon::tx_class(plane_tx_type);
        arena.resize(
            start_idx
                + if scan_order {
                    eob
                } else {
                    scan_extent(tx_class, tx, eob)
                },
            0,
        );
        let qend = decode_ordinary_transform_block(
            context,
            cdfs,
            symbols,
            CoeffTransformBlockInput {
                plane,
                start,
                lines,
                tx_class,
                scan_order,
                parity_hiding: cfg.parity_hiding,
                use_tcq: cfg.use_tcq,
                lossless,
            },
            &mut arena[start_idx..],
        );
        #[cfg(feature = "block-evidence")]
        {
            arena.truncate(start_idx + qend.as_ref().map_or(0, |b| b.quant_end));
            let ord = qend.map_err(|source| E::StagedNonZeroPass { source })?;
            coding = if ord.dc_parity_hidden {
                CoefficientCoding::HiddenDcParity
            } else {
                CoefficientCoding::Ordinary
            };
        }
        #[cfg(not(feature = "block-evidence"))]
        {
            arena.truncate(start_idx + qend.as_ref().map_or(0, |&end| end));
            qend.map_err(|source| E::StagedNonZeroPass { source })?;
        }
    }
    LumaCoeffBlock {
        eob: eob as u16,
        intra_ist: meta.intra_ist,
        scan_order,
        cctx_type: meta.cctx_type.map(|c| c as u8),
        use_tcq: cfg.use_tcq,
        #[cfg(feature = "block-evidence")]
        coding,
        ..LumaCoeffBlock::empty(plane_tx_type, lossless)
    }
    .with_span(start_idx..arena.len(), coeff_count)
    .ok_or_else(|| invalid_reconstruction_state_error("coefficient arena span"))
}

fn staged_transform_tool_lossless_base_config(
    facts: &TileCoeffFrameFacts,
    plane: usize,
    uv_mode: usize,
    angle_delta_uv: i32,
    chroma_inter_tx_type: usize,
    lossless: bool,
    meta: TransformToolResidualMetadata,
) -> CoeffOrdinaryBranchTxSetBaseConfig {
    let luma_lossy = !lossless && plane == 0;
    CoeffOrdinaryBranchTxSetBaseConfig {
        enable_chroma_dctonly: facts.enable_chroma_dctonly,
        uv_mode,
        angle_delta_uv,
        luma_tx_type: meta.luma_tx_type,
        chroma_inter_tx_type,
        parity_hiding: facts.allow_parity_hiding && luma_lossy && meta.luma_tx_type != IDTX,
        use_tcq: facts.allow_tcq
            && luma_lossy
            && splot_recon::tx_class(meta.luma_tx_type) == TransformClass::TwoD,
    }
}

#[inline]
fn staged_transform_tool_plane_tx_type(
    geom: CoeffOrdinaryTxSizeGeometryConfig,
    is_inter: bool,
    lossless: bool,
    tx_set: usize,
    b: CoeffOrdinaryBranchTxSetBaseConfig,
) -> Res<usize> {
    if lossless {
        return Ok(lossless_plane_tx_type(geom, is_inter, b));
    }
    let cfg = CoeffOrdinaryBranchModeToTxfmBaseConfig {
        tx_set,
        uv_mode: b.uv_mode,
        angle_delta_uv: b.angle_delta_uv,
        luma_tx_type: b.luma_tx_type,
        chroma_inter_tx_type: b.chroma_inter_tx_type,
        enable_chroma_dctonly: b.enable_chroma_dctonly,
        parity_hiding: b.parity_hiding,
        use_tcq: b.use_tcq,
    };
    resolve_mode_to_txfm_plane_tx_type(geom, is_inter, cfg)
        .map_err(|source| E::StagedNonZeroPass { source })
}

#[expect(clippy::inline_always, reason = "measured: once per nonzero block")]
#[inline(always)]
fn ensure_transform_tool_residual_handoff(
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    input: TransformToolResidualInput<'_>,
) -> Res<TransformToolResidualMetadata> {
    let (facts, plane, tx_size, is_inter, lossless, eob) = (
        input.frame_facts,
        input.plane,
        input.tx_size,
        input.is_inter,
        input.lossless,
        input.eob,
    );
    let mut meta = TransformToolResidualMetadata {
        luma_tx_type: DCT_DCT,
        ..Default::default()
    };
    if plane == 1 && facts.enable_cctx && !lossless && input.cctx_allowed && (is_inter || eob != 1)
    {
        #[cfg(feature = "block-evidence")]
        let tag = symbols
            .observes_entropy()
            .then(|| {
                symbols.annotate_entropy(splot_core::symbol::EntropySyntax::new(
                    "cctx_type",
                    "",
                    [0; 3],
                ));
                symbols.replace_entropy_scope_tag(None)
            })
            .flatten();
        meta.cctx_type = Some(read_row(symbols, cdfs.block_rows_mut().cctx_type()));
        #[cfg(feature = "block-evidence")]
        if tag.is_some() {
            let _ = symbols.replace_entropy_scope_tag(tag);
        }
    }
    if lossless {
        if !is_inter && input.fsc_mode {
            meta.luma_tx_type = IDTX;
        } else if is_inter && plane == 0 {
            meta.luma_tx_type = read_lossless_inter_plane_tx_type(cdfs, symbols, tx_size)
                .map_err(|source| E::TransformTypeRead { source })?;
        }
        return Ok(meta);
    }
    let forced = dct_forced(
        is_inter,
        plane,
        eob,
        facts.enable_chroma_dctonly,
        facts.reduced_tx_set,
        input.tx_set,
    );
    if !is_inter && plane == 0 && input.fsc_mode {
        meta.luma_tx_type = IDTX;
    } else if !(forced || plane > 0) {
        meta.luma_tx_type = if !is_inter && plane == 0 {
            read_active_luma_transform_type(
                cdfs,
                symbols,
                input.luma_transform_type_context,
                tx_size,
                input.tx_set,
            )?
        } else {
            read_active_inter_transform_type(cdfs, symbols, tx_size, input.tx_set, eob)?
        };
    }
    if is_inter
        && plane == 0
        && facts.enable_inter_ist
        && eob > 3
        && meta.luma_tx_type == DCT_DCT
        && inter_ist_can_read_sec_tx(tx_size, eob)?
    {
        let sqr = tx_size_table_usize(&TX_SIZE_SQR, "Tx_Size_Sqr", tx_size)?;
        let sec = read_row(
            symbols,
            row_at(&mut cdfs.block_rows_mut().sec_tx_type()[1], sqr),
        );
        meta.intra_ist = Some(IntraIstSyntax {
            sec_tx_type: sec as u8,
            most_probable_stx_set: None,
        });
    }
    if !is_inter
        && plane == 0
        && facts.enable_intra_ist
        && eob != 1
        && matches!(meta.luma_tx_type, DCT_DCT | ADST_ADST)
        && eob <= ist_eob_limit(tx_size, meta.luma_tx_type)?
    {
        meta.intra_ist = read_intra_ist_sec_tx(
            cdfs,
            symbols,
            input.luma_transform_type_context,
            tx_size,
            meta.luma_tx_type,
        )?;
    }
    Ok(meta)
}

#[expect(
    clippy::inline_always,
    reason = "a predicate on the per-block coefficient path"
)]
#[inline(always)]
pub const fn dct_forced(
    is_inter: bool,
    plane: usize,
    eob: usize,
    chroma_dct: bool,
    reduced: usize,
    tx_set: usize,
) -> bool {
    (!is_inter && plane == 0 && eob == 1)
        || (plane > 0 && chroma_dct)
        || tx_set == TX_SET_DCTONLY
        || (!is_inter && plane == 0 && reduced == 2)
}

fn read_intra_ist_sec_tx(
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    luma_ctx: Option<LumaTransformTypeContext>,
    tx_size: usize,
    luma_tx: usize,
) -> Res<Option<IntraIstSyntax>> {
    let ctx =
        luma_ctx.ok_or_else(|| invalid_reconstruction_state_error("intra IST luma context"))?;
    if ctx.y_mode.is_paeth() {
        return Ok(None);
    }
    let sqr = tx_size_table_usize(&TX_SIZE_SQR, "Tx_Size_Sqr", tx_size)?;
    let rows = cdfs.block_rows_mut();
    let sec = read_row(symbols, row_at(&mut rows.sec_tx_type()[0], sqr));
    let mps = if sec == 0 {
        None
    } else if most_probable_stx_uses_adst(tx_size, luma_tx)? {
        Some(read_row(symbols, rows.most_probable_stx_set_adst()) as u8)
    } else {
        Some(read_row(symbols, rows.most_probable_stx_set()) as u8)
    };
    Ok(Some(IntraIstSyntax {
        sec_tx_type: sec as u8,
        most_probable_stx_set: mps,
    }))
}

fn read_active_luma_transform_type(
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    luma_ctx: Option<LumaTransformTypeContext>,
    tx_size: usize,
    tx_set: usize,
) -> Res<usize> {
    let ctx = luma_ctx
        .ok_or_else(|| invalid_reconstruction_state_error("active luma transform context"))?;
    let sqr = tx_size_table_usize(&TX_SIZE_SQR, "Tx_Size_Sqr", tx_size)?;
    let rows = cdfs.block_rows_mut();
    let sym = match tx_set {
        TX_SET_INTRA_2 => read_row(symbols, row_at(rows.intra_tx_type_set2(), sqr)),
        TX_SET_WIDE_64 | TX_SET_HIGH_64 | TX_SET_WIDE_32 | TX_SET_HIGH_32 => {
            let shape = long_tx_set_shape(tx_set);
            let long_dct = read_long_side_dct_symbol(rows, symbols, shape, 0);
            return Ok(long_tx_type_from_index(
                shape,
                long_dct,
                read_row(symbols, row_at(rows.intra_tx_type_long(), sqr)),
            ));
        }
        _ => read_row(symbols, row_at(rows.intra_tx_type_set1(), sqr)),
    };
    md_idx_luma_tx_type(tx_size, ctx, sym)
}

fn read_active_inter_transform_type(
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    tx_size: usize,
    tx_set: usize,
    eob: usize,
) -> Res<usize> {
    let sqr = tx_size_table_usize(&TX_SIZE_SQR, "Tx_Size_Sqr", tx_size)?;
    let ctx = inter_tx_type_long_ctx(tx_size, eob)?;
    let rows = cdfs.block_rows_mut();
    let (inv, idx): (&[usize], usize) = match tx_set {
        TX_SET_WIDE_64 | TX_SET_WIDE_32 | TX_SET_HIGH_64 | TX_SET_HIGH_32 => {
            let shape = long_tx_set_shape(tx_set);
            let long_dct = read_long_side_dct_symbol(rows, symbols, shape, 1);
            return Ok(long_tx_type_from_index(
                shape,
                long_dct,
                read_row(symbols, row_at(row_at(rows.inter_tx_type_long(), ctx), sqr)),
            ));
        }
        TX_SET_INTER_1 => {
            let set = read_row(symbols, row_at(row_at(rows.inter_tx_type_set1(), ctx), sqr));
            let tbl = if set == 0 {
                rows.inter_tx_type_index_set1()
            } else {
                rows.inter_tx_type_offset_set1()
            };
            (
                &TX_TYPE_INTER_INV_SET1,
                set * INTER_TX_TYPE_INDEX_COUNT + read_row(symbols, row_at(tbl, ctx)),
            )
        }
        TX_SET_INTER_2 => {
            let set = read_row(symbols, row_at(rows.inter_tx_type_set2(), ctx));
            let idx = if set == 0 {
                read_row(symbols, row_at(rows.inter_tx_type_index_set2(), ctx))
            } else {
                read_row(symbols, row_at(rows.inter_tx_type_offset_set2(), ctx))
            };
            (
                &TX_TYPE_INTER_INV_SET2,
                set * INTER_TX_TYPE_INDEX_COUNT + idx,
            )
        }
        TX_SET_DCT_IDTX => (
            &TX_TYPE_INTER_INV_SET3,
            read_row(symbols, row_at(row_at(rows.inter_tx_type_set3(), ctx), sqr)),
        ),
        _ => (
            &TX_TYPE_INTER_INV_SET4,
            read_row(symbols, row_at(row_at(rows.inter_tx_type_set4(), ctx), sqr)),
        ),
    };
    inv.get(idx)
        .copied()
        .ok_or_else(|| invalid_reconstruction_state_error("inter transform type"))
}

fn inter_tx_type_long_ctx(tx_size: usize, eob: usize) -> Res<usize> {
    let eob = eob.saturating_sub(1);
    let tx = TX_GEOMETRY
        .get(tx_size)
        .ok_or_else(|| invalid_reconstruction_state_error("transform size"))?;
    let eoby = eob >> tx.width_log2;
    let diag = (eob - (eoby << tx.width_log2)) + eoby;
    let max_diag = usize::from(tx.width) + usize::from(tx.height) - 4;
    Ok(if diag < 2 {
        1
    } else if diag > max_diag {
        2
    } else {
        0
    })
}

pub fn md_idx_luma_tx_type(
    tx_size: usize,
    luma_ctx: LumaTransformTypeContext,
    intra_tx: usize,
) -> Res<usize> {
    let size_info = tx_size_table_usize(&SIZE_CLASS, "Size_Class", tx_size)?;
    let dir = directional_intra_dir(luma_ctx, tx_size_dimensions(tx_size)?, "intra transform")?;
    let row = MD_IDX_TO_TYPE
        .get(size_info)
        .and_then(|s| s.get(dir))
        .ok_or_else(|| invalid_reconstruction_state_error("intra transform mode"))?;
    row.get(intra_tx)
        .map(|&t| t.unsigned_abs() as usize)
        .ok_or_else(|| invalid_reconstruction_state_error("intra transform type"))
}

pub(super) fn directional_intra_dir(
    ctx: LumaTransformTypeContext,
    (tw, th): (usize, usize),
    err_ctx: &'static str,
) -> Res<usize> {
    let mode = ctx.y_mode.value();
    if !ctx.y_mode.is_directional() {
        return Ok(mode);
    }
    let angle = MODE_TO_ANGLE
        .get(mode)
        .copied()
        .ok_or_else(|| invalid_reconstruction_state_error(err_ctx))?;
    let mrl = MRL_INDEX_TO_DELTA
        .get(usize::from(ctx.mrl_index))
        .copied()
        .ok_or_else(|| invalid_reconstruction_state_error(err_ctx))?;
    Ok(wide_angle_mapping(
        mode,
        tw,
        th,
        angle + i32::from(ctx.angle_delta_y) * ANGLE_STEP + mrl,
    ))
}

pub(crate) fn wide_angle_mapping(mode: usize, w: usize, h: usize, p_angle: i32) -> usize {
    if WAIP_WH_RATIO_THRESHOLDS
        .iter()
        .any(|&(s, t)| w.checked_mul(s) == Some(h) && p_angle < t)
    {
        D203_PRED
    } else if WAIP_WH_RATIO_THRESHOLDS
        .iter()
        .any(|&(s, t)| h.checked_mul(s) == Some(w) && p_angle > 270 - t)
    {
        D45_PRED
    } else {
        mode
    }
}

pub fn transform_set_from_flags(
    reduced_tx_set: usize,
    chroma_dct: bool,
    plane: usize,
    tx_size: usize,
    is_inter: bool,
) -> Res<usize> {
    let sqr = tx_size_table_usize(&TX_SIZE_SQR, "Tx_Size_Sqr", tx_size)?;
    let sqr_up = tx_size_table_usize(&TX_SIZE_SQR_UP, "Tx_Size_Sqr_Up", tx_size)?;
    if sqr_up > TX_32X32 {
        if sqr >= TX_32X32 {
            return Ok(TX_SET_DCTONLY);
        }
        let (tw, th) = tx_size_dimensions(tx_size)?;
        return Ok(if tw > th {
            TX_SET_WIDE_64
        } else {
            TX_SET_HIGH_64
        });
    }
    if sqr_up == TX_32X32 && sqr != TX_32X32 {
        let (tw, th) = tx_size_dimensions(tx_size)?;
        return Ok(if tw > th {
            TX_SET_WIDE_32
        } else {
            TX_SET_HIGH_32
        });
    }
    if !is_inter && sqr_up == TX_32X32 {
        return Ok(TX_SET_DCTONLY);
    }
    let reduced = if plane == 0 {
        reduced_tx_set
    } else {
        usize::from(chroma_dct)
    };
    Ok(match (sqr_up == TX_32X32, reduced, is_inter) {
        (true, _, true) | (_, 1 | 2, true) | (_, 2, false) => TX_SET_DCT_IDTX,
        (true, _, false) | (_, 1 | 3, false) => TX_SET_INTRA_2,
        (_, 3, true) => TX_SET_DCT_IDTX_IDDCT,
        (_, _, true) if sqr == 2 => TX_SET_INTER_2,
        (_, _, true) => TX_SET_INTER_1,
        (_, _, false) => TX_SET_INTRA_1,
    })
}

pub(crate) fn with_residual_scratch<R>(f: impl FnOnce(&mut ResidualScratch) -> R) -> R {
    RESIDUAL_SCRATCH.with(|cell| {
        let mut sc = cell.take().unwrap_or_else(ResidualScratch::boxed);
        let res = f(&mut sc);
        cell.set(Some(sc));
        res
    })
}

fn intra_secondary_transform_kernel(
    mode: usize,
    tx: usize,
    mps: usize,
    tw: usize,
    th: usize,
) -> Res<usize> {
    if mode >= INV_MOST_PROBABLE_STX_MAPPING.len() {
        return Err(invalid_reconstruction_state_error("intra IST mode"));
    }
    let row: &[u8] = if tx == ADST_ADST && tw >= 8 && th >= 8 {
        &INV_MOST_PROBABLE_STX_MAPPING_ADST[mode]
    } else {
        &INV_MOST_PROBABLE_STX_MAPPING[mode]
    };
    let base = row
        .get(mps)
        .copied()
        .map(usize::from)
        .ok_or_else(|| invalid_reconstruction_state_error("intra IST set"))?;
    Ok(if tx == ADST_ADST { base + 7 } else { base })
}

pub fn block_recon_params(
    qindex: u32,
    plane_id: PlaneId,
    (lw, lh): (u32, u32),
    (tx, use_tcq, use_ddt): (usize, bool, bool),
    (bit_depth, qm, deltas, seg_id): (BitDepth, Option<QmFrameLevels>, QuantizerDeltas, usize),
) -> Res<(DequantBlockParams, InverseTransform2dOuter)> {
    let (_d, _q, _s) = (
        FrameQuantizerDeltasScope::install(deltas),
        FrameQmScope::install(qm),
        FrameQmSegmentScope::install(seg_id),
    );
    let setup = reconstruct::reconstruct_block_setup(
        None,
        ((1usize << lw) << lh, qindex, plane_id, bit_depth),
        (lw, lh, tx),
        (use_tcq, use_ddt, false, None),
    )?;
    let transform = setup.transform()?;
    Ok((setup.params, transform))
}

fn chroma_plane_tx_type(
    plane: usize,
    tx_size: usize,
    is_inter: bool,
    uv_mode: usize,
    angle_delta_uv: i32,
    chroma_inter_tx_type: usize,
    enable_chroma_dctonly: bool,
) -> Res<usize> {
    staged_transform_tool_plane_tx_type(
        CoeffOrdinaryTxSizeGeometryConfig { plane, tx_size },
        is_inter,
        false,
        transform_set_from_flags(0, enable_chroma_dctonly, plane, tx_size, is_inter)?,
        CoeffOrdinaryBranchTxSetBaseConfig {
            enable_chroma_dctonly,
            uv_mode,
            angle_delta_uv,
            luma_tx_type: DCT_DCT,
            chroma_inter_tx_type,
            parity_hiding: false,
            use_tcq: false,
        },
    )
}

pub fn inter_tx_type_symbols(
    tx_size: usize,
    tx_set: usize,
    eob: usize,
    mut arity: impl FnMut(S) -> usize,
    mut emit: impl FnMut(usize, &[(S, usize)]),
) -> Res<()> {
    let tx_size_sqr = tx_size_table_usize(&TX_SIZE_SQR, "Tx_Size_Sqr", tx_size)?;
    let ctx = inter_tx_type_long_ctx(tx_size, eob)?;
    match tx_set {
        TX_SET_WIDE_64 | TX_SET_WIDE_32 | TX_SET_HIGH_64 | TX_SET_HIGH_32 => {
            let (shape, row) = (
                long_tx_set_shape(tx_set),
                S::InterTxTypeLong { ctx, tx_size_sqr },
            );
            for long_side in [1, 0] {
                if shape.long_side_dct_is_forced && long_side == 0 {
                    continue;
                }
                for i in 0..arity(row) {
                    let steps = [(S::IsLongSideDct { is_inter: 1 }, long_side), (row, i)];
                    emit(
                        long_tx_type_from_index(shape, long_side, i),
                        &steps[usize::from(shape.long_side_dct_is_forced)..],
                    );
                }
            }
        }
        TX_SET_INTER_1 | TX_SET_INTER_2 => {
            let (set, idx_sel, off_sel, inv): (_, _, _, &[usize]) = if tx_set == TX_SET_INTER_1 {
                (
                    S::InterTxTypeSet1 { ctx, tx_size_sqr },
                    S::InterTxTypeIndexSet1 { ctx },
                    S::InterTxTypeOffsetSet1 { ctx },
                    &TX_TYPE_INTER_INV_SET1,
                )
            } else {
                (
                    S::InterTxTypeSet2 { ctx },
                    S::InterTxTypeIndexSet2 { ctx },
                    S::InterTxTypeOffsetSet2 { ctx },
                    &TX_TYPE_INTER_INV_SET2,
                )
            };
            for first in 0..arity(set) {
                let second = if first == 0 { idx_sel } else { off_sel };
                for v in 0..arity(second) {
                    if let Some(&tx) = inv.get(first * INTER_TX_TYPE_INDEX_COUNT + v) {
                        emit(tx, &[(set, first), (second, v)]);
                    }
                }
            }
        }
        _ => {
            let (row, inv): (_, &[usize]) = if tx_set == TX_SET_DCT_IDTX {
                (
                    S::InterTxTypeSet3 { ctx, tx_size_sqr },
                    &TX_TYPE_INTER_INV_SET3,
                )
            } else {
                (
                    S::InterTxTypeSet4 { ctx, tx_size_sqr },
                    &TX_TYPE_INTER_INV_SET4,
                )
            };
            for v in 0..arity(row) {
                if let Some(&tx) = inv.get(v) {
                    emit(tx, &[(row, v)]);
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
