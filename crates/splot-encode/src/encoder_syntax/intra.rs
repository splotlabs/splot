// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Intra modes, prediction, and reconstruction of the encoder facade.
//!
//! A leaf is planned with the decoder's own residual plan; each transform block
//! then predicts and reconstructs through the decoder's per-unit kernel
//! dispatch, so the encoder never assembles edges or prediction itself.

use core::ops::Range;

use crate::symbol_encoder::SymbolSink;
use splot_core::headers::frame::{FrameHeaderCore, TxMode};
use splot_core::headers::sequence::{BitDepthIdc, SequenceHeader};
use splot_core::symbol::Symbol;
use splot_recon::{
    BitDepth, CurrentFrameIntraEdges, CurrentFrameWorkspace, DecodedFrame, DecodedFrameInfo,
    IntraCardinalDirection, IntraDcEdges, IntraDirectionalAngle, IntraDirectionalAngleEdges,
    IntraMiddleDirectionalAngle, IntraMiddleDirectionalAngleEdges, IntraPaethEdges,
    IntraRectBlockSize, IntraSmoothEdges, IntraSmoothMode, OutputIndex, PixelFormat, PlaneId,
    PlaneRect, PlaneSize, QmFrameLevels, QuantizerDeltas,
    predict_intra_cardinal_directional_rect_into, predict_intra_dc_rect_value,
    predict_intra_directional_angle_rect_into_with,
    predict_intra_middle_directional_angle_rect_into_with, predict_intra_paeth_rect_into_with,
    predict_intra_smooth_rect_into_with,
};

use super::intra_plan::GeneralIntraResidualPlan;
use super::palette::{Palette, PlannedPalette, unit_map};
use super::{
    EncoderSyntaxError, IntraMode, IntraTileSyntax, Ist, LeafBlock, Result, TileEnd,
    TransformBlock, TxPartition, coefficient_scan, rule, tx_log2,
};
use splot_decode::codec_shared::filters::wienerns_lr::intrabc_records::frame_allows_intrabc;
use splot_decode::codec_shared::pipeline::general_intra::{
    GeneralIntraReconScratch, general_intra_block_ctx, general_intra_chroma_tools,
    inherited_chroma_angle_delta, luma_transform_type_context, rect_chroma_plan, rect_luma_plan,
    sequence_cfl_ds_filter_index,
};
use splot_decode::codec_shared::prediction::intra_edge::IntraEdgeCtx;
use splot_decode::codec_shared::residual::pipeline::ResidualPlanInput;
use splot_decode::codec_shared::tile::block_context::{BlockCtx, FrameTileCtx};
use splot_decode::codec_shared::tile_payload::block_decoded_state::TileBlockDecodedState;
use splot_decode::codec_shared::tile_payload::cdf::TileCdfSelector;
use splot_decode::codec_shared::tile_payload::cdf::block_context::{
    IntraJointMode, MODE_INDEX_COUNT, ModeIndex, MrlSelection, get_intra_uv_mode_set,
    reconstruct_y_mode_top_left, reconstruct_y_mode_with_neighbours, resolve_chroma_mode,
    uv_mode_ctx,
};
use splot_decode::codec_shared::tile_payload::general_intra_block::{
    CFL_DERIVED_ALPHA, CFL_EXPLICIT, CHROMA_MODE_COUNT, CflMultiDirection, CflParams,
    FIRST_MODE_COUNT, GeneralIntraBlockModes, GeneralIntraChromaBlockMode,
    GeneralIntraChromaToolConfig, GeneralIntraLumaBlockMode, SECOND_MODE_COUNT, UV_MODE_IDX_BITS,
    Y_SECOND_MODE_BITS, cfl_allowed_for_chroma_mode, cfl_alpha_u_ctx, cfl_alpha_v_ctx,
    cfl_mh_dir_size_group, mhccp_allowed_for_chroma_mode,
};
use splot_decode::codec_shared::tile_payload::general_intra_block::{
    INTER_FSC_MODE_CONTEXT, allow_fsc_intra, dip_mode_info_allowed, fsc_bsize_group,
};
use splot_decode::codec_shared::tile_payload::general_intra_residual::{
    FrameQmScope, FrameQmSegmentScope, FrameQuantizerDeltasScope, FrameUserQmScope,
    LumaTransformTypeContext, ZERO_QUANTIZER_DELTAS, intra_chroma_plane_tx_type,
};
use splot_decode::codec_shared::tile_payload::intra_joint_modes::{IntraNeighbours, LumaPalette};
use splot_decode::codec_shared::tile_payload::partition_traversal::{
    DecodeBlockPart, DecodedLeafPublication, GeneralIntraLeafMode, publish_intra_leaf_state,
};

pub use splot_decode::encoder_syntax::{ChromaMode, MAX_CFL_ALPHA, TxType};

/// The prediction modes of one leaf.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IntraModes {
    /// `YMode`.
    pub y_mode: IntraMode,
    /// `AngleDeltaY`, `-3..=3`; zero for a non-directional mode.
    pub angle_delta: i8,
    /// The chroma prediction; a leaf without chroma ignores it.
    pub uv_mode: ChromaMode,
    /// The luma reference line of a directional `y_mode`.
    pub mrl: Mrl,
    /// `fsc_mode`: the luma blocks code IDTX, with FSC levels when the
    /// sequence enables FSC.
    pub fsc: bool,
    /// `use_dip` with its mode: a `DC_PRED` luma prediction by DIP.
    pub dip: Option<Dip>,
    /// `has_palette_y` with its palette: a `DC_PRED` luma prediction from
    /// the color map [`IntraTileSyntax::set_palette_map`] sets.
    pub palette: Option<Palette>,
}

/// `dip_mode` and `dip_transpose` of a DIP luma prediction (§ 5.20.7.9).
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Dip {
    /// `dip_mode`, below [`IntraTileSyntax::dip_modes`].
    pub mode: u8,
    /// `dip_transpose`.
    pub transpose: bool,
}

impl IntraModes {
    /// `DC_PRED` luma and chroma.
    pub const DC: Self = Self {
        y_mode: IntraMode::Dc,
        angle_delta: 0,
        uv_mode: ChromaMode::Intra(IntraMode::Dc),
        mrl: Mrl::OFF,
        fsc: false,
        dip: None,
        palette: None,
    };
}

/// `mrl_index` and `mrl_sec_index` (§ 5.20.5.5): the reference line a
/// directional luma prediction reads, and whether it blends a second angle.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub struct Mrl {
    /// `mrl_index`, `0..=3`; `0` reads the adjacent line and ignores `secondary`.
    pub index: u8,
    /// `mrl_sec_index`.
    pub secondary: bool,
}

impl Mrl {
    /// The adjacent line.
    pub const OFF: Self = Self {
        index: 0,
        secondary: false,
    };
}

pub(super) fn tx_type_from_value(value: usize) -> Result<TxType> {
    TxType::from_ordinal(value).ok_or(EncoderSyntaxError::Unsupported("transform type"))
}

/// The sequence and frame facts intra prediction reads.
pub(super) struct IntraTools {
    pub(super) chroma: GeneralIntraChromaToolConfig,
    cfl_ds_filter_index: u8,
    pub(super) enable_ibp: bool,
    enable_intra_edge_filter: bool,
    enable_mrls: bool,
    /// `enable_intra_ist`.
    pub(super) enable_intra_ist: bool,
    /// `enable_inter_ddt`.
    pub(super) enable_inter_ddt: bool,
    /// `enable_inter_ist`.
    pub(super) enable_inter_ist: bool,
    /// `enable_fsc`.
    pub(super) enable_fsc: bool,
    /// `enable_idtx_intra`: leaves may code `fsc_mode`.
    fsc_mode: bool,
    /// `enable_cctx`.
    pub(super) enable_cctx: bool,
    pub(super) enable_chroma_dctonly: bool,
    pub(super) bit_depth: BitDepth,
    pub(super) qindex: u32,
    pub(super) tx_mode: Option<TxMode>,
    pub(super) reduced_tx_set: usize,
    pub(super) reduced_tx_part_set: bool,
    /// `allow_parity_hiding`.
    pub(super) parity_hiding: bool,
    /// `allow_tcq`.
    pub(super) tcq: bool,
    /// TCQ blocks code plain levels for a search trial.
    pub(super) scalar_trial: bool,
    /// The § 7.14.4 quantizer-matrix levels of `using_qmatrix`.
    pub(super) qm: Option<QmFrameLevels>,
    /// Active § 5.13 user-defined quantizer-matrix planes.
    pub(super) user_qm: Option<super::EncoderUserQm>,
    /// `CodedLossless` (§ 5.18.6.1): every block is `Lossless`.
    pub(super) lossless: bool,
    /// The § 7.14.2 plane quantizer deltas of the frame.
    pub(super) deltas: QuantizerDeltas,
}

