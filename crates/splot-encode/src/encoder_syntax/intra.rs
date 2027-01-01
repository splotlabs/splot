// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Intra modes, prediction, and reconstruction of the encoder facade.
//!
//! A leaf is planned with the decoder's own residual plan; each transform block
//! then predicts and reconstructs through the decoder's per-unit kernel
//! dispatch, so the encoder never assembles edges or prediction itself.

use core::ops::Range;

use crate::rd::coeff_rate::RateSink;
use crate::rd::{Bits, row_costs};
use crate::symbol_encoder::SymbolSink;
use splot_core::headers::frame::{FrameHeaderCore, TxMode};
use splot_core::headers::sequence::{BitDepthIdc, ChromaFormatIdc, SequenceHeader};
use splot_core::symbol::Symbol;
use splot_recon::{BitDepth, IntraRectBlockSize, PlaneId, QmFrameLevels, QuantizerDeltas};

use super::intra_plan::GeneralIntraResidualPlan;
use super::palette::{Palette, PlannedPalette, unit_map};
use super::samples::FastIntraBlock;
use super::{
    EncoderSyntaxError, IntraMode, IntraTileSyntax, Ist, LeafBlock, Result, TileEnd, TileRecon,
    TransformBlock, TxPartition, block_eob, rule, tx_log2,
};
use splot_decode::codec_shared::filters::wienerns_lr::intrabc_records::frame_allows_intrabc;
use splot_decode::codec_shared::pipeline::general_intra::{
    general_intra_block_ctx, general_intra_chroma_tools, inherited_chroma_angle_delta,
    luma_transform_type_context, rect_chroma_plan, rect_luma_plan, sequence_cfl_ds_filter_index,
};
use splot_decode::codec_shared::prediction::intra_edge::IntraEdgeCtx;
use splot_decode::codec_shared::residual::pipeline::ResidualPlanInput;
use splot_decode::codec_shared::tile::block_context::{BlockCtx, FrameTileCtx};
use splot_decode::codec_shared::tile_payload::block_decoded_state::TileBlockDecodedState;
use splot_decode::codec_shared::tile_payload::cdf::TileCdfSelector;
use splot_decode::codec_shared::tile_payload::cdf::block_context::{
    IntraJointMode, MODE_INDEX_COUNT, MrlSelection, chroma_mode_symbol, uv_mode_ctx,
};
use splot_decode::codec_shared::tile_payload::general_intra_block::{
    CFL_EXPLICIT, CHROMA_MODE_COUNT, CflMultiDirection, CflParams, FIRST_MODE_COUNT,
    GeneralIntraBlockModes, GeneralIntraChromaBlockMode, GeneralIntraChromaToolConfig,
    GeneralIntraLumaBlockMode, SECOND_MODE_COUNT, UV_MODE_IDX_BITS, Y_SECOND_MODE_BITS,
    cfl_allowed_for_chroma_mode, cfl_alpha_u_ctx, cfl_alpha_v_ctx, cfl_mh_dir_size_group,
    mhccp_allowed_for_chroma_mode,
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

/// `cfl_index` value `CFL_DERIVED_ALPHA` (§ 6.19.7.25 Table 6.26).
const CFL_DERIVED_ALPHA: u8 = 1;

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

    fn joint_mode(&self) -> Result<IntraJointMode> {
        IntraJointMode::from_y_mode(self.y_mode, self.angle_delta)
            .ok_or(EncoderSyntaxError::Unsupported("luma mode and angle delta"))
    }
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
        let Some((tx_mode, reduced_tx_set)) = tail else {
            return Err(EncoderSyntaxError::Unsupported("incomplete header"));
        };
        let (intra, tq) = (&seq.intra, &seq.transform_quant_entropy);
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
                .map(|quant| {
                    splot_decode::codec_shared::prediction::inter::effective_quantizer_deltas(
                        seq, quant,
                    )
                })
                .unwrap_or(ZERO_QUANTIZER_DELTAS),
        })
    }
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