impl IntraTools {
    /// Installs the frame's quantizer matrices, active segment id, plane deltas
    /// and user matrices for a reconstruction.
    pub(super) fn quant_scopes(
        &self,
        segment_id: usize,
    ) -> (
        FrameQmScope,
        FrameQmSegmentScope,
        FrameQuantizerDeltasScope,
        Option<FrameUserQmScope>,
    ) {
        (
            FrameQmScope::install(self.qm),
            FrameQmSegmentScope::install(segment_id),
            FrameQuantizerDeltasScope::install(self.deltas),
            super::EncoderUserQm::install_scope(self.user_qm.as_ref()),
        )
    }

    /// Rejects every tool whose syntax or reconstruction the facade does not model.
    pub(super) fn new(seq: &SequenceHeader, core: &FrameHeaderCore, qindex: u32) -> Result<Self> {
        let tail = match (&core.intra_tail, &core.inter_tail) {
            (Some(tail), _) => Some((tail.tx_mode, tail.reduced_tx_set)),
            (None, Some(tail)) => Some((tail.tx_mode, tail.reduced_tx_set)),
            (None, None) => None,
        };
        let (Some(intra), Some(tq), Some((tx_mode, reduced_tx_set)), true) = (
            seq.intra,
            seq.transform_quant_entropy,
            tail,
            seq.partition.is_some(),
        ) else {
            return Err(EncoderSyntaxError::Unsupported("incomplete header"));
        };
        let lossless = core.lossless_info.as_ref();
        let coded_lossless = lossless.is_some_and(|info| info.coded_lossless);
        let refused = [
            (
                frame_allows_intrabc(core)
                    && core.frame_is_intra == Some(true)
                    && core
                        .intrabc
                        .is_none_or(|params| params.allow_global_intrabc != Some(true)),
                "intra block copy without the global area in an intra frame",
            ),
            (
                (qindex == 0 || lossless.is_some_and(|info| info.has_lossless_segment))
                    && !coded_lossless,
                "a lossless segment in a lossy frame",
            ),
            (
                (tx_mode == TxMode::Only4x4) != coded_lossless,
                "TX_MODE_ONLY_4X4 in a lossy frame",
            ),
        ];
        if let Some(&(_, what)) = refused.iter().find(|&&(on, _)| on) {
            return Err(EncoderSyntaxError::Unsupported(what));
        }
        Ok(Self {
            chroma: general_intra_chroma_tools(seq, core).with_lossless(coded_lossless),
            cfl_ds_filter_index: sequence_cfl_ds_filter_index(seq),
            enable_ibp: intra.enable_ibp,
            enable_intra_edge_filter: intra.enable_intra_edge_filter,
            enable_mrls: intra.enable_mrls,
            enable_intra_ist: tq.enable_intra_ist && !coded_lossless,
            enable_inter_ddt: tq.enable_inter_ddt,
            enable_inter_ist: tq.enable_inter_ist && !coded_lossless,
            enable_fsc: tq.enable_fsc,
            fsc_mode: tq.enable_idtx_intra,
            enable_cctx: tq.enable_cctx && !coded_lossless,
            enable_chroma_dctonly: tq.enable_chroma_dctonly,
            bit_depth: sequence_bit_depth(seq),
            qindex,
            tx_mode: Some(tx_mode),
            reduced_tx_set: usize::from(reduced_tx_set),
            reduced_tx_part_set: tq.reduced_tx_part_set,
            parity_hiding: lossless.is_some_and(|info| info.allow_parity_hiding),
            tcq: lossless.is_some_and(|info| info.allow_tcq),
            scalar_trial: false,
            qm: splot_decode::codec_shared::pipeline::frame_engine::intra::build_frame_qm_levels(
                core,
            ),
            user_qm: None,
            lossless: coded_lossless,
            deltas: core
                .quantization_params
                .as_ref()
                .and_then(|quant| {
                    splot_decode::codec_shared::prediction::inter::effective_quantizer_deltas(
                        seq, quant,
                    )
                })
                .unwrap_or(ZERO_QUANTIZER_DELTAS),
        })
    }
}

#[derive(Default)]
struct YModeSlot {
    key: Option<(bool, [IntraJointMode; 2], usize, usize)>,
    entries: Vec<(IntraMode, i8, usize, IntraJointMode)>,
}

/// The luma modes of every § 5.20.5.5 mode index under recent neighbour contexts:
/// `(top-left, neighbour joint modes, n4w, n4h)`.
#[derive(Default)]
pub(super) struct YModeTable {
    slots: [YModeSlot; 8],
    clock: usize,
}

/// One leaf planned for prediction and reconstruction.
pub(super) struct PlannedLeaf {
    plan: GeneralIntraResidualPlan,
    palette: Option<PlannedPalette>,
    units: Vec<TransformBlock>,
    /// The plan index of each of `units`, which leave out the 64x64 chunks
    /// that start below or right of the frame (§ 5.20.7.23).
    plan_index: Vec<usize>,
    intra_edge: IntraEdgeCtx,
    luma_context: LumaTransformTypeContext,
}

impl PlannedLeaf {
    /// The plan index of planned block `index`.
    fn plan_index(&self, index: usize) -> Result<usize> {
        self.plan_index.get(index).copied().ok_or(NO_LEAF)
    }
}

/// The reconstructed frame and the state its prediction reads.
pub(super) struct Recon {
    pub(super) workspace: CurrentFrameWorkspace<u16>,
    scratch: GeneralIntraReconScratch<u16>,
    pub(super) block_decoded: TileBlockDecodedState,
    pub(super) leaf: Option<PlannedLeaf>,
    /// The `plan_index` and `units` buffers of the leaf planned before, reused.
    spare_units: (Vec<usize>, Vec<TransformBlock>),
    spare_plan: Option<GeneralIntraResidualPlan>,
}

impl Recon {
    /// Retains the displaced leaf's buffers for the next trial, including after rollback.
    pub(super) fn set_leaf(&mut self, leaf: Option<PlannedLeaf>) {
        if let Some(old) = core::mem::replace(&mut self.leaf, leaf) {
            self.spare_plan = Some(old.plan);
            self.spare_units = (old.plan_index, old.units);
        }
    }

    /// A frame of the decoder's geometry: `FrameWidth x FrameHeight`
    /// samples over `MiCols * 4 x MiRows * 4` storage, with the prediction
    /// state of the tile over luma 4x4 `rows` and `cols`.
    pub(super) fn new(
        seq: &SequenceHeader,
        core: &FrameHeaderCore,
        tools: &IntraTools,
        (rows, cols): (Range<usize>, Range<usize>),
        sb_size4: usize,
    ) -> Result<Self> {
        let chroma = seq.general.chroma_format_idc;
        let (sub_x, sub_y) = chroma.subsampling();
        let size = core
            .frame_size
            .ok_or(EncoderSyntaxError::Unsupported("missing frame size"))?;
        let (width, height) = (size.width as usize, size.height as usize);
        let (mi_rows, mi_cols) = (height.div_ceil(8) * 2, width.div_ceil(8) * 2);
        let workspace = PlaneSize::new(width, height)
            .and_then(|size| {
                DecodedFrameInfo::new(
                    OutputIndex::new(0),
                    tools.bit_depth,
                    PixelFormat::from_av2_chroma_format_idc(chroma.get())?,
                    size,
                    PlaneRect::new(0, 0, width, height)?,
                )
            })
            .and_then(|info| info.with_storage_luma_size(PlaneSize::new(mi_cols * 4, mi_rows * 4)?))
            .and_then(|info| CurrentFrameWorkspace::new(info, 0))
            .map_err(rule("frame workspace"))?;
        let mut block_decoded = TileBlockDecodedState::default();
        block_decoded
            .reset(
                if chroma.is_monochrome() { 1 } else { 3 },
                sub_x.into(),
                sub_y.into(),
                sb_size4,
                cols.end,
                rows.end,
            )
            .map_err(rule("BlockDecoded state"))?;
        Ok(Self {
            workspace,
            scratch: GeneralIntraReconScratch::default(),
            block_decoded,
            leaf: None,
            spare_units: (Vec::new(), Vec::new()),
            spare_plan: None,
        })
    }
}

impl IntraTileSyntax {
    /// Whether `leaf` may code `UV_CFL_PRED` (§ 5.20.5.6 `cflAllowed`).
    #[must_use]
    pub fn cfl_allowed(&self, leaf: &LeafBlock) -> bool {
        let (_, chroma) = self.block_ctx(leaf);
        leaf.has_chroma()
            && leaf.frontier.cfl_allowed_in_sdp()
            && chroma
                .is_some_and(|(n4w, n4h)| cfl_allowed_for_chroma_mode(self.tools.chroma, n4w, n4h))
    }

    /// Whether `leaf` may code `fsc_mode` (§ 5.20.5.5 `allow_fsc_intra`).
    #[must_use]
    pub fn fsc_allowed(&self, leaf: &LeafBlock) -> bool {
        let (n4w, n4h) = leaf_size4(leaf);
        self.tools.fsc_mode
            && !leaf.is_chroma_part()
            && allow_fsc_intra(self.tools.chroma, n4w, n4h)
    }

    /// Whether the planned intra leaf codes `fsc_mode`.
    pub(super) const fn planned_fsc(&self) -> bool {
        self.fsc_leaf
    }

    /// Whether `leaf` may code MHCCP (§ 5.20.5.6 `is_mhccp_allowed`).
    #[must_use]
    pub fn mhccp_allowed(&self, leaf: &LeafBlock) -> bool {
        let (_, chroma) = self.block_ctx(leaf);
        self.cfl_allowed(leaf)
            && chroma.is_some_and(|(n4w, n4h)| {
                mhccp_allowed_for_chroma_mode(self.tools.chroma, n4w, n4h)
            })
    }

    /// Writes the § 5.20.5.5 luma and § 5.20.5.6 chroma mode syntax of `leaf`.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Unsupported`] for a mode the leaf cannot
    /// code, and [`EncoderSyntaxError::Rule`] for a symbol write failure.
    pub fn write_intra_modes(
        &mut self,
        leaf: &LeafBlock,
        modes: IntraModes,
        symbols: &mut impl SymbolSink,
    ) -> Result<()> {
        let modes = part_modes(leaf, modes)?;
        self.write_y_uv_modes(leaf, modes, symbols)?;
        self.write_palette_mode_info(leaf, modes, symbols)?;
        self.write_dip(leaf, modes, symbols)
    }

    /// Whether `leaf` codes `use_dip` under the luma mode of `modes` (§ 5.20.7.9).
    #[must_use]
    pub fn dip_allowed(&self, leaf: &LeafBlock, modes: IntraModes) -> bool {
        let palette = modes
            .palette
            .and_then(|palette| self.luma_palette(palette).ok());
        let (n4w, n4h) = leaf_size4(leaf);
        !leaf.is_chroma_part()
            && dip_mode_info_allowed(self.tools.chroma, modes.y_mode, palette, n4w, n4h)
    }

    /// The number of `dip_mode` values.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] for a missing CDF row.
    pub fn dip_modes(&mut self) -> Result<u8> {
        let arity = self
            .tile_row(TileCdfSelector::DipMode)?
            .len()
            .saturating_sub(1);
        u8::try_from(arity).map_err(|_| EncoderSyntaxError::Unsupported("DIP modes"))
    }

    fn write_dip(
        &mut self,
        leaf: &LeafBlock,
        modes: IntraModes,
        symbols: &mut impl SymbolSink,
    ) -> Result<()> {
        if !self.dip_allowed(leaf, modes) {
            return match modes.dip {
                Some(_) => Err(EncoderSyntaxError::Unsupported("DIP in this block")),
                None => Ok(()),
            };
        }
        let ctx = self.intra_neighbours(leaf).use_dip_ctx();
        self.put(
            symbols,
            TileCdfSelector::UseDip { ctx },
            usize::from(modes.dip.is_some()),
        )?;
        let Some(dip) = modes.dip else {
            return Ok(());
        };
        if dip.mode >= self.dip_modes()? {
            return Err(EncoderSyntaxError::Unsupported("DIP mode"));
        }
        literal(symbols, usize::from(dip.transpose), 1)?;
        self.put(symbols, TileCdfSelector::DipMode, dip.mode.into())
    }

    fn write_y_uv_modes(
        &mut self,
        leaf: &LeafBlock,
        modes: IntraModes,
        symbols: &mut impl SymbolSink,
    ) -> Result<()> {
        if !leaf.is_chroma_part() {
            self.write_y_modes(leaf, modes, symbols)?;
        }
        if !leaf.has_chroma() {
            return Ok(());
        }
        self.write_uv_modes(leaf, modes, symbols)
    }

    fn write_y_modes(
        &mut self,
        leaf: &LeafBlock,
        modes: IntraModes,
        symbols: &mut impl SymbolSink,
    ) -> Result<()> {
        let (mode_idx, _) = self.y_mode_index(leaf, modes)?;
        let ctx = self.y_mode_ctx(leaf);
        let dpcm = self.tools.lossless && self.write_use_dpcm_y(symbols)?;
        if dpcm {
            self.write_dpcm_mode_y(symbols)?;
        } else if mode_idx < FIRST_MODE_COUNT {
            let last = usize::from(MODE_INDEX_COUNT - 1);
            self.put(symbols, TileCdfSelector::YModeSet, 0)?;
            self.put(
                symbols,
                TileCdfSelector::YModeIndex { ctx },
                mode_idx.min(last),
            )?;
            if mode_idx >= last {
                self.put(
                    symbols,
                    TileCdfSelector::YModeOffset { ctx },
                    mode_idx - last,
                )?;
            }
        } else {
            let second = mode_idx - FIRST_MODE_COUNT;
            self.put(
                symbols,
                TileCdfSelector::YModeSet,
                1 + second / SECOND_MODE_COUNT,
            )?;
            literal(symbols, second % SECOND_MODE_COUNT, Y_SECOND_MODE_BITS)?;
        }
        if self.fsc_allowed(leaf) {
            let ctx = if !self.inter_frame() || !leaf.frontier.is_mixed_region() {
                self.intra_neighbours(leaf).fsc_mode_ctx()
            } else {
                INTER_FSC_MODE_CONTEXT
            };
            let bsize_group = fsc_bsize_group(leaf.frontier.b_size);
            let selector = TileCdfSelector::FscMode { ctx, bsize_group };
            self.put(symbols, selector, modes.fsc.into())?;
        } else if modes.fsc {
            return Err(EncoderSyntaxError::Unsupported("FSC in this block"));
        }
        if dpcm {
            return Ok(());
        }
        self.mrl_selection(modes)?;
        if self.tools.enable_mrls && modes.y_mode.is_directional() {
            let neighbours = self.intra_neighbours(leaf);
            let ctx = neighbours.mrl_index_ctx();
            self.put(
                symbols,
                TileCdfSelector::MrlIndex { ctx },
                modes.mrl.index.into(),
            )?;
            if modes.mrl.index > 0 {
                let ctx = neighbours.mrl_sec_index_ctx();
                let secondary = modes.mrl.secondary.into();
                self.put(symbols, TileCdfSelector::MrlSecIndex { ctx }, secondary)?;
            }
        }
        Ok(())
    }

    fn write_uv_modes(
        &mut self,
        leaf: &LeafBlock,
        modes: IntraModes,
        symbols: &mut impl SymbolSink,
    ) -> Result<()> {
        let is_cfl = !matches!(modes.uv_mode, ChromaMode::Intra(_));
        if self.tools.lossless && self.write_dpcm_uv(symbols)? {
            return Ok(());
        }
        if self.cfl_allowed(leaf) {
            let chroma_ref = leaf.frontier.chroma_ref_geometry();
            let ctx = self
                .mi_sizes
                .uv_edges(chroma_ref.row(), chroma_ref.col())
                .cfl_ctx();
            self.put(symbols, TileCdfSelector::IsCfl { ctx }, usize::from(is_cfl))?;
        } else if is_cfl {
            return Err(EncoderSyntaxError::Unsupported("CFL in this block"));
        }
        match modes.uv_mode {
            ChromaMode::Intra(uv_mode) => {
                let symbol = usize::from(uv_mode_symbol(modes.y_mode, uv_mode)?);
                let last = usize::from(CHROMA_MODE_COUNT - 1);
                let ctx = uv_mode_ctx(modes.y_mode);
                self.put(
                    symbols,
                    TileCdfSelector::UvModeCflNotAllowed { ctx },
                    symbol.min(last),
                )?;
                if symbol >= last {
                    literal(symbols, symbol - last, UV_MODE_IDX_BITS)?;
                }
            }
            ChromaMode::CflDerived | ChromaMode::Cfl { .. } | ChromaMode::Mhccp { .. } => {
                self.write_cfl_index(leaf, modes.uv_mode, symbols)?;
            }
        }
        Ok(())
    }