/// The state the prediction of a planned leaf reads.
pub(super) struct Recon {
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

    /// The prediction state of the tile over luma 4x4 `rows` and `cols`.
    pub(super) fn new(
        chroma: ChromaFormatIdc,
        (rows, cols): (Range<usize>, Range<usize>),
        sb_size4: usize,
    ) -> Result<Self> {
        let (sub_x, sub_y) = chroma.subsampling();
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

    /// Plans and predicts U and V of `leaf` with `IntraModes::DC` and
    /// `enable_ibp` off so CfL reads flat § 7.13.5 DC samples rather than
    /// IBP-blended edges.
    fn plan_predict_chroma_flat_dc(&mut self, leaf: &LeafBlock) -> Result<Vec<TransformBlock>> {
        let ibp = self.tools.enable_ibp;
        self.tools.enable_ibp = false;
        let res = (|| {
            let blocks = self.plan_leaf(leaf, IntraModes::DC)?;
            for (index, &tx) in blocks.iter().enumerate() {
                if tx.plane == 1 || tx.plane == 2 {
                    self.predict(index)?;
                }
            }
            Ok(blocks)
        })();
        self.tools.enable_ibp = ibp;
        res
    }

    /// Flat non-IBP DC sample of U and V for `leaf` (the CfL DC pivot).
    pub(crate) fn flat_chroma_dc(&mut self, leaf: &LeafBlock) -> Result<Option<[i32; 2]>> {
        let blocks = self.plan_predict_chroma_flat_dc(leaf)?;
        let (mut u, mut v) = (None, None);
        for tx in &blocks {
            if tx.plane == 1 {
                u = Some(self.samples.first_sample(tx)?);
            } else if tx.plane == 2 {
                v = Some(self.samples.first_sample(tx)?);
            }
        }
        Ok(u.zip(v).map(|(du, dv)| [du, dv]))
    }

    /// Single-pass explicit CfL SATD table for `alpha in -8..=8` across U and V.
    pub(crate) fn cfl_alpha_satds(
        &mut self,
        leaf: &LeafBlock,
    ) -> Result<Option<([u64; 17], [u64; 17])>> {
        if !self.cfl_allowed(leaf) {
            return Ok(None);
        }
        let blocks = self.plan_predict_chroma_flat_dc(leaf)?;
        let (sub_x, sub_y) = self.chroma.subsampling();
        let tile_top = (self.tile.0.start * 4) >> u8::from(sub_y);
        let tile_left = (self.tile.1.start * 4) >> u8::from(sub_x);
        let (mut sum_u, mut sum_v) = ([0u64; 17], [0u64; 17]);
        let mut any = false;
        let mut u_blocks = blocks.iter().filter(|tx| tx.plane == 1);
        let mut v_blocks = blocks.iter().filter(|tx| tx.plane == 2);
        while let (Some(tx_u), Some(tx_v)) = (u_blocks.next(), v_blocks.next()) {
            let dc_u = self.samples.first_sample(tx_u)?;
            let dc_v = self.samples.first_sample(tx_v)?;
            let has_edges = (tx_u.y > tile_top, tx_u.x > tile_left);
            let (tu, tv) = self.samples.cfl_alpha_satds_for(
                tx_u,
                tx_v,
                (dc_u, dc_v),
                (self.tools.cfl_ds_filter_index, self.sb_size4),
                has_edges,
            )?;
            for i in 0..17 {
                sum_u[i] += tu[i];
                sum_v[i] += tv[i];
            }
            any = true;
        }
        Ok(any.then_some((sum_u, sum_v)))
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
        symbols: &mut dyn SymbolSink,
    ) -> Result<()> {
        let modes = part_modes(leaf, modes)?;
        self.write_y_uv_modes(leaf, modes, symbols)?;
        self.write_palette_mode_info(leaf, modes, symbols)?;
        self.write_dip(leaf, modes, symbols)
    }

    /// Writes only the luma intra mode syntax (`y_mode`, `fsc_mode`, palette, DIP).
    pub(crate) fn write_luma_intra_modes(
        &mut self,
        leaf: &LeafBlock,
        modes: IntraModes,
        symbols: &mut dyn SymbolSink,
    ) -> Result<()> {
        let modes = part_modes(leaf, modes)?;
        if !leaf.is_chroma_part() {
            self.write_y_modes(leaf, modes, symbols)?;
        }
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
        symbols: &mut dyn SymbolSink,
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
        symbols: &mut dyn SymbolSink,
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
        symbols: &mut dyn SymbolSink,
    ) -> Result<()> {
        let neighbours = self.intra_neighbours(leaf);
        let ctx = neighbours.y_mode_index_ctx();
        let (w, h) = leaf_size4(leaf);
        let mode_idx = modes
            .joint_mode()?
            .y_mode_index(neighbours.joint_modes(), w, h);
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
                neighbours.fsc_mode_ctx()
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

    /// The rates of the luma modes of `leaf` with the rows as they stand.
    /// Rates of the luma modes of `leaf` for SATD ranking, always collecting
    /// mandatory `MrlIndex` and `UseDip` defaults while gating non-default
    /// `mrl`, `dip`, and `fsc` trials.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] for a CDF table defect.
    pub(crate) fn luma_mode_rates_for(
        &mut self,
        leaf: &LeafBlock,
        (mrl_on, dip_on, fsc_on): (bool, bool, bool),
    ) -> Result<LumaModeRates> {
        let neighbours = self.intra_neighbours(leaf);
        let ctx = neighbours.y_mode_index_ctx();
        let set = self.symbol_rates(TileCdfSelector::YModeSet)?;
        let index: [Bits; MODE_INDEX_COUNT as usize] =
            self.symbol_rates(TileCdfSelector::YModeIndex { ctx })?;
        let offset: [Bits; FIRST_MODE_COUNT - MODE_INDEX_COUNT as usize + 1] =
            self.symbol_rates(TileCdfSelector::YModeOffset { ctx })?;
        let last = index.len() - 1;
        let first = core::array::from_fn(|mode| match mode.checked_sub(last) {
            Some(far) => index[last] + offset[far],
            None => index[mode],
        });
        let mrl = if self.tools.enable_mrls {
            let ctx = neighbours.mrl_index_ctx();
            let index = self.symbol_rates(TileCdfSelector::MrlIndex { ctx })?;
            let secondary = if mrl_on {
                let ctx = neighbours.mrl_sec_index_ctx();
                Some(self.symbol_rates(TileCdfSelector::MrlSecIndex { ctx })?)
            } else {
                None
            };
            Some((index, secondary))
        } else {
            None
        };
        let dip = if self.dip_allowed(leaf, IntraModes::DC) {
            let ctx = neighbours.use_dip_ctx();
            let use_dip = self.symbol_rates(TileCdfSelector::UseDip { ctx })?;
            let dip_mode = if dip_on {
                Some(self.symbol_rates(TileCdfSelector::DipMode)?)
            } else {
                None
            };
            Some((use_dip, dip_mode))
        } else {
            None
        };
        let fsc = if fsc_on && self.fsc_allowed(leaf) {
            let ctx = if !self.inter_frame() || !leaf.frontier.is_mixed_region() {
                neighbours.fsc_mode_ctx()
            } else {
                INTER_FSC_MODE_CONTEXT
            };
            let bsize_group = fsc_bsize_group(leaf.frontier.b_size);
            Some(self.symbol_rates(TileCdfSelector::FscMode { ctx, bsize_group })?)
        } else {
            None
        };
        Ok(LumaModeRates {
            neighbours: neighbours.joint_modes(),
            size4: leaf_size4(leaf),
            set,
            first,
            mrl,
            dip,
            fsc,
        })
    }

    pub(crate) fn luma_mode_rates(&mut self, leaf: &LeafBlock) -> Result<LumaModeRates> {
        self.luma_mode_rates_for(leaf, (true, true, true))
    }

    /// The rate of each symbol of a row. The row stays as it is, so the journal
    /// does not see it.
    pub(super) fn symbol_rates<const N: usize>(
        &mut self,
        selector: TileCdfSelector,
    ) -> Result<[Bits; N]> {
        let row = self.cdfs.row_mut(selector).map_err(rule("CDF row"))?;
        let mut costs = row_costs(row);
        Ok([(); N].map(|()| costs.next().unwrap_or(Bits::IMPOSSIBLE)))
    }

    /// The rate of the chroma mode of `modes` with the rows as they stand, for
    /// the leaf that was planned last.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for a mode the leaf cannot code.
    pub(crate) fn chroma_mode_rate(&mut self, leaf: &LeafBlock, modes: IntraModes) -> Result<Bits> {
        let mut rate = RateSink::frozen();
        self.without_cdf_journal(|syntax| syntax.write_uv_modes(leaf, modes, &mut rate))?;
        Ok(rate.bits)
    }

    fn write_uv_modes(
        &mut self,
        leaf: &LeafBlock,
        modes: IntraModes,
        symbols: &mut dyn SymbolSink,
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
                let symbol = usize::from(chroma_mode_symbol(modes.y_mode, uv_mode).0);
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
        self.plan_stamps(leaf);
        self.sync_chroma_segment(leaf);
        self.plan_cctx(leaf);
        self.fsc_leaf = modes.fsc;
        let (block_ctx, _) = self.block_ctx(leaf);
        let joint = modes.joint_mode()?;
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

    /// Predicts planned transform block `index` into the frame.
    ///
    /// The block is not marked decoded, so predicting candidate modes leaves the
    /// availability of later blocks unchanged.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] without a planned block `index`.
    pub fn predict(&mut self, index: usize) -> Result<()> {
        let tx = self.unit(index)?;
        let (log2_w, log2_h) = tx_log2(tx.tx_size)?;
        let zeros = &ZERO_LEVELS[..1 << (log2_w.min(5) + log2_h.min(5))];
        self.reconstruct_with(index, (zeros, 0), &tx, false)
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

    /// Marks planned transform block `index` decoded. A chroma block is marked
    /// only in a lossless frame; elsewhere the leaf publishes its chroma.
    fn publish_unit(&mut self, index: usize) -> Result<()> {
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

    /// [`Self::reconstruct`] with the transform type and secondary transform
    /// of `coded`, planned block `index` as the decoder reads or infers them
    /// for these levels.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for a level count that does not match the
    /// block, a `coded` block elsewhere, or without a planned block `index`.
    pub fn reconstruct_as(
        &mut self,
        index: usize,
        coded: &TransformBlock,
        levels: &[i32],
    ) -> Result<()> {
        self.reconstruct_as_inner(index, coded, levels, None, false)
    }

    /// [`Self::reconstruct_as`] for the known `eob` of `levels`. `predicted`
    /// tells that the samples of the block hold what [`Self::predict`] left
    /// there, so only the residual is added. A facade that replays coded
    /// blocks without samples only marks the block.
    pub(crate) fn reconstruct_coded(
        &mut self,
        index: usize,
        coded: &TransformBlock,
        (levels, eob): (&[i32], usize),
        predicted: bool,
    ) -> Result<()> {
        if self.skip_pixel_recon || (predicted && eob == 0) {
            return self.publish_unit(index);
        }
        self.reconstruct_as_inner(index, coded, levels, Some(eob), predicted)
    }

    fn reconstruct_as_inner(
        &mut self,
        index: usize,
        coded: &TransformBlock,
        levels: &[i32],
        known_eob: Option<usize>,
        predicted: bool,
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
            let zeros = &ZERO_LEVELS[..width * height];
            self.reconstruct_with(index, (zeros, 0), &coded, predicted)?;
        } else {
            let eob = match known_eob {
                Some(eob) => eob,
                None => block_eob(self.backend, &coded, levels)?,
            };
            let mut quant_buf = core::mem::take(&mut self.residual.quant);
            let res = self
                .decoder_quant_into(&coded, levels, Some(eob), &mut quant_buf)
                .and_then(|quant| self.reconstruct_with(index, (quant, eob), &coded, predicted));
            self.residual.quant = quant_buf;
            res?;
        }
        self.publish_unit(index)
    }

    /// Reconstructs the planned U and V blocks `indices` of one position from
    /// their row-major adjusted `levels` with the `cctx` of `u_coded`
    /// (nonzero) and the transform type of both.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for blocks the decoder cannot pair or
    /// without planned blocks.
    pub fn reconstruct_cctx_pair(
        &mut self,
        indices: [usize; 2],
        u_coded: &TransformBlock,
        levels: [&[i32]; 2],
    ) -> Result<()> {
        self.reconstruct_coded_cctx_pair(indices, u_coded, levels, false)
    }

    /// [`Self::reconstruct_cctx_pair`], where `predicted` tells that the
    /// samples of both blocks hold what [`Self::predict`] left there. A facade
    /// that replays coded blocks without samples only marks the blocks.
    pub(crate) fn reconstruct_coded_cctx_pair(
        &mut self,
        [u_index, v_index]: [usize; 2],
        u_coded: &TransformBlock,
        [u_levels, v_levels]: [&[i32]; 2],
        predicted: bool,
    ) -> Result<()> {
        if self.skip_pixel_recon {
            self.publish_unit(u_index)?;
            return self.publish_unit(v_index);
        }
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
            block_eob(self.backend, &u, u_levels)?,
            block_eob(self.backend, &v, v_levels)?,
        );
        let segment = usize::from(self.leaf_segment());
        let Recon {
            block_decoded,
            leaf,
            ..
        } = &mut self.recon;
        let leaf = leaf.as_ref().ok_or(NO_LEAF)?;
        let [u_index, v_index] = [leaf.plan_index(u_index)?, leaf.plan_index(v_index)?];
        let _quant = self.tools.quant_scopes(segment);
        leaf.plan
            .reconstruct_cctx_pair(
                &mut self.samples,
                [(u_index, u_levels, u_eob), (v_index, v_levels, v_eob)],
                (u.tx_type as usize, usize::from(u.cctx)),
                block_decoded,
                (self.tools.qindex, leaf.intra_edge, leaf.luma_context),
                predicted,
            )
            .map_err(rule("CCTX reconstruction"))
    }

    /// Publishes a coded leaf into the neighbour, smoothness, and `BlockDecoded` state.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for an invalid geometry or mode.
    pub fn publish_intra_leaf(&mut self, leaf: &LeafBlock, modes: IntraModes) -> Result<()> {
        let modes = part_modes(leaf, modes)?;
        let mut joint = modes.joint_mode()?;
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

    /// The reconstruction and the tile's final CDFs and motion records.
    pub(crate) fn finish(self) -> (TileRecon, TileEnd) {
        let motion = self
            .inter
            .as_ref()
            .map(|inter| inter.tile.temporal_records(self.backend))
            .unwrap_or_default();
        let segment_ids = self.segments.map(|segments| segments.ids);
        (
            self.samples.into_recon(),
            TileEnd {
                cdfs: self.cdfs,
                motion,
                segment_ids,
            },
        )
    }

    /// The tile's final CDFs and motion records without returning the workspace.
    pub(crate) fn finish_replay(self) -> TileEnd {
        self.finish().1
    }

    fn reconstruct_with(
        &mut self,
        index: usize,
        (quant, eob): (&[i32], usize),
        coded: &TransformBlock,
        predicted: bool,
    ) -> Result<()> {
        let use_tcq = self.uses_tcq(coded);
        let (tx_type, ist) = (coded.tx_type, coded.ist.syntax(false));
        let (log2_w, log2_h) = tx_log2(coded.tx_size)?;
        let segment = usize::from(self.leaf_segment());
        let Recon {
            block_decoded,
            leaf,
            ..
        } = &mut self.recon;
        let leaf = leaf.as_ref().ok_or(NO_LEAF)?;
        let palette_map = match coded.plane {
            0 if !predicted => unit_map(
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
                &mut self.samples,
                (unit_index, quant, eob),
                (tx_type as usize, self.tools.lossless, use_tcq, ist),
                (palette_map, predicted),
                block_decoded,
                (self.tools.qindex, leaf.intra_edge, leaf.luma_context),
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
    pub(crate) fn planned_luma_context(&self) -> Result<LumaTransformTypeContext> {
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
        symbols: &mut dyn SymbolSink,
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
        symbols: &mut dyn SymbolSink,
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

    pub(super) fn block_ctx(&self, leaf: &LeafBlock) -> (BlockCtx, Option<(usize, usize)>) {
        let (mi_rows, mi_cols) = self.mi_dimensions();
        let frame = FrameTileCtx::new(mi_cols, mi_rows, self.tools.bit_depth, self.chroma)
            .with_tile_bounds(self.tile.0.start, self.tile.1.start, self.tile.1.end);
        general_intra_block_ctx(&leaf.frontier, frame)
    }

    #[inline]
    pub(super) fn put(
        &mut self,
        symbols: &mut dyn SymbolSink,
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
        ChromaMode::Intra(uv_mode) => GeneralIntraChromaBlockMode::Prediction {
            mode: chroma_mode_symbol(modes.y_mode, uv_mode).1,
            coeff_uv_mode: uv_mode as u8,
            dpcm: None,
        },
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

impl IntraTileSyntax {
    /// Whether the frame is coded losslessly (`CodedLossless`, § 5.18.6.1).
    #[must_use]
    #[inline]
    pub(crate) const fn is_lossless(&self) -> bool {
        self.tools.lossless
    }

    /// Whether `enable_ibp` applies to `Dc` and angular luma modes.
    #[must_use]
    #[inline]
    pub(crate) const fn ibp_enabled(&self) -> bool {
        self.tools.enable_ibp
    }

    /// The luma of `leaf` for [`Samples::fast_intra_costs`]; `None` at the
    /// borders of the tile and the frame, where the rare block needs
    /// [`Self::plan_leaf`].
    pub(crate) fn fast_intra_block(&self, leaf: &LeafBlock) -> Result<Option<FastIntraBlock>> {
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
        let stored = self.samples.info().storage_luma_size();
        if x + w > stored.width() || y + h > stored.height() {
            return Ok(None);
        }
        let (col, row) = (leaf.col4() % self.sb_size4, leaf.row4() % self.sb_size4);
        let decoded = &self.recon.block_decoded;
        let above_right = 4 * decoded.count_top_right_avail(0, col, row, w / 4);
        let below_left = 4 * decoded.count_bottom_left_avail(0, col, row, h / 4);
        let right = (tile_cols.end * 4).min(stored.width());
        let bottom = (tile_rows.end * 4).min(stored.height());
        let (max_ar, max_bl) =
            if (w > (h << 2) || h > (w << 2)) && self.dip_allowed(leaf, IntraModes::DC) {
                (h.max(w >> 2), w.max(h >> 2))
            } else {
                (h, w)
            };
        Ok(Some(FastIntraBlock {
            x,
            y,
            size,
            above_right: above_right.min(max_ar).min(right.saturating_sub(x + w)),
            below_left: below_left.min(max_bl).min(bottom.saturating_sub(y + h)),
            enable_ibp: self.tools.enable_ibp,
        }))
    }

    /// The intra neighbour facts the mode syntax of `leaf` reads.
    pub(super) fn intra_neighbours(&self, leaf: &LeafBlock) -> IntraNeighbours {
        let (n4w, n4h) = leaf_size4(leaf);
        self.mi_sizes
            .intra_neighbours(leaf.frontier.r, leaf.frontier.c, n4w, n4h)
    }
}

/// The rates of the luma modes of one leaf, without the symbols that do not
/// depend on the mode and without the flags of palettes and DIP, which only DC
/// has. A rate follows the place in the mode list, where the directions of the
/// neighbours stand before the others: 1 to 3 bits for DC, 8 or more at the end.
pub(crate) struct LumaModeRates {
    neighbours: [IntraJointMode; 2],
    size4: (usize, usize),
    set: [Bits; 4],
    first: [Bits; FIRST_MODE_COUNT],
    /// The rates of the reference line and of its second line, if the frame has
    /// a choice of lines.
    mrl: Option<([Bits; 4], Option<[Bits; 2]>)>,
    /// The rates of `use_dip` and `dip_mode`, when the leaf allows DIP.
    dip: Option<([Bits; 2], Option<[Bits; 6]>)>,
    /// The rate of `fsc_mode`, when the leaf allows FSC.
    fsc: Option<[Bits; 2]>,
}

impl LumaModeRates {
    /// The rate of `modes`.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Unsupported`] for a mode without a place in
    /// the list.
    #[inline]
    pub(crate) fn of(&self, modes: IntraModes) -> Result<Bits> {
        let (w, h) = self.size4;
        let index = modes.joint_mode()?.y_mode_index(self.neighbours, w, h);
        let mut bits = match index.checked_sub(FIRST_MODE_COUNT) {
            None => self.set[0] + self.first[index],
            Some(second) => {
                self.set[1 + second / SECOND_MODE_COUNT] + Bits::whole(Y_SECOND_MODE_BITS)
            }
        };
        if let Some(fsc) = &self.fsc {
            bits += fsc[usize::from(modes.fsc)];
        }
        if let Some((index, secondary)) = &self.mrl
            && modes.y_mode.is_directional()
        {
            bits += index[usize::from(modes.mrl.index)];
            if modes.mrl.index > 0 {
                let secondary = secondary
                    .as_ref()
                    .ok_or(EncoderSyntaxError::Unsupported("MRL secondary"))?;
                bits += secondary[usize::from(modes.mrl.secondary)];
            }
        }
        if let Some((use_dip, dip_mode)) = &self.dip
            && modes.y_mode == IntraMode::Dc
            && modes.palette.is_none()
        {
            bits += use_dip[usize::from(modes.dip.is_some())];
            if let Some(dip) = modes.dip {
                let dip_mode = dip_mode
                    .as_ref()
                    .ok_or(EncoderSyntaxError::Unsupported("DIP mode"))?;
                let mode = dip_mode
                    .get(usize::from(dip.mode))
                    .copied()
                    .ok_or(EncoderSyntaxError::Unsupported("DIP mode"))?;
                bits += Bits::whole(1) + mode;
            }
        }
        Ok(bits)
    }
}

const fn leaf_size4(leaf: &LeafBlock) -> (usize, usize) {
    let size = leaf.frontier.b_size;
    (size.num_4x4_wide(), size.num_4x4_high())
}

fn literal(symbols: &mut dyn SymbolSink, value: usize, bits: u32) -> Result<()> {
    symbols
        .literal(value as u32, bits)
        .map_err(rule("symbol write"))
}

pub(super) fn plane_id(plane: usize) -> Result<PlaneId> {
    [PlaneId::Y, PlaneId::U, PlaneId::V]
        .get(plane)
        .copied()
        .ok_or(EncoderSyntaxError::Unsupported("plane index"))
}