    /// Plans `leaf` under `modes` and returns its transform blocks in § 5.20.7.23
    /// order; [`Self::predict`] and [`Self::reconstruct`] take their indices.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for a mode the leaf cannot code.
    pub fn plan_leaf(
        &mut self,
        leaf: &LeafBlock,
        modes: IntraModes,
    ) -> Result<Vec<TransformBlock>> {
        self.plan_leaf_partitioned(leaf, modes, TxPartition::None)
    }

    /// [`Self::plan_leaf`] with the luma transform split by `partition`, one of
    /// [`Self::luma_tx_partitions`].
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for a mode or a partition the leaf cannot code.
    pub fn plan_leaf_partitioned(
        &mut self,
        leaf: &LeafBlock,
        modes: IntraModes,
        partition: TxPartition,
    ) -> Result<Vec<TransformBlock>> {
        let modes = part_modes(leaf, modes)?;
        self.clear_inter_plan();
        self.sync_chroma_segment(leaf);
        self.plan_cctx(leaf);
        self.fsc_leaf = modes.fsc;
        let (block_ctx, _) = self.block_ctx(leaf);
        let (_, joint) = self.y_mode_index(leaf, modes)?;
        let palette = self.plan_palette(leaf, modes)?;
        let mrl = self.mrl_selection(modes)?;
        let mut block_modes = block_modes(leaf, modes, joint, mrl, palette.map(|p| p.palette))?;
        if self.tools.lossless {
            self.plan_dpcm(leaf, modes, &mut block_modes)?;
        }
        let chroma = rect_chroma_plan(&block_modes, self.tools.cfl_ds_filter_index, self.sb_size4);
        if modes.fsc && !self.fsc_allowed(leaf) {
            return Err(EncoderSyntaxError::Unsupported("FSC in this block"));
        }
        let lossless_chroma_fsc = self.tools.lossless
            && if leaf.is_chroma_part() {
                self.intra_facts
                    .uses_fsc_at(leaf.frontier.r, leaf.frontier.c)
            } else {
                modes.fsc
            };
        let input = if leaf.is_chroma_part() {
            let chroma = chroma.ok_or(EncoderSyntaxError::Unsupported("chroma-part plan"))?;
            ResidualPlanInput::Chroma {
                chroma_plan: chroma,
                lossless_luma_fsc: lossless_chroma_fsc,
            }
        } else {
            let luma = rect_luma_plan(&block_modes, &block_ctx, self.tools.tcq, self.sb_size4)
                .map_err(rule("luma plan"))?;
            let lossless_tx_size = if self.tools.lossless && modes.fsc {
                self.lossless_tx_size_leaf = core::mem::take(&mut self.next_lossless_tx_size);
                Some(super::inter::lossless_luma_tx_size(
                    leaf,
                    self.lossless_tx_size_leaf,
                )?)
            } else {
                None
            };
            ResidualPlanInput::Rect {
                luma_plan: luma,
                chroma_plan: chroma,
                luma_fsc_mode: modes.fsc,
                luma_lossless_tx_size: lossless_tx_size,
                lossless: self.tools.lossless,
            }
        };
        let mut plan =
            GeneralIntraResidualPlan::collect(self.recon.spare_plan.take(), block_ctx, input)
                .map_err(rule("residual plan"))?;
        if let Some(tx_size) = self.partitioned_tx_size(leaf, partition)? {
            plan.partition_luma(tx_size, partition)
                .map_err(rule("transform partition"))?;
        }
        if self.tools.lossless {
            plan.split_lossless_units()
                .map_err(rule("lossless units"))?;
        }
        let uv_mode = block_modes.coeff_uv_mode();
        let angle_delta_uv = inherited_chroma_angle_delta(uv_mode, modes.y_mode, modes.angle_delta);
        let (sub_x, sub_y) = self.chroma.subsampling();
        let (mi_rows, mi_cols) = (self.frame.mi_rows(), self.frame.mi_cols());
        let (mut plan_index, mut units) = core::mem::take(&mut self.recon.spare_units);
        plan_index.clear();
        units.clear();
        let planned = plan
            .transform_blocks()
            .enumerate()
            .filter(|&(_, (plane, x, y, ..))| {
                let (sx, sy) = if plane > 0 {
                    (sub_x, sub_y)
                } else {
                    (false, false)
                };
                x < (mi_cols * 4) >> u8::from(sx) && y < (mi_rows * 4) >> u8::from(sy)
            })
            .map(|(index, (plane, x, y, tx_size, fills_block))| {
                let tx_type = if (plane == 0 && modes.fsc) || (plane > 0 && lossless_chroma_fsc) {
                    TxType::Idtx
                } else if plane == 0 || self.tools.lossless {
                    TxType::DctDct
                } else {
                    tx_type_from_value(
                        intra_chroma_plane_tx_type(
                            plane,
                            tx_size,
                            uv_mode,
                            i32::from(angle_delta_uv),
                            self.tools.enable_chroma_dctonly,
                        )
                        .map_err(rule("chroma transform type"))?,
                    )?
                };
                Ok::<_, EncoderSyntaxError>((
                    index,
                    TransformBlock {
                        tx_type,
                        plane,
                        x,
                        y,
                        tx_size,
                        fills_block,
                        ist: Ist::OFF,
                        cctx: 0,
                    },
                ))
            });
        for unit in planned {
            let (index, unit) = unit?;
            plan_index.push(index);
            units.push(unit);
        }
        let (above_smooth, left_smooth) = self.intra_neighbours(leaf).smoothness();
        let chroma_ref = leaf.frontier.chroma_ref_geometry();
        let (chroma_above_smooth, chroma_left_smooth) = self
            .mi_sizes
            .uv_edges(chroma_ref.row(), chroma_ref.col())
            .smoothness();
        let planned = units.clone();
        self.recon.set_leaf(Some(PlannedLeaf {
            plan,
            palette,
            units,
            plan_index,
            intra_edge: IntraEdgeCtx {
                enable_ibp: self.tools.enable_ibp,
                enable_intra_edge_filter: self.tools.enable_intra_edge_filter,
                above_smooth,
                left_smooth,
                chroma_above_smooth,
                chroma_left_smooth,
            },
            luma_context: luma_transform_type_context(&block_modes),
        }));
        Ok(planned)
    }

    /// Predicts planned transform block `index` into the frame and returns the
    /// row-major prediction; samples past the frame storage repeat its edge.
    ///
    /// The block is not marked decoded, so predicting candidate modes leaves the
    /// availability of later blocks unchanged.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] without a planned block `index`.
    pub fn predict(&mut self, index: usize) -> Result<Vec<u16>> {
        let mut out = Vec::new();
        self.predict_into(index, &mut out)?;
        Ok(out)
    }

    /// [`Self::predict`] into `out`, reusing its allocation.
    ///
    /// # Errors
    /// As [`Self::predict`].
    pub fn predict_into(&mut self, index: usize, out: &mut Vec<u16>) -> Result<()> {
        let tx = self.unit(index)?;
        let (log2_w, log2_h) = tx_log2(tx.tx_size)?;
        let zeros = &ZERO_LEVELS[..1 << (log2_w.min(5) + log2_h.min(5))];
        self.reconstruct_with(index, zeros, 0, &tx)?;
        self.reconstruction_into(&tx, out)
    }

    /// The row-major samples the frame holds over `tx`; samples past the frame
    /// storage repeat its edge.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for a block outside the planes.
    pub fn reconstruction(&self, tx: &TransformBlock) -> Result<Vec<u16>> {
        let mut out = Vec::new();
        self.reconstruction_into(tx, &mut out)?;
        Ok(out)
    }

    /// Contiguous strided read-only view into the workspace samples for `tx`
    /// when `tx` lies completely inside the plane storage, avoiding a copy.
    pub(crate) fn workspace_strided(&self, tx: &TransformBlock) -> Option<(&[u16], usize)> {
        let (log2_w, log2_h) = tx_log2(tx.tx_size).ok()?;
        let (width, height) = (1usize << log2_w, 1usize << log2_h);
        let plane = plane_id(tx.plane).ok()?;
        let pl = self.recon.workspace.plane(plane).ok()?;
        let storage = pl.storage_size();
        if tx.x.checked_add(width)? <= storage.width()
            && tx.y.checked_add(height)? <= storage.height()
        {
            let stride = pl.stride_samples();
            let samples = pl.samples();
            let start = tx.y.checked_mul(stride)?.checked_add(tx.x)?;
            let end = start + (height - 1) * stride + width;
            samples.get(start..end).map(|_| (&samples[start..], stride))
        } else {
            None
        }
    }

    /// [`Self::reconstruction`] into `out`, reusing its allocation.
    ///
    /// # Errors
    /// As [`Self::reconstruction`].
    pub fn reconstruction_into(&self, tx: &TransformBlock, out: &mut Vec<u16>) -> Result<()> {
        out.clear();
        let (log2_w, log2_h) = tx_log2(tx.tx_size)?;
        let (width, height) = (1usize << log2_w, 1usize << log2_h);
        let plane = plane_id(tx.plane)?;
        let storage = self
            .recon
            .workspace
            .plane(plane)
            .map_err(rule("sample readback"))?
            .storage_size();
        let visible_w = width.min(storage.width().saturating_sub(tx.x));
        let visible_h = height.min(storage.height().saturating_sub(tx.y));
        if visible_w == 0 || visible_h == 0 {
            out.resize(width * height, 0);
            return Ok(());
        }
        let rect =
            PlaneRect::new(tx.x, tx.y, visible_w, visible_h).map_err(rule("sample readback"))?;
        out.reserve(width * height);
        for row in self
            .recon
            .workspace
            .rect_rows(plane, rect)
            .map_err(rule("sample readback"))?
        {
            out.extend_from_slice(row);
            out.resize(out.len() + width - visible_w, row[visible_w - 1]);
        }
        while out.len() < width * height {
            let start = out.len() - width;
            out.extend_from_within(start..start + width);
        }
        Ok(())
    }

    /// Overwrites the frame samples of `tx` with the rows of `samples`.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for a block outside the planes.
    pub fn replace_samples(
        &mut self,
        tx: &TransformBlock,
        samples: &[u16],
        stride: usize,
    ) -> Result<()> {
        let (log2_w, log2_h) = tx_log2(tx.tx_size)?;
        let rect = PlaneRect::new(tx.x, tx.y, 1 << log2_w, 1 << log2_h)
            .map_err(rule("sample overwrite"))?;
        let backend =
            crate::simd_backend().ok_or(EncoderSyntaxError::Unsupported("SIMD backend"))?;
        self.recon
            .workspace
            .write_rect_with(backend, plane_id(tx.plane)?, rect, samples, stride)
            .map_err(rule("sample overwrite"))
    }

    /// Reconstructs planned transform block `index` from its row-major adjusted
    /// `levels` (at most 32x32) and marks a luma block decoded.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for a level count that does not match the
    /// block, or without a planned block `index`.
    pub fn reconstruct(&mut self, index: usize, levels: &[i32]) -> Result<()> {
        let tx = self.unit(index)?;
        self.reconstruct_as(index, &tx, levels)
    }

    /// [`Self::reconstruct`] with the transform type and secondary transform
    /// of `coded`, planned block `index` as the decoder reads or infers them
    /// for these levels.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for a level count that does not match the
    /// block, a `coded` block elsewhere, or without a planned block `index`.
    pub(crate) fn publish_unit_only(&mut self, index: usize) -> Result<()> {
        if let Some(leaf) = &self.recon.leaf {
            let plan_index = leaf.plan_index(index)?;
            let tx = leaf.units.get(index).copied().ok_or(NO_LEAF)?;
            if self.tools.lossless || tx.plane == 0 {
                leaf.plan
                    .publish_unit(plan_index, &mut self.recon.block_decoded)
                    .map_err(rule("BlockDecoded update"))?;
            }
        }
        Ok(())
    }

    pub fn reconstruct_as(
        &mut self,
        index: usize,
        coded: &TransformBlock,
        levels: &[i32],
    ) -> Result<()> {
        self.reconstruct_as_inner(index, coded, levels, None)
    }

    pub(crate) fn reconstruct_as_with_eob(
        &mut self,
        index: usize,
        coded: &TransformBlock,
        levels: &[i32],
        eob: usize,
    ) -> Result<()> {
        self.reconstruct_as_inner(index, coded, levels, Some(eob))
    }

    fn reconstruct_as_inner(
        &mut self,
        index: usize,
        coded: &TransformBlock,
        levels: &[i32],
        known_eob: Option<usize>,
    ) -> Result<()> {
        let tx = self.unit(index)?;
        let (log2_w, log2_h) = tx_log2(tx.tx_size)?;
        let (width, height) = (1usize << log2_w.min(5), 1usize << log2_h.min(5));
        if !levels.is_empty() && levels.len() != width * height {
            return Err(EncoderSyntaxError::Unsupported(
                "level count of a transform block",
            ));
        }
        let coded = TransformBlock {
            tx_type: coded.tx_type,
            ist: coded.ist,
            ..tx
        };
        if levels.is_empty() {
            self.reconstruct_with(index, &ZERO_LEVELS[..width * height], 0, &coded)?;
        } else {
            let eob = match known_eob {
                Some(eob) => eob,
                None => coefficient_scan(&coded)?
                    .iter()
                    .rposition(|&pos| levels[usize::from(pos)] != 0)
                    .map_or(0, |last| last + 1),
            };
            let quant = self.decoder_quant(&coded, levels)?;
            self.reconstruct_with(index, &quant, eob, &coded)?;
        }
        if let Some(leaf) = &self.recon.leaf {
            let (plan_index, decoded) = (leaf.plan_index(index)?, &mut self.recon.block_decoded);
            if self.tools.lossless || tx.plane == 0 {
                leaf.plan
                    .publish_unit(plan_index, decoded)
                    .map_err(rule("BlockDecoded update"))?;
            }
        }
        Ok(())
    }

    /// Reconstructs planned chroma blocks `u_index` and `v_index` of one
    /// position from their row-major adjusted `levels` with the `cctx` of
    /// `u_coded` (nonzero) and the transform type of both.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for blocks the decoder cannot pair or
    /// without planned blocks.
    pub fn reconstruct_cctx_pair(
        &mut self,
        [u_index, v_index]: [usize; 2],
        u_coded: &TransformBlock,
        [u_levels, v_levels]: [&[i32]; 2],
    ) -> Result<()> {
        let u = TransformBlock {
            tx_type: u_coded.tx_type,
            cctx: u_coded.cctx,
            ..self.unit(u_index)?
        };
        let v = TransformBlock {
            tx_type: u_coded.tx_type,
            ..self.unit(v_index)?
        };
        super::cctx::check_cctx_pair(&u, &v)?;
        let (u_eob, v_eob) = (
            super::cctx::block_eob(&u, u_levels)?,
            super::cctx::block_eob(&v, v_levels)?,
        );
        let segment = usize::from(self.leaf_segment());
        let Recon {
            workspace,
            scratch,
            block_decoded,
            leaf,
            ..
        } = &mut self.recon;
        let leaf = leaf.as_ref().ok_or(NO_LEAF)?;
        let [u_index, v_index] = [leaf.plan_index(u_index)?, leaf.plan_index(v_index)?];
        let _quant = self.tools.quant_scopes(segment);
        leaf.plan
            .reconstruct_cctx_pair(
                self.backend,
                [(u_index, u_levels, u_eob), (v_index, v_levels, v_eob)],
                (u.tx_type as usize, usize::from(u.cctx)),
                scratch,
                workspace,
                block_decoded,
                self.tools.qindex,
                leaf.intra_edge,
                leaf.luma_context,
            )
            .map_err(rule("CCTX reconstruction"))
    }

    /// Publishes a coded leaf into the neighbour, smoothness, and `BlockDecoded` state.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for an invalid geometry or mode.
    pub fn publish_intra_leaf(&mut self, leaf: &LeafBlock, modes: IntraModes) -> Result<()> {
        let modes = part_modes(leaf, modes)?;
        let (_, mut joint) = self.y_mode_index(leaf, modes)?;
        let mrl = self.mrl_selection(modes)?;
        let palette = modes
            .palette
            .map(|palette| self.luma_palette(palette))
            .transpose()?;
        let mut block_modes = block_modes(leaf, modes, joint, mrl, palette)?;
        if self.tools.lossless {
            self.apply_dpcm(&mut block_modes)?;
            joint = block_modes.intra_joint_mode;
        }
        let fsc = u8::from(modes.fsc);
        let mode = GeneralIntraLeafMode::luma(joint, modes.y_mode, modes.angle_delta, fsc, mrl)
            .with_use_dip(modes.dip.is_some().into())
            .with_palette_y(palette)
            .with_uv(block_modes.uv_bits());
        publish_intra_leaf_state::<!>(
            &self.frame,
            &leaf.call,
            &leaf.frontier,
            mode,
            leaf.call.b_size,
            &mut self.intra_facts,
            &mut self.mi_sizes,
        )
        .map_err(rule("leaf publication"))?;
        DecodedLeafPublication::new(leaf.call, leaf.call.b_size, self.sb_size4 - 1)
            .publish_block_decoded(&mut self.recon.block_decoded);
        self.recon.set_leaf(None);
        self.end_leaf_segment();
        self.publish_inter_neighbours(leaf);
        Ok(())
    }

    /// The reconstructed frame and the tile's final CDFs and motion records.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] if the frame does not freeze.
    pub fn finish(self) -> Result<(DecodedFrame<u16>, TileEnd)> {
        let motion = self
            .inter
            .as_ref()
            .map(|inter| inter.tile.temporal_records(self.backend))
            .unwrap_or_default();
        let segment_ids = self.segments.map(|segments| segments.ids);
        let frame = self.recon.workspace.freeze().map_err(rule("frame"))?;
        Ok((
            frame,
            TileEnd {
                cdfs: self.cdfs,
                motion,
                segment_ids,
            },
        ))
    }

    /// Returns the tile's final CDFs and motion records without freezing or
    /// validating the pixel workspace (for second-pass filter replay).
    pub(crate) fn finish_syntax_only(self) -> TileEnd {
        let motion = self
            .inter
            .as_ref()
            .map(|inter| inter.tile.temporal_records(self.backend))
            .unwrap_or_default();
        let segment_ids = self.segments.map(|segments| segments.ids);
        TileEnd {
            cdfs: self.cdfs,
            motion,
            segment_ids,
        }
    }

    fn reconstruct_with(
        &mut self,
        index: usize,
        quant: &[i32],
        eob: usize,
        coded: &TransformBlock,
    ) -> Result<()> {
        let use_tcq = self.uses_tcq(coded);
        let (tx_type, ist) = (coded.tx_type, coded.ist.syntax(false));
        let (log2_w, log2_h) = tx_log2(coded.tx_size)?;
        let segment = usize::from(self.leaf_segment());
        let Recon {
            workspace,
            scratch,
            block_decoded,
            leaf,
            ..
        } = &mut self.recon;
        let leaf = leaf.as_ref().ok_or(NO_LEAF)?;
        let palette_map = match coded.plane {
            0 => unit_map(
                (&self.palette_map, &mut self.palette_unit),
                leaf.palette.as_ref(),
                (coded.x, coded.y, 1 << log2_w, 1 << log2_h),
            )?,
            _ => None,
        };
        let _quant = self.tools.quant_scopes(segment);
        let unit_index = leaf.plan_index(index)?;
        leaf.plan
            .reconstruct_unit(
                self.backend,
                unit_index,
                quant,
                eob,
                (tx_type as usize, use_tcq, ist),
                palette_map,
                scratch,
                workspace,
                block_decoded,
                (self.tools.qindex, self.tools.lossless),
                leaf.intra_edge,
                leaf.luma_context,
            )
            .map_err(rule("reconstruction"))
    }

    /// The palette of the planned leaf.
    pub(super) fn planned_palette(&self) -> Result<Option<PlannedPalette>> {
        self.recon
            .leaf
            .as_ref()
            .map(|leaf| leaf.palette)
            .ok_or(NO_LEAF)
    }

    /// The decoder's palette of `palette`.
    fn luma_palette(&self, palette: Palette) -> Result<LumaPalette> {
        palette.luma(u32::from(self.tools.bit_depth.bits()))
    }

    /// The luma transform-type context of the planned leaf.
    pub(super) fn planned_luma_context(&self) -> Result<LumaTransformTypeContext> {
        self.recon
            .leaf
            .as_ref()
            .map(|leaf| leaf.luma_context)
            .ok_or(NO_LEAF)
    }

    fn unit(&self, index: usize) -> Result<TransformBlock> {
        self.recon
            .leaf
            .as_ref()
            .and_then(|leaf| leaf.units.get(index))
            .copied()
            .ok_or(NO_LEAF)
    }

    /// `cfl_mhccp`, `cfl_index`, `cfl_mh_dir` and the alphas of a CFL `uv_mode`
    /// (§ 5.20.7.32).
    fn write_cfl_index(
        &mut self,
        leaf: &LeafBlock,
        uv_mode: ChromaMode,
        symbols: &mut impl SymbolSink,
    ) -> Result<()> {
        let multi = matches!(uv_mode, ChromaMode::Mhccp { .. });
        if self.mhccp_allowed(leaf) {
            self.put(symbols, TileCdfSelector::CflMhccp, usize::from(multi))?;
        } else if multi {
            return Err(EncoderSyntaxError::Unsupported("MHCCP in this block"));
        }
        match uv_mode {
            ChromaMode::Mhccp { direction } => {
                CflMultiDirection::from_symbol(direction)
                    .ok_or(EncoderSyntaxError::Unsupported("MHCCP direction"))?;
                let size_group = cfl_mh_dir_size_group(leaf.frontier.b_size);
                self.put(
                    symbols,
                    TileCdfSelector::CflMhDir { size_group },
                    direction.into(),
                )
            }
            ChromaMode::Cfl { alpha_u, alpha_v } => {
                self.put(
                    symbols,
                    TileCdfSelector::CflIndex,
                    usize::from(CFL_EXPLICIT),
                )?;
                self.write_cfl_alphas(symbols, alpha_u, alpha_v)
            }
            _ => self.put(
                symbols,
                TileCdfSelector::CflIndex,
                usize::from(CFL_DERIVED_ALPHA),
            ),
        }
    }

    fn write_cfl_alphas(
        &mut self,
        symbols: &mut impl SymbolSink,
        alpha_u: i8,
        alpha_v: i8,
    ) -> Result<()> {
        let sign = |alpha: i8| -> u8 {
            match alpha.signum() {
                0 => 0,
                -1 => 1,
                _ => 2,
            }
        };
        let (sign_u, sign_v) = (sign(alpha_u), sign(alpha_v));
        let signs = (sign_u * 3 + sign_v)
            .checked_sub(1)
            .ok_or(EncoderSyntaxError::Unsupported("CFL with two zero alphas"))?;
        let max = MAX_CFL_ALPHA.unsigned_abs();
        if alpha_u.unsigned_abs() > max || alpha_v.unsigned_abs() > max {
            return Err(EncoderSyntaxError::Unsupported("CFL alpha magnitude"));
        }
        self.put(symbols, TileCdfSelector::CflSign, usize::from(signs))?;
        if sign_u != 0 {
            let ctx = cfl_alpha_u_ctx(sign_u, sign_v);
            let value = usize::from(alpha_u.unsigned_abs() - 1);
            self.put(symbols, TileCdfSelector::CflAlpha { ctx }, value)?;
        }
        if sign_v != 0 {
            let ctx = cfl_alpha_v_ctx(sign_u, sign_v);
            let value = usize::from(alpha_v.unsigned_abs() - 1);
            self.put(symbols, TileCdfSelector::CflAlpha { ctx }, value)?;
        }
        Ok(())
    }

    /// The decoder's `MrlIndex` selection of `modes`.
    fn mrl_selection(&self, modes: IntraModes) -> Result<MrlSelection> {
        if modes.mrl.index == 0 {
            return Ok(MrlSelection::Disabled);
        }
        if !self.tools.enable_mrls || !modes.y_mode.is_directional() {
            return Err(EncoderSyntaxError::Unsupported("MRL in this block"));
        }
        MrlSelection::from_symbols(modes.mrl.index, Some(modes.mrl.secondary.into()))
            .map_err(|_| EncoderSyntaxError::Unsupported("MRL index"))
    }

    /// The § 5.20.5.5 mode index that codes the luma modes of `modes` in `leaf`,
    /// found by running the decoder's list derivation over every index once
    /// per neighbour context.
    fn y_mode_index(
        &mut self,
        leaf: &LeafBlock,
        modes: IntraModes,
    ) -> Result<(usize, IntraJointMode)> {
        let (n4w, n4h) = leaf_size4(leaf);
        let top_left = self.y_mode_ctx(leaf) == 0;
        let neighbours = self.intra_neighbours(leaf).joint_modes();
        let key = (top_left, neighbours, n4w, n4h);
        let table = &mut self.y_mode_table;
        let idx = if let Some(hit) = table.slots.iter().position(|s| s.key == Some(key)) {
            hit
        } else {
            let slot = table.clock & 7;
            table.clock = table.clock.wrapping_add(1);
            let entry = &mut table.slots[slot];
            entry.entries.clear();
            for index in (0..).map_while(|value| ModeIndex::try_new(value).ok()) {
                let decoded = if top_left {
                    reconstruct_y_mode_top_left(index)
                } else {
                    reconstruct_y_mode_with_neighbours(index, neighbours, n4w, n4h)
                };
                if let Ok(decoded) = decoded {
                    entry.entries.push((
                        decoded.y_mode,
                        decoded.angle_delta_y,
                        index.value(),
                        decoded.intra_joint_mode,
                    ));
                }
            }
            entry.key = Some(key);
            slot
        };
        table.slots[idx]
            .entries
            .iter()
            .find(|&&(y_mode, delta, ..)| y_mode == modes.y_mode && delta == modes.angle_delta)
            .map(|&(.., index, joint)| (index, joint))
            .ok_or(EncoderSyntaxError::Unsupported("luma mode and angle delta"))
    }

    pub(super) fn block_ctx(&self, leaf: &LeafBlock) -> (BlockCtx, Option<(usize, usize)>) {
        let (mi_rows, mi_cols) = self.mi_dimensions();
        let frame = FrameTileCtx::new(mi_cols, mi_rows, self.tools.bit_depth, self.chroma)
            .with_tile_bounds(self.tile.0.start, self.tile.1.start, self.tile.1.end);
        general_intra_block_ctx(&leaf.frontier, frame)
    }

    #[inline]
    pub(super) fn put(
        &mut self,
        symbols: &mut impl SymbolSink,
        selector: TileCdfSelector,
        value: usize,
    ) -> Result<()> {
        let value =
            u8::try_from(value).map_err(|_| EncoderSyntaxError::Unsupported("symbol value"))?;
        let row = self.tile_row(selector)?;
        symbols
            .symbol(row, Symbol::new(value))
            .map_err(rule("symbol write"))
    }
}

/// The sample bit depth of `seq`.
pub(super) const fn sequence_bit_depth(seq: &SequenceHeader) -> BitDepth {
    match seq.general.bit_depth_idc {
        BitDepthIdc::Eight => BitDepth::Eight,
        BitDepthIdc::Ten => BitDepth::Ten,
    }
}

/// The levels of a predicted block: every adjusted (at most 32x32) level zero.
pub(super) static ZERO_LEVELS: [i32; 1024] = [0; 1024];

const NO_LEAF: EncoderSyntaxError = EncoderSyntaxError::Unsupported("unplanned transform block");

/// `modes` of a `CHROMA_PART` leaf over its collocated luma mode (§ 5.20.5.3);
/// `modes` itself elsewhere.
///
/// # Errors
/// Returns [`EncoderSyntaxError::Unsupported`] for a luma-only tool (MRL,
/// FSC, DIP, palette) in a `CHROMA_PART` leaf.
impl LeafBlock {
    /// The collocated luma mode `(y_mode, angle_delta_y)` of a `CHROMA_PART` leaf.
    pub(crate) fn chroma_part_luma(&self) -> Option<(IntraMode, i8)> {
        match self.frontier.part() {
            DecodeBlockPart::ChromaPart {
                y_mode,
                angle_delta_y,
            } => Some((y_mode, angle_delta_y)),
            _ => None,
        }
    }
}

fn part_modes(leaf: &LeafBlock, modes: IntraModes) -> Result<IntraModes> {
    let DecodeBlockPart::ChromaPart {
        y_mode,
        angle_delta_y,
    } = leaf.frontier.part()
    else {
        return Ok(modes);
    };
    let collocated = IntraModes {
        y_mode,
        angle_delta: angle_delta_y,
        uv_mode: modes.uv_mode,
        ..IntraModes::DC
    };
    let luma_only = IntraModes {
        y_mode,
        angle_delta: angle_delta_y,
        ..modes
    };
    if luma_only != collocated {
        return Err(EncoderSyntaxError::Unsupported(
            "a luma-only tool in a CHROMA_PART leaf",
        ));
    }
    Ok(collocated)
}

/// The decoder's block modes of `modes` in `leaf` with luma `palette`.
fn block_modes(
    leaf: &LeafBlock,
    modes: IntraModes,
    intra_joint_mode: IntraJointMode,
    mrl: MrlSelection,
    palette: Option<LumaPalette>,
) -> Result<GeneralIntraBlockModes> {
    let luma = GeneralIntraLumaBlockMode {
        y_mode: modes.y_mode,
        angle_delta_y: modes.angle_delta,
        intra_joint_mode,
        mrl,
        fsc_mode: modes.fsc.into(),
        use_dip: modes.dip.is_some().into(),
        dip_transpose: modes.dip.is_some_and(|dip| dip.transpose).into(),
        dip_mode: modes.dip.map_or(0, |dip| dip.mode),
        use_dpcm_y: 0,
        dpcm_mode_y: 0,
    };
    if !leaf.has_chroma() {
        return Ok(GeneralIntraBlockModes::luma_only(luma).with_palette_y(palette));
    }
    let chroma = match modes.uv_mode {
        ChromaMode::Intra(uv_mode) => {
            let symbol = uv_mode_symbol(modes.y_mode, uv_mode)?;
            let (coeff_uv_mode, mode) = resolve_chroma_mode(modes.y_mode, symbol)
                .ok_or(EncoderSyntaxError::Unsupported("chroma mode"))?;
            GeneralIntraChromaBlockMode::Prediction {
                mode,
                coeff_uv_mode,
                dpcm: None,
            }
        }
        ChromaMode::Cfl { alpha_u, alpha_v } => {
            GeneralIntraChromaBlockMode::Cfl(CflParams::Explicit { alpha_u, alpha_v })
        }
        ChromaMode::CflDerived => GeneralIntraChromaBlockMode::Cfl(CflParams::DerivedAlpha),
        ChromaMode::Mhccp { direction } => GeneralIntraChromaBlockMode::Cfl(CflParams::Multi {
            direction: CflMultiDirection::from_symbol(direction)
                .ok_or(EncoderSyntaxError::Unsupported("MHCCP direction"))?,
        }),
    };
    Ok(GeneralIntraBlockModes::from_luma_chroma_palette(
        luma, chroma, palette,
    ))
}

/// The `uv_mode` symbol whose § 5.20.5.6 `get_intra_uv_mode_set` value is `uv_mode`.
fn uv_mode_symbol(y_mode: IntraMode, uv_mode: IntraMode) -> Result<u8> {
    (0u8..)
        .map_while(|symbol| get_intra_uv_mode_set(y_mode, symbol).map(|mode| (symbol, mode)))
        .find_map(|(symbol, mode)| (mode == uv_mode as u8).then_some(symbol))
        .ok_or(EncoderSyntaxError::Unsupported("chroma mode"))
}

/// Stack-allocated luma intra border samples for fast mode scoring without
/// planning or modifying the tile workspace.
pub(crate) struct FastIntraEdges {
    size: IntraRectBlockSize,
    bit_depth: BitDepth,
    backend: splot_core::simd::SimdBackend,
    /// `above[0]` is `top_left`, `above[1..=w+h]` is above + extended above-right.
    above: [u16; 129],
    /// `left[0]` is `top_left`, `left[1..=h+w]` is left + extended below-left.
    left: [u16; 129],
}

impl FastIntraEdges {
    /// Writes luma intra prediction for `(y_mode, angle_delta)` into `out`,
    /// returning `false` if this mode needs the full planned path.
    pub(crate) fn predict_luma(
        &self,
        y_mode: IntraMode,
        angle_delta: i8,
        out: &mut Vec<u16>,
    ) -> Result<bool> {
        if angle_delta != 0 {
            return Ok(false);
        }
        let (w, h) = (self.size.width(), self.size.height());
        out.resize(w * h, 0);
        match y_mode {
            IntraMode::Dc => {
                let dc = predict_intra_dc_rect_value(
                    self.bit_depth,
                    self.size,
                    IntraDcEdges::new(Some(&self.left[1..=h]), Some(&self.above[1..=w])),
                )
                .map_err(rule("fast intra dc"))?;
                out.fill(dc);
            }
            IntraMode::Vertical => predict_intra_cardinal_directional_rect_into(
                self.bit_depth,
                self.size,
                IntraCardinalDirection::Vertical,
                IntraDirectionalAngleEdges::above(&self.above[1..=w]),
                out,
                w,
            )
            .map_err(rule("fast intra vertical"))?,
            IntraMode::Horizontal => predict_intra_cardinal_directional_rect_into(
                self.bit_depth,
                self.size,
                IntraCardinalDirection::Horizontal,
                IntraDirectionalAngleEdges::left(&self.left[1..=h]),
                out,
                w,
            )
            .map_err(rule("fast intra horizontal"))?,
            IntraMode::Paeth => predict_intra_paeth_rect_into_with(
                self.backend,
                if w * h >= 1024 {
                    crate::kernel_selection()
                } else {
                    splot_recon::KernelSelection::default()
                },
                self.bit_depth,
                self.size,
                IntraPaethEdges::new(&self.left[1..=h], &self.above[1..=w], self.above[0]),
                out,
                w,
            )
            .map_err(rule("fast intra paeth"))?,
            IntraMode::Smooth | IntraMode::SmoothVertical | IntraMode::SmoothHorizontal => {
                let mode = match y_mode {
                    IntraMode::Smooth => IntraSmoothMode::Smooth,
                    IntraMode::SmoothVertical => IntraSmoothMode::SmoothVertical,
                    _ => IntraSmoothMode::SmoothHorizontal,
                };
                predict_intra_smooth_rect_into_with(
                    self.backend,
                    splot_recon::KernelSelection::default(),
                    self.bit_depth,
                    self.size,
                    mode,
                    IntraSmoothEdges::new(&self.left[1..=h + 1], &self.above[1..=w + 1]),
                    out,
                    w,
                )
                .map_err(rule("fast intra smooth"))?;
            }
            IntraMode::D45 | IntraMode::D67 | IntraMode::D203 => {
                let angle = match y_mode {
                    IntraMode::D45 => IntraDirectionalAngle::D45,
                    IntraMode::D67 => IntraDirectionalAngle::D67,
                    _ => IntraDirectionalAngle::D203,
                };
                let edges = if angle.uses_above_edge() {
                    IntraDirectionalAngleEdges::above(&self.above[1..=w + h])
                } else {
                    IntraDirectionalAngleEdges::left(&self.left[1..=h + w])
                };
                predict_intra_directional_angle_rect_into_with(
                    self.backend,
                    splot_recon::KernelSelection::default(),
                    self.bit_depth,
                    self.size,
                    angle,
                    edges,
                    out,
                    w,
                )
                .map_err(rule("fast intra angle"))?;
            }
            IntraMode::D113 | IntraMode::D135 | IntraMode::D157 => {
                let angle = match y_mode {
                    IntraMode::D113 => IntraMiddleDirectionalAngle::D113,
                    IntraMode::D135 => IntraMiddleDirectionalAngle::D135,
                    _ => IntraMiddleDirectionalAngle::D157,
                };
                predict_intra_middle_directional_angle_rect_into_with(
                    self.backend,
                    splot_recon::KernelSelection::default(),
                    self.bit_depth,
                    self.size,
                    angle,
                    IntraMiddleDirectionalAngleEdges::both(&self.left[..=h], &self.above[..=w]),
                    out,
                    w,
                )
                .map_err(rule("fast intra middle"))?;
            }
        }
        Ok(true)
    }
}

impl IntraTileSyntax {
    /// Reads interior luma border samples for fast mode evaluation without
    /// running neighbour mode reconstruction or residual planning. Returns
    /// `None` at tile/frame borders so those rare blocks use [`Self::plan_leaf`].
    pub(crate) fn fast_luma_intra_edges(&self, leaf: &LeafBlock) -> Result<Option<FastIntraEdges>> {
        if leaf.is_chroma_part() || self.tools.lossless {
            return Ok(None);
        }
        let (tile_rows, tile_cols) = self.tile_ranges();
        if leaf.frontier.r <= tile_rows.start || leaf.frontier.c <= tile_cols.start {
            return Ok(None);
        }
        let (w, h) = leaf.dimensions()?;
        let Ok(size) = IntraRectBlockSize::new(w.ilog2() as u8, h.ilog2() as u8) else {
            return Ok(None);
        };
        let (x, y) = (leaf.col4() * 4, leaf.row4() * 4);
        let ws = &self.recon.workspace;
        let st = ws
            .plane(PlaneId::Y)
            .map_err(rule("fast intra plane"))?
            .storage_size();
        if x + w > st.width() || y + h > st.height() {
            return Ok(None);
        }
        let mut dc_edges = CurrentFrameIntraEdges::default();
        ws.intra_dc_edges_for_rect_into(PlaneId::Y, x, y, size, &mut dc_edges)
            .map_err(rule("fast intra edges"))?;
        let (Some(left_sl), Some(above_sl)) = (dc_edges.left_samples(), dc_edges.above_samples())
        else {
            return Ok(None);
        };
        if left_sl.len() < h || above_sl.len() < w {
            return Ok(None);
        }
        let top_left = ws
            .reconstructed_sample(PlaneId::Y, x - 1, y - 1)
            .map_err(rule("fast intra corner"))?;
        let mut above = [0u16; 129];
        let mut left = [0u16; 129];
        above[0] = top_left;
        left[0] = top_left;
        above[1..=w].copy_from_slice(&above_sl[..w]);
        left[1..=h].copy_from_slice(&left_sl[..h]);
        let tile_end_x = tile_cols.end * 4;
        let sb_px = self.sb_size4 * 4;
        let ar_avail = if y.is_multiple_of(sb_px) && x + w < tile_end_x {
            (tile_end_x - (x + w)).min(h)
        } else {
            0
        };
        let mut last_above = above[w];
        for i in 0..h {
            let sx = x + w + i;
            if i < ar_avail && sx < st.width() {
                last_above = ws
                    .reconstructed_sample(PlaneId::Y, sx, y - 1)
                    .map_err(rule("fast intra above-right"))?;
            }
            above[1 + w + i] = last_above;
        }
        let last_left = left[h];
        left[1 + h..=h + w].fill(last_left);
        Ok(Some(FastIntraEdges {
            size,
            bit_depth: self.tools.bit_depth,
            backend: self.backend,
            above,
            left,
        }))
    }

    /// The intra neighbour facts the mode syntax of `leaf` reads.
    pub(super) fn intra_neighbours(&self, leaf: &LeafBlock) -> IntraNeighbours {
        let (n4w, n4h) = leaf_size4(leaf);
        self.mi_sizes
            .intra_neighbours(leaf.frontier.r, leaf.frontier.c, n4w, n4h)
    }
}

const fn leaf_size4(leaf: &LeafBlock) -> (usize, usize) {
    let size = leaf.frontier.b_size;
    (size.num_4x4_wide(), size.num_4x4_high())
}

fn literal(symbols: &mut impl SymbolSink, value: usize, bits: u32) -> Result<()> {
    symbols
        .literal(value as u32, bits)
        .map_err(rule("symbol write"))
}

fn plane_id(plane: usize) -> Result<PlaneId> {
    [PlaneId::Y, PlaneId::U, PlaneId::V]
        .get(plane)
        .copied()
        .ok_or(EncoderSyntaxError::Unsupported("plane index"))
}
