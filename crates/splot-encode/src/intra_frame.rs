// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Frame coding: the RD partition and mode search of each superblock, with
//! intra and single-reference inter leaves, residual coding, and the temporal
//! unit of a key or inter frame.

use std::sync::Arc;

use crate::encoder_syntax::{
    BruMode, EncoderReferences, IntraTileSyntax, Ist, LeafBlock, Palette, ParityHiding, Partition,
    PartitionNode, TransformBlock, TxType, recon_params_for_segment, tile_count, tx_log2,
};
use crate::headers::{
    EncoderStreamParams, EncoderToolFlags, FrameFilmGrain, FrameFilterParams, FrameTiles, SeqTiles,
    build_encoder_sequence_header,
};
#[cfg(test)]
use splot_core::headers::frame::FrameHeaderCore;
use splot_core::headers::frame::{
    CoreSeqView, FrameSize, InterpolationFilter, RESTRICTED_ORDER_HINT, TipGlobalMv,
};
use splot_core::headers::sequence::{
    BitDepthIdc, CdefOnSkipTxfm, ChromaFormatIdc, LcrId, SequenceHeader, SuperblockSize,
};
use splot_core::types::ExtendedLayerId;
use splot_parallel::WorkerPool;
use splot_parallel::prelude::*;
use splot_recon::{
    BitDepth, CCTX_MTX, DequantBlockParams, PixelFormat, PlaneId, secondary_transform_layout,
};

use crate::bru::{self, BruPrepared};
use crate::cfl_filter::cfl_ds_filter;
use crate::config::{Config, TileLayout};
use crate::encoder::{CodedFrame, FrameCoder};
pub(crate) use crate::error::coding;
use crate::error::{Error, Result};
use crate::frame::SourceFrame;
pub(crate) use crate::frame::visible_planes;
use crate::gop::{self, GopFrame, TipFrameChoice};
use crate::grain;
use crate::intrabc::BvSearch;
use crate::kernels::rdoq::{CoeffRates, RdoqBlock, hide_parity, parity_moves, rdoq};
use crate::kernels::tcq::{TcqScratch, tcq};
use crate::kernels::{BlockDims, ForwardTransform2d, Quantizer, kernels};
use crate::level::removal_timing_obu;
use crate::loop_filter::{CodedTile, FilteredFrame, FirstPass, FrameDecisions, finish_frame};
use crate::mode_decision::two_pass_partition;
use crate::motion_search::MotionSearch;
pub(crate) use crate::padded_source::PaddedSource;
use crate::palette::PaletteSearch;
use crate::preset::{CoeffLevel, FrameKind, PresetContext, PresetParams, ResolutionClass};
use crate::rate_control::FrameType;
use crate::rd::coeff_rate::{CdfCoeffRates, RateSink, RowCaches, block_rate};
use crate::rd::{Bits, Lambda, RdCost};
use crate::screen::is_screen_content;
use crate::tile_writer::coeffs::eob;
use crate::tile_writer::{
    KeyFrameTileWriter, PartitionTree, ResidualCoder, SuperblockDecision, TileWriterError,
    TransformDecision,
};
use crate::tpl;
use crate::tx_choice;
use crate::user_qm;
use crate::wavefront;

/// The TCQ trellis multiplier in percent of the RDOQ one: measured best near
/// 60 on park_joy and paris (100 loses 0.7-1.1% BD-rate), while RDOQ itself
/// loses at 60.
const TCQ_LAMBDA_PERCENT: u64 = 60;
/// Quantizer deadzone in Q8 (`128` rounds to nearest).
const DEADZONE_ROUNDING_Q8: u32 = 96;

/// Codes key frames and inter frames.
pub(crate) struct IntraFrameCoder {
    params: EncoderStreamParams,
    pub(crate) sequence: SequenceHeader,
    pub(crate) view: CoreSeqView,
    pub(crate) bit_depth: BitDepth,
    pub(crate) chroma: PixelFormat,
    preset: PresetParams,
    /// The preset row a screen-content sequence switches to; `None` keeps
    /// [`Self::preset`].
    screen: Option<PresetParams>,
    pub(crate) references: EncoderReferences,
    /// The global atlas and local LCR/OPS OBUs placed before every key-frame
    /// sequence header (§ 7.3.6, § 7.3.7); empty when neither is enabled.
    pre_seq_obus: Vec<u8>,
    /// Extended layer id (`obu_xlayer_id`, `0..=30`) of this stream (§ 5.2.2).
    pub(crate) xlayer: ExtendedLayerId,
    /// Whether each key-frame temporal unit emits a global `SINGLE_ATLAS` OBU.
    atlas: bool,
    /// The content interpretation and metadata OBUs of every key frame;
    /// empty for none.
    content_obus: Vec<u8>,
    /// [`crate::Config::frame_metadata`] and the frame rate it counts in.
    frame_metadata: (crate::content::FrameMetadata, (u32, u32)),
    /// The random access points that [`Self::frame_metadata`] counts from.
    presentation: crate::content::PresentationClock,
    /// [`crate::Config::multi_frame_header`].
    multi_frame_header: bool,
    tiles: FrameTiles,
    /// [`crate::Config::tile_groups`].
    tile_groups: u32,
    /// Codes the frames of a wave and the tiles of a frame; `None` with one thread.
    pool: Option<WorkerPool>,
    /// The global motion models every inter frame codes, set by tests.
    #[cfg(test)]
    global_motion: [Option<[i32; 6]>; splot_core::headers::frame::REFS_PER_FRAME],
    /// The global motion models of the next frames to code.
    global_models: crate::global_motion::GlobalModels,
    /// The lookahead's open-loop motion of the frames of the current window.
    open_loop: crate::lookahead::OpenLoopMotion,
    /// The block importances of the next frames to code.
    importance: tpl::BlockImportance,
    /// Show-existing frames output so far, which seed their film grain.
    shown_existing: u64,
    /// Film grain estimation, slot table, and prepared per-wave decisions.
    grain: grain::GrainSession,
    /// Active § 5.13 user-defined quantizer matrices (`quant_matrices == 4`).
    user_qm: Option<user_qm::UserQmConfig>,
    /// Key frames committed so far; their long-term ids cycle over it.
    key_frames: u32,
    /// Frames committed so far: the coding index of the next one.
    decoded_frames: u64,
    /// The coding index of the last committed random access point, from
    /// which `br_time` counts (§ 6.11).
    random_access: u64,
    /// Which temporal layers code warped motion, from the committed frames.
    warp_gate: crate::warp::WarpGate,
    /// The intra superblocks of the frame in each reference slot.
    pub(crate) slot_intra: [Option<Arc<IntraCells>>; 16],
    /// The decoded frame hash OBU of the frame in each slot, which a
    /// show-existing frame of the slot repeats.
    pub(crate) slot_hash: [Vec<u8>; 16],
    /// Source frame and base qindex cached for reference slot 0 when BRU is on.
    pub(crate) slot0_source: Option<(Arc<SourceFrame>, u32)>,
    /// Stops the frames of a cancelled encoder.
    pub(crate) cancel: crate::cancel::CancelToken,
    /// Counts the searched superblocks of the encoder's frames.
    pub(crate) progress: crate::progress::Progress,
    /// What the next frames collect for the encoder's decision trace.
    trace: Option<crate::trace::FrameSpec>,
}

/// One flag per 8x8 luma cell of a frame, in raster order: whether an
/// intra leaf covers it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IntraCells {
    /// Cells per row.
    cols: usize,
    /// Cell rows.
    rows: usize,
    /// Whether an intra leaf covers each cell.
    flags: Vec<bool>,
    /// Frames since the chain of primary references last searched intra in
    /// every leaf: `0` for a frame that skipped no intra search.
    age: u8,
}

impl IntraCells {
    /// The cells of a `width x height` luma frame that the luma rectangles
    /// `intra` cover, `age` frames after a full intra search.
    fn new(
        (width, height): (usize, usize),
        intra: impl IntoIterator<Item = (usize, usize, usize, usize)>,
        age: u8,
    ) -> Self {
        let (cols, rows) = (width.div_ceil(8), height.div_ceil(8));
        let mut cells = Self {
            cols,
            rows,
            flags: vec![false; cols * rows],
            age,
        };
        for rect in intra {
            let (columns, rows) = cells.span(rect, 0);
            for row in rows {
                for col in columns.clone() {
                    cells.flags[row * cols + col] = true;
                }
            }
        }
        cells
    }

    /// The cell columns and rows of the luma rectangle `(x, y, w, h)` grown
    /// by `margin` cells, inside the frame.
    fn span(
        &self,
        (x, y, w, h): (usize, usize, usize, usize),
        margin: usize,
    ) -> (core::ops::Range<usize>, core::ops::Range<usize>) {
        (
            (x / 8).saturating_sub(margin)..((x + w).div_ceil(8) + margin).min(self.cols),
            (y / 8).saturating_sub(margin)..((y + h).div_ceil(8) + margin).min(self.rows),
        )
    }

    /// Whether an intra leaf covers a cell of the luma rectangle `rect`
    /// grown by `margin` cells.
    pub(crate) fn near(&self, rect: (usize, usize, usize, usize), margin: u8) -> bool {
        let (cols, rows) = self.span(rect, usize::from(margin));
        rows.into_iter()
            .any(|row| cols.clone().any(|col| self.flags[row * self.cols + col]))
    }
}

/// Appends to `out` the luma rectangle of each intra leaf of `tree` at
/// `node` (the luma tree of an SDP node).
fn intra_leaves(
    syntax: &IntraTileSyntax,
    node: PartitionNode,
    tree: &PartitionTree,
    out: &mut Vec<(usize, usize, usize, usize)>,
) -> core::result::Result<(), TileWriterError> {
    if !syntax.in_frame(node) {
        return Ok(());
    }
    match (tree, syntax.sdp_roots(node)) {
        (PartitionTree::Sdp { luma, .. }, Some((root, _))) => intra_leaves(syntax, root, luma, out),
        (PartitionTree::Sdp { .. }, None) => {
            Err(TileWriterError::Shape("SDP tree at a shared node"))
        }
        (PartitionTree::Split { kind, children }, _) => {
            for (child, tree) in syntax.children(node, *kind)?.into_iter().zip(children) {
                intra_leaves(syntax, child, tree, out)?;
            }
            Ok(())
        }
        (PartitionTree::Region { .. }, _) => {
            let (w, h) = node.dimensions()?;
            out.push((node.col4() * 4, node.row4() * 4, w, h));
            Ok(())
        }
        (PartitionTree::Leaf(choice), _) => {
            if choice.inter.is_none() {
                let (w, h) = node.dimensions()?;
                out.push((node.col4() * 4, node.row4() * 4, w, h));
            }
            Ok(())
        }
    }
}

pub(crate) use crate::gop::frame_tiles;

impl IntraFrameCoder {
    #[cfg(test)]
    pub(crate) fn new(config: &Config) -> Result<Self> {
        let [normal, screen] = config.validated_presets(|_, _| {})?;
        Self::from_presets(config, &normal, normal.screen_detect.then_some(&screen), 0)
    }

    /// The stream of `config` and `preset`. A single picture codes no
    /// temporal layers, implicit output or extended SDP, and no GDF in a frame
    /// inside one GDF block (`GDF_MIN_SIZE` 128): § 5.18.7.9 infers
    /// `gdf_frame_enable = 1` and codes no `gdf_per_block` there.
    fn stream_params(
        config: &Config,
        preset: &PresetParams,
        seq_id: u8,
    ) -> Result<EncoderStreamParams> {
        let mut params = EncoderStreamParams {
            width: config.width,
            height: config.height,
            bit_depth: match config.bit_depth {
                BitDepth::Eight => BitDepthIdc::Eight,
                BitDepth::Ten => BitDepthIdc::Ten,
            },
            chroma: ChromaFormatIdc::try_new(u32::from(config.chroma.chroma_format_idc())).ok_or(
                Error::UnsupportedChroma {
                    chroma: config.chroma,
                },
            )?,
            sb_size: match preset.max_block_log2 {
                8.. if config.height >= u32::from(preset.sb256_min_height) => {
                    SuperblockSize::Block256x256
                }
                7.. => SuperblockSize::Block128x128,
                _ => SuperblockSize::Block64x64,
            },
            tools: EncoderToolFlags {
                cdef: true,
                loop_restoration: true,
                ccso: preset.ccso_candidates > 0,
                gdf: preset.gdf_candidates > 0,
                cfl: true,
                ibp: true,
                intra_edge_filter: true,
                mrls: preset.mrl_trials > 0,
                intra_ist: preset.ist_sets > 0,
                inter_ddt: preset.inter_ddt,
                inter_ist: preset.inter_ist,
                tip: preset.tip > 0 && preset.mv_prediction,
                tip_output: preset.tip > 0 && preset.mv_prediction && preset.tip_output > 0,
                tip_explicit_qp: preset.tip > 0
                    && preset.mv_prediction
                    && preset.tip_output > 0
                    && preset.df_sub_pu
                    && preset.tip_explicit_qp,
                tip_hole_fill: preset.tip > 0
                    && preset.mv_prediction
                    && (preset.tip_hole_fill || preset.tip_hole_fill_choose),
                opfl_refine: preset.opfl || preset.opfl_refine_choose,
                refinemv: preset.refinemv,
                tip_refinemv: preset.tip > 0 && preset.mv_prediction && preset.tip_refinemv,
                cctx: preset.cctx,
                mhccp: preset.mhccp,
                fsc: preset.fsc,
                idtx_intra: preset.idtx_intra && !preset.fsc,
                screen_content: preset.palette || preset.integer_mv,
                dip: preset.dip,
                sdp: preset.sdp,
                extended_sdp: preset.sdp && preset.extended_sdp > 0,
                ext_partitions: preset.ext_partitions > 0,
                uneven_4way_partitions: preset.ext_partitions > 1,
                ext_seg: preset.segmentation == 2,
                reduce_pb_aspect_ratio: (preset.max_pb_aspect_ratio > 0)
                    .then_some(preset.max_pb_aspect_ratio == 4),
                chroma_dct_only: preset.chroma_dct_only,
                reduced_tx_part_set: preset.reduced_tx_part_set,
                ccso_unit_matches_sb_size: preset.ccso_unit_sb,
                gdf_unit_matches_sb_size: preset.gdf_unit_sb,
                lr_tools_disable: preset.lr_tools_disable,
                cdef_on_skip_txfm: match preset.cdef_on_skip_mode {
                    0 => CdefOnSkipTxfm::Adaptive,
                    1 => CdefOnSkipTxfm::AlwaysOn,
                    _ => CdefOnSkipTxfm::Disabled,
                },
                avg_cdf: preset.cdf_carry.then_some(preset.cdf_avg_across_tiles),
                ref_frame_mvs: preset.mv_prediction,
                refmvbank: preset.mv_prediction,
                drl_reorder: preset.mv_prediction.then_some(!preset.drl_reorder_always),
                mv_traj: preset.mv_prediction && preset.mv_traj,
                max_drl_bits_minus_1: u32::from(preset.drl_bits.saturating_sub(1)),
                max_bvp_drl_bits_minus_1: u32::from(preset.intrabc_drl),
                mvd_tools: preset.mvd_tools,
                warp: preset.warp > 0,
                global_motion: preset.global_motion > 0,
                masked_compound: preset.compound_types >= 1,
                cwp: preset.compound_types >= 2,
                implicit_mask: preset.implicit_mask,
                df_sub_pu: preset.df_sub_pu,
                df_par_bits_extra: preset.deblock_offset_bits.saturating_sub(3),
                interintra: preset.interintra,
                bawp: preset.bawp,
                crop: config.crop,
                parity_hiding: preset.parity_hiding,
                long_term_frame_id_bits: preset.long_term_id_bits,
                implicit_output: preset.implicit_output,
                max_tlayer_id: splot_core::types::TemporalLayerId::from_bits(preset.max_tlayer_id),
                max_mlayer_id: splot_core::types::EmbeddedLayerId::from_bits(
                    config.embedded_layers - 1,
                ),
                seq_lcr_id: LcrId::from_bits(u8::from(
                    preset.layer_records > 0 || config.embedded_layers > 1,
                )),
                profile: config.profile,
                num_ref_frames: (preset.num_ref_frames > 0).then_some(preset.num_ref_frames),
                order_hint_bits: {
                    let bits = crate::config::required_order_hint_bits(
                        config.keyint.get(),
                        preset.max_tlayer_id,
                        preset.switch_type,
                    );
                    (bits != 8).then_some(bits)
                },
                explicit_ref_frame_map: preset.explicit_refs > 0,
                seq_tiles: match config.tiles {
                    TileLayout::Uniform {
                        cols_log2,
                        rows_log2,
                    } if preset.seq_tile_info > 0 => Some(SeqTiles {
                        cols_log2,
                        rows_log2,
                        allow_tile_info_change: preset.seq_tile_info > 1,
                    }),
                    _ => None,
                },
                disable_loopfilters_across_tiles: config.disable_loopfilters_across_tiles,
                short_refresh: preset.short_refresh,
                plane_delta_q: preset.plane_delta_q(),
                tcq: preset.tcq.values().contains(&true),
                film_grain: config.film_grain_enabled(),
                bru: config.bru,
                seq_header_id: seq_id,
                ..EncoderToolFlags::default()
            },
        };
        if config.single_picture {
            let tools = &mut params.tools;
            tools.single_picture = true;
            tools.max_tlayer_id = splot_core::types::TemporalLayerId::from_bits(0);
            tools.order_hint_bits = None;
            tools.max_mlayer_id = splot_core::types::EmbeddedLayerId::BASE;
            tools.seq_lcr_id = LcrId::from_bits(0);
            tools.implicit_output = false;
            tools.extended_sdp = false;
            tools.gdf &= config.width > 128 || config.height > 128;
        }
        crate::level::choose_level(config, preset, &mut params)?;
        Ok(params)
    }

    /// A coder of `config` with the search limits of `preset`; only the
    /// preset's own row switches to its screen-content row.
    #[cfg(test)]
    fn with_preset(config: &Config, preset: &PresetParams) -> Result<Self> {
        let screen = (preset.screen_detect && core::ptr::eq(preset, config.preset.params()))
            .then(|| config.preset.screen_params());
        Self::from_presets(config, preset, screen, 0)
    }

    pub(crate) fn from_presets(
        config: &Config,
        preset: &PresetParams,
        screen: Option<&PresetParams>,
        seq_header_id: u8,
    ) -> Result<Self> {
        let params = Self::stream_params(config, preset, seq_header_id)?;
        let (sequence, view, references) = sequence_state(&params)?;
        let xlayer = ExtendedLayerId::from_bits(config.extended_layer);
        let lcr_mode = preset
            .layer_records
            .max(u8::from(config.embedded_layers > 1));
        let pre_seq_obus = if config.atlas || lcr_mode > 0 {
            crate::content::pre_sequence_obus(config.atlas, lcr_mode, &sequence, xlayer)?
        } else {
            Vec::new()
        };
        let tiles = frame_tiles(config, preset, (&params, &view))?;
        let user_qm =
            user_qm::UserQmConfig::for_preset(preset, sequence.general.chroma_format_idc)?;
        Ok(Self {
            params,
            references,
            pre_seq_obus,
            xlayer,
            atlas: config.atlas,
            content_obus: crate::content::content_obus(config, xlayer, seq_header_id)?,
            frame_metadata: (config.frame_metadata.clone(), config.frame_rate),
            presentation: crate::content::PresentationClock::default(),
            multi_frame_header: config.multi_frame_header,
            sequence,
            view,
            bit_depth: config.bit_depth,
            chroma: config.chroma,
            preset: *preset,
            screen: screen.copied(),
            tile_groups: config.tile_groups.get(),
            tiles,
            pool: (config.threads.resolve().get() > 1)
                .then(|| WorkerPool::new(config.threads))
                .transpose()
                .map_err(coding("worker pool"))?,
            #[cfg(test)]
            global_motion: [None; splot_core::headers::frame::REFS_PER_FRAME],
            importance: tpl::BlockImportance::default(),
            global_models: crate::global_motion::GlobalModels::new(),
            open_loop: crate::lookahead::OpenLoopMotion::new(),
            shown_existing: 0,
            grain: grain::GrainSession::new(config),
            user_qm,
            key_frames: 0,
            decoded_frames: 0,
            random_access: 0,
            warp_gate: crate::warp::WarpGate::default(),
            slot_intra: Default::default(),
            slot_hash: Default::default(),
            slot0_source: None,
            cancel: crate::cancel::CancelToken::default(),
            progress: crate::progress::Progress::default(),
            trace: None,
        })
    }
}

impl FrameCoder for IntraFrameCoder {
    fn encode_wave(&self, wave: &[(&SourceFrame, GopFrame, u16)]) -> Result<Vec<CodedFrame>> {
        map_tiles(self.pool.as_ref(), wave.to_vec(), |(source, plan, qp)| {
            let mut coded =
                self.code_frame(source, &plan, qp, &self.superblock_quant(&plan, source))?;
            if plan.show_frame || plan.implicit_output {
                let hash = self.frame_hash_obu(&coded.recon, (plan.mlayer, plan.tlayer))?;
                coded.temporal_unit.extend(hash);
            }
            Ok(coded)
        })
    }

    fn set_block_importance(&mut self, importance: tpl::BlockImportance) {
        self.importance = importance;
    }

    fn wants_global_motion(&self) -> bool {
        self.preset.global_motion > 0
    }

    fn set_global_motion(&mut self, models: crate::global_motion::GlobalModels) {
        self.global_models = models;
    }

    fn set_open_loop_motion(&mut self, motion: crate::lookahead::OpenLoopMotion) {
        self.open_loop = motion;
    }

    fn pool(&self) -> Option<WorkerPool> {
        self.pool.clone()
    }

    fn set_decision_trace(&mut self, trace: Option<crate::trace::FrameSpec>) {
        self.trace = trace;
    }

    fn commit(&mut self, frame: &mut CodedFrame) -> Result<()> {
        if let Some(used) = frame.warp {
            self.warp_gate.record(used);
        }
        let index = self.decoded_frames;
        self.decoded_frames += 1;
        if let Some(core) = frame.tip_output.take() {
            return self
                .references
                .update_tip_output(&core)
                .map_err(coding("TIP output update"));
        }
        if let Some(inactive) = frame.bru_inactive.take() {
            let hash = self.frame_hash_obu(&frame.recon, inactive.2)?;
            return bru::commit_bru_inactive(self, inactive, &hash);
        }
        let (core, recon, initial, cdfs, ccso_blocks, layers) =
            frame.reference.take().ok_or(Error::Unsupported {
                what: "a frame committed twice",
            })?;
        let refreshed = core.refresh_frame_flags.unwrap_or(u32::MAX);
        if let Some(bru_source) = frame.bru_source.take().filter(|_| refreshed & 1 == 1) {
            self.slot0_source = Some(bru_source);
        }
        if matches!(
            core.obu_type,
            splot_core::types::ObuType::ClosedLoopKey
                | splot_core::types::ObuType::OpenLoopKey
                | splot_core::types::ObuType::RasFrame
        ) {
            self.random_access = index;
        }
        let hash = self.frame_hash_obu(&frame.recon, layers)?;
        let slots = self.slot_intra.iter_mut().zip(&mut self.slot_hash);
        for (slot, (intra, slot_hash)) in slots.enumerate() {
            if refreshed >> slot & 1 == 1 {
                intra.clone_from(&frame.intra_cells);
                slot_hash.clone_from(&hash);
            }
        }
        if frame.frame_type == FrameType::Key {
            self.key_frames = self.key_frames.wrapping_add(1);
            self.presentation.key(frame.display_index);
            self.grain.commit_key(frame.film_grain_model);
        }
        self.references
            .update(&core, recon, &initial, &cdfs, &ccso_blocks, layers)
            .map_err(coding("reference update"))
    }

    fn start_wave(&mut self, first: &GopFrame) -> Result<()> {
        if !first.leading {
            self.references
                .end_leading_frames()
                .map_err(coding("leading frames"))?;
        }
        if first.switch == Some(gop::SwitchKind::Restricted) {
            self.references
                .restrict_for_switch()
                .map_err(coding("restricted switch frame"))?;
        }
        Ok(())
    }

    fn emit_bridges(
        &mut self,
        plan: &mut GopFrame,
        target: FrameSize,
        protected_slots: u32,
    ) -> Result<Vec<u8>> {
        crate::bridge::emit_bridges_for_frame(self, plan, target, protected_slots)
    }

    fn show_existing_frame(
        &mut self,
        slot: u32,
        order_hint: Option<u32>,
        flags: gop::ShowExistingFlags,
        display_index: u64,
    ) -> Result<Vec<u8>> {
        let (film_grain, grain_obu) = self
            .grain
            .pop_sef_grain(self.params.tools.film_grain, &mut self.shown_existing)?;
        let tlayer = self
            .references
            .slot_tlayer_id(slot)
            .ok_or(Error::Unsupported {
                what: "a show-existing frame of a slot outside the sequence",
            })?;
        let metadata = [
            grain_obu,
            self.output_frame_obus(
                display_index,
                (splot_core::types::EmbeddedLayerId::BASE, tlayer),
            )?,
        ]
        .concat();
        let mut unit = gop::show_existing_unit(
            &self.view,
            slot,
            order_hint,
            (film_grain, self.multi_frame_header, flags, &metadata),
            (self.xlayer, tlayer),
        )?;
        unit.extend(self.slot_hash.get(slot as usize).into_iter().flatten());
        let obu_type = if flags.leading {
            splot_core::types::ObuType::LeadingSef
        } else {
            splot_core::types::ObuType::RegularSef
        };
        self.references
            .show_existing(slot, order_hint.is_none(), obu_type)
            .map_err(coding("show-existing frame"))?;
        Ok(unit)
    }

    /// Fixes the sequence tools for the `first` frame. A single picture
    /// infers `apply_grain = 1` (§ 5.18.10.1), so a frame without noise
    /// takes a sequence without film grain.
    fn start_sequence(&mut self, first: grain::GrainInput<'_>) -> Result<()> {
        let mut tools = self.params.tools;
        if let Some(screen) = self.screen.filter(|_| is_screen_content(first.frame)) {
            self.preset = screen;
            crate::screen::apply_screen_tools(&screen, &mut tools);
        }
        if self.preset.cfl_filter {
            tools.cfl_ds_filter = cfl_ds_filter(first.frame);
        }
        if tools.single_picture && tools.film_grain {
            tools.film_grain =
                grain::estimate_with_original(first, self.chroma, self.grain.modes())?.is_some();
        }
        self.set_tools(tools)
    }

    fn start_grain_wave(&mut self) {
        self.grain.start_wave();
    }

    fn prepare_frame_grain(&mut self, input: grain::GrainInput<'_>, plan: &GopFrame) -> Result<()> {
        if self.params.tools.film_grain {
            self.grain
                .prepare_frame(input, plan, self.chroma, self.params.chroma)?;
        }
        Ok(())
    }

    fn prepare_sef_grain(
        &mut self,
        input: grain::GrainInput<'_>,
        slot: u32,
        leading: bool,
    ) -> Result<()> {
        if !self.params.tools.film_grain {
            return Ok(());
        }
        let tlayer = self
            .references
            .slot_tlayer_id(slot)
            .ok_or(Error::Unsupported {
                what: "a show-existing frame of a slot outside the sequence",
            })?;
        self.grain
            .prepare_sef(input, self.chroma, self.params.chroma, tlayer, leading)
    }
}

/// Checks the frame setup without starting a worker pool.
pub(crate) fn check_frame_setup(config: &Config, preset: &PresetParams) -> Result<()> {
    let params = IntraFrameCoder::stream_params(config, preset, 0)?;
    let (sequence, view) = sequence_view(&params)?;
    let xlayer = ExtendedLayerId::from_bits(config.extended_layer);
    let lcr_mode = preset
        .layer_records
        .max(u8::from(config.embedded_layers > 1));
    if config.atlas || lcr_mode > 0 {
        crate::content::pre_sequence_obus(config.atlas, lcr_mode, &sequence, xlayer)?;
    }
    frame_tiles(config, preset, (&params, &view))?;
    crate::content::content_obus(config, xlayer, 0)?;
    Ok(())
}

pub(crate) fn sequence_view(params: &EncoderStreamParams) -> Result<(SequenceHeader, CoreSeqView)> {
    let sequence = build_encoder_sequence_header(params).map_err(coding("sequence header"))?;
    let view = CoreSeqView::from_sequence(&sequence).ok_or(Error::Unsupported {
        what: "an incomplete sequence header",
    })?;
    Ok((sequence, view))
}

/// The sequence header of the stream, its view and empty references.
fn sequence_state(
    params: &EncoderStreamParams,
) -> Result<(SequenceHeader, CoreSeqView, EncoderReferences)> {
    let (sequence, view) = sequence_view(params)?;
    let references = EncoderReferences::new(&sequence).map_err(coding("reference buffer"))?;
    Ok((sequence, view, references))
}

impl IntraFrameCoder {
    pub(crate) fn set_sequence_start(&mut self, next_frame: u64, display_index: u64) {
        self.decoded_frames = next_frame;
        self.random_access = next_frame;
        self.presentation = crate::content::PresentationClock::at(display_index);
    }

    /// Rebuilds the sequence with `tools`; call it before the first frame.
    fn set_tools(&mut self, tools: EncoderToolFlags) -> Result<()> {
        if tools != self.params.tools {
            self.params.tools = tools;
            (self.sequence, self.view, self.references) = sequence_state(&self.params)?;
            let lcr_mode = self
                .preset
                .layer_records
                .max(u8::from(self.params.tools.max_mlayer_id.get() > 0));
            if self.atlas || lcr_mode > 0 {
                self.pre_seq_obus = crate::content::pre_sequence_obus(
                    self.atlas,
                    lcr_mode,
                    &self.sequence,
                    self.xlayer,
                )?;
            }
        }
        Ok(())
    }

    /// [`Self::set_tools`] with `cfl_ds_filter_index` `index`.
    #[cfg(test)]
    fn set_cfl_filter(&mut self, index: u8) -> Result<()> {
        self.set_tools(EncoderToolFlags {
            cfl_ds_filter: index,
            ..self.params.tools
        })
    }

    /// The `(qindex offset, lambda log2 Q8)` of each superblock of `plan`
    /// from its block importances, plus [`tpl::ssim_lambda_log2`] of `source`
    /// at `ssim_aq`; empty without either or when every offset
    /// snaps to 0 at the `delta_q_res` step, which codes no `delta_q_present`
    /// and keeps the frame lambda.
    fn superblock_quant(&self, plan: &GopFrame, source: &SourceFrame) -> Vec<(i16, i16)> {
        let resized =
            crate::resize::frame_size_override(source, (self.params.width, self.params.height))
                .is_some();
        let costs = (!resized)
            .then(|| self.importance.frames.get(&plan.display_index))
            .flatten();
        if costs.is_none() && self.preset.ssim_aq == 0 {
            return Vec::new();
        }
        let grid = self.superblock_grid(plan, source);
        let mut quant = costs.map_or_else(
            || vec![(0, 0); grid.0 * grid.1],
            |costs| {
                tpl::superblock_quant(
                    costs,
                    self.importance.grid,
                    grid,
                    (self.importance.strength, self.importance.centred),
                )
            },
        );
        if self.preset.ssim_aq > 0 {
            let size = source.plane_sizes()[0];
            let ssim = tpl::ssim_lambda_log2(
                &source.planes()[0],
                (size.width(), size.height()),
                self.bit_depth,
                grid,
                self.preset.ssim_aq,
            );
            for (sb_quant, lambda_log2) in quant.iter_mut().zip(ssim) {
                *sb_quant = tpl::quant_of(i32::from(sb_quant.1) + lambda_log2);
            }
        }
        let half_step = (1 << self.preset.delta_q_res) >> 1;
        if quant.iter().all(|&(offset, _)| offset.abs() <= half_step) {
            return Vec::new();
        }
        quant
    }

    /// The `(columns, rows, luma side)` of the superblocks of `plan` at `source`'s size.
    pub(crate) fn superblock_grid(
        &self,
        plan: &GopFrame,
        source: &SourceFrame,
    ) -> (usize, usize, usize) {
        let sb = match self.view.frame_sb_size(plan.frame_type == FrameType::Key) {
            SuperblockSize::Block64x64 => 64,
            SuperblockSize::Block128x128 => 128,
            SuperblockSize::Block256x256 => 256,
        };
        let size = source.plane_sizes()[0];
        (size.width().div_ceil(sb), size.height().div_ceil(sb), sb)
    }

    #[cfg(test)]
    fn tip_weight(&self, source: &SourceFrame, core: &FrameHeaderCore) -> Result<u8> {
        crate::tip_frame::tip_weight(self, source, core)
    }

    /// The per-frame metadata OBUs of `plan`; none unless it is an output
    /// frame (§ 7.3.3).
    fn frame_obus(&self, plan: &GopFrame) -> Result<Vec<u8>> {
        if !(plan.show_frame || plan.implicit_output) {
            return Ok(Vec::new());
        }
        self.output_frame_obus(plan.display_index, (plan.mlayer, plan.tlayer))
    }

    /// The suffix decoded frame hash OBU of the visible `recon`; nothing
    /// without [`crate::content::FrameMetadata::decoded_frame_hash`].
    fn frame_hash_obu(
        &self,
        recon: &[Vec<u16>; 3],
        layers: (
            splot_core::types::EmbeddedLayerId,
            splot_core::types::TemporalLayerId,
        ),
    ) -> Result<Vec<u8>> {
        self.frame_metadata
            .0
            .decoded_frame_hash
            .map_or(Ok(Vec::new()), |hash| {
                hash.obu(
                    recon,
                    self.bit_depth,
                    self.chroma.is_monochrome(),
                    (self.xlayer, layers.0, layers.1),
                )
            })
    }

    /// The per-frame metadata OBUs of the output frame `display_index` in
    /// `(mlayer, tlayer)`.
    fn output_frame_obus(
        &self,
        display_index: u64,
        (mlayer, tlayer): (
            splot_core::types::EmbeddedLayerId,
            splot_core::types::TemporalLayerId,
        ),
    ) -> Result<Vec<u8>> {
        let (metadata, frame_rate) = &self.frame_metadata;
        metadata.obus(
            display_index,
            self.presentation,
            (*frame_rate, self.xlayer, mlayer, tlayer),
        )
    }

    /// The `film_grain_config()` slot/seed of `plan` and any `OBU_FILM_GRAIN`
    /// written in its coded output frame unit; nothing without film grain.
    fn film_grain(
        &self,
        source: &SourceFrame,
        plan: &GopFrame,
    ) -> Result<(Option<FrameFilmGrain>, Vec<u8>)> {
        if !self.params.tools.film_grain {
            return Ok((None, Vec::new()));
        }
        self.grain
            .frame_grain(source, plan, self.chroma, self.params.chroma)
    }

    /// Codes `source` as `plan` at quantizer `qp` against the committed
    /// references; non-empty `sb_quant`, one `(qindex offset, lambda log2
    /// Q8)` per superblock in frame raster order, moves the qindex of each
    /// superblock through `delta_q` and scales its lambda.
    /// The context of the [`crate::preset::Levels`] fields for `plan` coded
    /// at `qindex`.
    pub(crate) const fn preset_context(&self, plan: &GopFrame, qindex: u32) -> PresetContext {
        PresetContext {
            resolution: ResolutionClass::of(self.params.width, self.params.height),
            frame: FrameKind::of(plan.frame_type, plan.layer, plan.refresh_frame_flags),
            coeff: CoeffLevel::of(qindex),
        }
    }

    fn code_frame(
        &self,
        source: &SourceFrame,
        plan: &GopFrame,
        qp: u16,
        sb_quant: &[(i16, i16)],
    ) -> Result<CodedFrame> {
        self.cancel.check()?;
        let plan = &GopFrame {
            primary_slot: plan.primary_slot.filter(|_| self.preset.cdf_carry),
            ..*plan
        };
        let qindex = u32::from(qp);
        let context = self.preset_context(plan, qindex);
        let mut tools = gop::frame_tools((&self.preset, context), &self.tiles, qindex);
        if plan.switch.is_some() {
            (tools.2.1, tools.2.3, tools.2.9) = (false, None, None);
        }
        let single = self.params.tools.single_picture;
        tools.0.allow_tcq = self.preset.tcq.at(context) && !single;
        if plan.frame_type == FrameType::Inter && !plan.intra_only {
            tools.0.allow_intrabc = self.preset.intrabc_inter;
        }
        let ids = (1u32 << self.preset.long_term_id_bits) - 1;
        if plan.frame_type == FrameType::Key && ids > 0 && !single {
            tools.0.long_term_id_plus_1 = 1 + self.key_frames % ids;
        }
        tools.0.disable_cdf_update = self.preset.disable_cdf_update;
        tools.0.disable_cross_frame_cdf_init = self.preset.primary_default_cdfs;
        tools.0.choose_primary_ref_frame = self.preset.primary_ref_choose;
        let user_qm = self.user_qm.as_ref();
        let frame_qm = user_qm::frame_qm_level(user_qm, &self.preset, qindex, self.bit_depth);
        tools.0.qm_level = frame_qm;
        if qindex == 0 {
            tools.0.tx_mode = splot_core::headers::frame::TxMode::Only4x4;
        }
        tools.0.plane_delta_q = self.preset.plane_delta_q();
        tools.0.multi_frame_header = self.multi_frame_header;
        let max_size = (self.params.width, self.params.height);
        tools.0.frame_size = crate::resize::frame_size_override(source, max_size);
        #[cfg(test)]
        {
            tools.2.7 = self.global_motion;
        }
        if plan.frame_type == FrameType::Inter
            && !plan.intra_only
            && tools.0.frame_size.is_none()
            && !self.global_models.is_empty()
        {
            let probe = plan.header(
                &self.view,
                &self.references,
                qindex,
                &FrameFilterParams::default(),
                tools,
            )?;
            crate::resize::fill_unscaled_global_models(
                &mut tools.2.7,
                plan,
                probe.inter.as_ref(),
                &self.references.header_view(),
                &self.global_models,
                max_size,
            );
        }
        tools.2.6 &= self.warp_gate.allows(plan.layer);
        tools.0.delta_q_res = (!sb_quant.is_empty()).then_some(self.preset.delta_q_res);
        let segments = if self.preset.segmentation > 0 {
            crate::segmentation::configure_frame(
                &self.preset,
                &self.view,
                &self.references,
                plan,
                source,
                self.superblock_grid(plan, source),
                (
                    qindex,
                    self.bit_depth,
                    self.sequence.general.chroma_format_idc,
                    frame_qm,
                    self.params.tools.bru,
                ),
                &mut tools,
            )?
        } else {
            Vec::new()
        };
        let (film_grain, grain_obu) = self.film_grain(source, plan)?;
        let grain_obu_empty = grain_obu.is_empty();
        let removal =
            removal_timing_obu(&self.params.tools, plan, self.random_access, self.xlayer)?;
        let content: &[u8] = if plan.frame_type == FrameType::Key {
            &self.content_obus
        } else {
            &[]
        };
        let chroma = self.sequence.general.chroma_format_idc;
        let qm_obu = user_qm::obu_for_frame(user_qm, &self.preset, chroma, self.xlayer, plan)?;
        let key_obus = [
            content,
            &removal,
            &qm_obu,
            &grain_obu,
            &self.frame_obus(plan)?,
        ]
        .concat();
        tools.0.film_grain = film_grain;
        if tools.2.3.is_some() || tools.2.5 != 0 {
            let probe = plan.header(
                &self.view,
                &self.references,
                qindex,
                &FrameFilterParams::default(),
                tools,
            )?;
            if !self.references.tip_pair_available(&probe) {
                tools.2.3 = None;
                if !self.preset.opfl_refine_choose {
                    tools.2.5 = gop::REFINE_NONE;
                }
            } else if crate::resize::any_ref_scaled(&probe, &self.references.header_view()) {
                tools.2.3 = None;
            } else if let Some(mut tip) = tools.2.3 {
                if self.preset.tip >= 2 && !self.params.tools.tip_refinemv {
                    tip.weight = crate::tip_frame::tip_weight(self, source, &probe)?;
                }
                if self.preset.tip_hole_fill_choose {
                    tip.hole_fill = crate::tip_frame::choose_tip_hole_fill(
                        self, source, plan, qindex, &tools, &probe, tip.weight,
                    )?;
                }
                tools.2.3 = Some(tip);
            }
            if self.preset.opfl_refine_choose && tools.2.5 != gop::REFINE_NONE {
                let probe = plan.header(
                    &self.view,
                    &self.references,
                    qindex,
                    &FrameFilterParams::default(),
                    tools,
                )?;
                tools.2.5 = crate::mode_decision::choose_opfl_refine_type(
                    &self.sequence,
                    &probe,
                    &self.references,
                    source,
                    (self.chroma, self.bit_depth, qindex),
                    (&self.preset, context, &self.cancel),
                )?;
            }
        }
        let (bru_params, bru_modes) = if self.params.tools.bru {
            match bru::prepare_bru_frame(self, source, plan, qindex, &mut tools, &key_obus)? {
                BruPrepared::Inactive(coded) => return Ok(*coded),
                BruPrepared::Code { params, modes } => (params, modes),
            }
        } else {
            (None, None)
        };
        let header = |f: &FrameFilterParams| {
            plan.header_with_bru(&self.view, &self.references, qindex, f, tools, bru_params)
        };
        let core = header(&FrameFilterParams::default())?;
        let start = self
            .references
            .frame_start(&core)
            .map_err(coding("initial CDFs"))?;
        let initial = user_qm::attach_frame_start(user_qm, start);
        let mut writers = (0..tile_count(&core))
            .map(|tile| {
                KeyFrameTileWriter::with_start(
                    &self.sequence,
                    &core,
                    &self.references,
                    &initial,
                    tile,
                )
            })
            .collect::<core::result::Result<Vec<_>, _>>()
            .map_err(coding("tile setup"))?;
        let bru_tile_active = bru_modes
            .as_ref()
            .map(|(modes, cols)| bru::apply_bru_tile_actives(&mut writers, modes, *cols));
        let first = writers.first().ok_or(Error::Unsupported {
            what: "a frame without tiles",
        })?;
        let (mi_rows, mi_cols) = first.syntax().mi_dimensions();
        let sb = first.syntax().superblock_size4() * 4;
        let padded = PaddedSource::new(source, self.chroma, mi_cols * 4 + sb, mi_rows * 4 + sb);
        let lambda = Lambda::from_qindex(qindex, self.bit_depth).map_err(coding("lambda"))?;
        let open_loop = match &core.inter {
            Some(inter) if tools.0.frame_size.is_none() && !self.open_loop.is_empty() => {
                crate::resize::collect_unscaled_open_loop(
                    plan,
                    inter,
                    &self.references.header_view(),
                    &self.open_loop,
                    max_size,
                )
            }
            _ => Vec::new(),
        };
        let motion = MotionSearch::new(
            first.syntax(),
            &padded,
            (&self.preset, context),
            lambda,
            open_loop,
        )
        .map_err(coding("motion search"))?;
        let inter_intrabc = core.inter.as_ref().and_then(|inter| inter.allow_intrabc);
        let bv_search =
            (core.allow_intrabc == Some(true) || inter_intrabc == Some(true)).then(|| {
                let (luma, stride, width, height) = padded.luma();
                BvSearch::new(luma, stride, (width, height))
            });
        let (padded, motion, bv_search) = (&padded, motion.as_ref(), bv_search.as_ref());
        let (bit_depth, preset) = (self.bit_depth, &self.preset);
        let sb_cols = mi_cols.div_ceil(sb / 4);
        let superblocks = sb_cols * mi_rows.div_ceil(sb / 4);
        if [sb_quant.len(), segments.len()]
            .iter()
            .any(|&len| len != 0 && len != superblocks)
        {
            return Err(Error::Unsupported {
                what: "superblock offsets or segments that do not cover the superblock grid",
            });
        }
        let publishes = self.preset.ref_intra_margin != u8::MAX;
        let frame_size = (mi_cols * 4, mi_rows * 4);
        let reference_intra = plan
            .primary_slot
            .filter(|_| plan.frame_type == FrameType::Inter && publishes)
            .and_then(|slot| self.slot_intra.get(slot as usize)?.clone())
            .filter(|cells| {
                (cells.cols, cells.rows) == (frame_size.0.div_ceil(8), frame_size.1.div_ceil(8))
                    && cells.age < self.preset.ref_intra_refresh
            });
        #[cfg(test)]
        if reference_intra.as_ref().is_some_and(|cells| cells.age > 0) {
            crate::mode_decision::CHAINED_REFERENCES
                .set(crate::mode_decision::CHAINED_REFERENCES.get() + 1);
        }
        let intra = std::sync::Mutex::new(Vec::new());
        let trace = crate::trace::FrameCollector::new(self.trace.as_ref(), plan.display_index);
        let wavefront = self.preset.wavefront
            && bv_search.is_none()
            && !self.preset.palette
            && bru_params.is_none();
        let search = |writer: &mut KeyFrameTileWriter, coder: &mut SourceResidualCoder| {
            self.cancel.check()?;
            let root = writer.next_superblock_root().ok_or(Error::Unsupported {
                what: "a search past its tile",
            })?;
            let index = root.row4() / (sb / 4) * sb_cols + root.col4() / (sb / 4);
            let bru_mode = bru_modes
                .as_ref()
                .and_then(|(modes, _)| modes.get(index).copied());
            if let Some(mode) = bru_mode.filter(|&mode| mode != BruMode::Active) {
                self.progress.superblock(superblocks);
                return Ok((bru::non_active_decision(mode), None));
            }
            let segment = segments.get(index).copied();
            let (lambda, target, block_qindex) = match (sb_quant.get(index), segment) {
                (None, None) => (lambda, None, qindex),
                (sb, segment) => {
                    let (offset, mut lambda_log2) = sb.map_or((0, 0), |&(o, l)| (o, i32::from(l)));
                    let mut block_qindex = qindex;
                    let mut target = None;
                    if sb.is_some() {
                        let mut want = qindex.saturating_add_signed(i32::from(offset));
                        if wavefront {
                            let step = 1 << self.preset.delta_q_res;
                            let max_q = splot_recon::max_quantizer_index(bit_depth);
                            want = want
                                .clamp(1 + (qindex - 1) % step, max_q - (max_q - qindex) % step);
                        }
                        block_qindex = writer
                            .set_superblock_qindex(want)
                            .map_err(coding("delta-q"))?;
                        target = Some(block_qindex);
                    }
                    if let Some(segment) = segment {
                        block_qindex = writer
                            .syntax_mut()
                            .set_superblock_segment(segment)
                            .map_err(coding("segment"))?;
                        lambda_log2 += crate::segmentation::segment_lambda_log2(
                            &self.preset,
                            tools.0.segmentation.as_ref(),
                            segment,
                        );
                    }
                    let applied = 2 * (block_qindex as i32 - qindex as i32);
                    let clip_slack = (1 << self.preset.delta_q_res) + 1;
                    let per_octave = tpl::QINDEX_PER_IMPORTANCE_OCTAVE as i32;
                    let lambda_log2 = lambda_log2.clamp(
                        (applied - clip_slack) * 128 / per_octave,
                        (applied + clip_slack) * 128 / per_octave,
                    );
                    let lambda = lambda.scaled(lambda_log2);
                    coder.set_quantizer(block_qindex, lambda);
                    (lambda, target, block_qindex)
                }
            };
            coder.trace = trace.as_ref().and_then(|trace| {
                trace.superblock(writer.tile(), root, (block_qindex, lambda, segment))
            });
            let tree = writer
                .search_superblock(|syntax, root| {
                    two_pass_partition(
                        syntax,
                        coder,
                        (preset, lambda),
                        (motion, motion.map_or(&[][..], MotionSearch::open_loop)),
                        (root, reference_intra.as_deref()),
                    )
                })
                .map_err(coding("superblock search"))?;
            if let (Some(trace), Some(mut searched)) = (&trace, coder.trace.take()) {
                searched.committed(writer.syntax(), root, &tree);
                trace.collect(index, searched);
            }
            if publishes {
                let mut leaves = Vec::new();
                intra_leaves(writer.syntax(), root, &tree, &mut leaves)
                    .map_err(coding("intra cells"))?;
                intra
                    .lock()
                    .map_err(|_| Error::Unsupported {
                        what: "intra cells of a search that panicked",
                    })?
                    .extend(leaves);
            }
            self.progress.superblock(superblocks);
            Ok((
                SuperblockDecision {
                    tree,
                    segment,
                    bru_mode,
                },
                target,
            ))
        };
        let new_coder = || {
            let mut coder = SourceResidualCoder::new(padded, qindex, bit_depth, preset, lambda);
            coder.intrabc = bv_search;
            coder.context = context;
            coder.opfl_refine_type = tools.2.5;
            coder.cancel = Some(&self.cancel);
            coder
        };
        let writers = writers.into_iter().enumerate().collect();
        let tiles = map_tiles(self.pool.as_ref(), writers, |(tile, mut writer)| {
            if wavefront && writer.superblock_grid().0 > 1 {
                let row_writer = || {
                    KeyFrameTileWriter::with_start(
                        &self.sequence,
                        &core,
                        &self.references,
                        &initial,
                        tile,
                    )
                    .map_err(coding("tile setup"))
                };
                return wavefront::code_tile(
                    self.pool.as_ref(),
                    writer,
                    row_writer,
                    new_coder,
                    search,
                );
            }
            let mut coder = new_coder();
            let mut decisions = FrameDecisions::default();
            while writer.next_superblock_root().is_some() {
                let decided = search(&mut writer, &mut coder)?;
                decisions
                    .write_superblock(&mut writer, decided, &mut coder)
                    .map_err(coding("superblock"))?;
            }
            CodedTile::finish(writer, decisions).map_err(coding("tile finish"))
        })?;
        let intra = intra.into_inner().map_err(|_| Error::Unsupported {
            what: "intra cells of a search that panicked",
        })?;
        let intra_cells = publishes.then(|| {
            let age = reference_intra
                .as_ref()
                .map_or(0, |cells| cells.age.saturating_add(1));
            Arc::new(IntraCells::new(frame_size, intra, age))
        });
        #[cfg(test)]
        let global_leaves = tiles
            .iter()
            .map(|tile| tile.count_leaves(&tests::is_global))
            .sum();
        let warp_leaves = tiles
            .iter()
            .map(CodedTile::warp_leaves)
            .fold((0, 0), |(w, i), (dw, di)| (w + dw, i + di));
        let FilteredFrame {
            core,
            filters,
            tiles,
            cdfs,
            recon,
            ccso_blocks,
        } = finish_frame(
            &self.sequence,
            &header,
            &self.preset,
            (source, &self.references, self.pool.as_ref()),
            &self.cancel,
            FirstPass {
                core,
                start: initial.clone(),
                tiles,
                bru_tile_active: bru_tile_active.clone(),
            },
        )?;
        let tiles: Vec<&[u8]> = tiles.iter().map(Vec::as_slice).collect();
        let temporal_unit = plan.temporal_unit_with_bru(
            (&self.sequence, &self.view),
            &self.references,
            (qindex, &filters, tools),
            &core,
            (&tiles, self.tile_groups),
            (&self.pre_seq_obus, &key_obus, self.xlayer),
            bru_params.zip(bru_tile_active.as_deref()),
        )?;
        let coded = CodedFrame {
            temporal_unit,
            recon: visible_planes(&recon)?,
            frame_type: plan.frame_type,
            display_index: plan.display_index,
            film_grain_model: !grain_obu_empty,
            reference: Some((
                core,
                recon,
                initial,
                cdfs,
                ccso_blocks,
                (plan.mlayer, plan.tlayer),
            )),
            tip_output: None,
            bru_inactive: None,
            bru_source: (self.params.tools.bru && plan.refresh_frame_flags & 1 == 1)
                .then(|| (Arc::new(source.clone()), qindex)),
            intra_cells,
            trace: trace.map(crate::trace::FrameCollector::finish),
            warp: (plan.frame_type == crate::rate_control::FrameType::Inter).then_some(
                crate::warp::WarpUse {
                    layer: plan.layer,
                    enabled: tools.2.6,
                    leaves: warp_leaves,
                },
            ),
            #[cfg(test)]
            global_leaves,
        };
        match tools.2.3 {
            Some(tip)
                if self.params.tools.tip_output
                    && plan.refresh_frame_flags == 0
                    && plan.show_frame =>
            {
                Ok(self
                    .tip_output_frame(
                        source,
                        plan,
                        (qindex, tip, film_grain, tools.0.frame_size),
                        &grain_obu,
                        &coded,
                    )
                    .ok()
                    .flatten()
                    .unwrap_or(coded))
            }
            _ => Ok(coded),
        }
    }

    /// The frame `plan`, coded normally at `qindex` with TIP choice `tip`
    /// and film grain `film_grain` as `coded`, as a `TIP_FRAME_AS_OUTPUT`
    /// frame with the same film grain and prefix `grain_obu` when its RD cost
    /// times 100 is at most `PresetParams::tip_output` times that of `coded`;
    /// both distortions are the squared error of every plane. The TIP frame
    /// takes the candidate of least RD cost that
    /// `PresetParams::tip_output_search` (and `PresetParams::tip_hole_fill_choose`)
    /// tries. The caller keeps `coded` when this fails.
    fn tip_output_frame(
        &self,
        source: &SourceFrame,
        plan: &GopFrame,
        (qindex, tip, film_grain, frame_size): (
            u32,
            TipFrameChoice,
            Option<FrameFilmGrain>,
            Option<FrameSize>,
        ),
        grain_obu: &[u8],
        coded: &CodedFrame,
    ) -> Result<Option<CodedFrame>> {
        let ref_frame_idx = coded
            .reference
            .as_ref()
            .and_then(|(core, ..)| core.inter.as_ref())
            .map(|inter| &inter.ref_frame_idx[..])
            .ok_or(Error::Unsupported {
                what: "a TIP frame without references",
            })?;
        let lambda = Lambda::from_qindex(qindex, self.bit_depth).map_err(coding("lambda"))?;
        let cost = |planes: &[Vec<u16>; 3], bytes: usize| {
            let distortion = planes
                .iter()
                .zip(source.planes())
                .flat_map(|(recon, source)| recon.iter().zip(source))
                .map(|(&a, &b)| u64::from(a.abs_diff(b)).pow(2))
                .sum();
            let rate = Bits((bytes as u64 * 8) << Bits::FRAC_BITS);
            RdCost { distortion, rate }.cost(lambda)
        };
        let trial = |(mv, filter, deblocking, hole_fill): (
            TipGlobalMv,
            Option<InterpolationFilter>,
            bool,
            bool,
        )| {
            let choice = TipFrameChoice {
                weight: tip.weight,
                hole_fill,
            };
            let (core, temporal_unit) = plan.tip_output_unit(
                &self.view,
                &self.references,
                ref_frame_idx,
                (choice, film_grain, self.preset.plane_delta_q(), frame_size),
                (
                    self.multi_frame_header,
                    &[
                        removal_timing_obu(
                            &self.params.tools,
                            plan,
                            self.random_access,
                            self.xlayer,
                        )?,
                        grain_obu.to_vec(),
                        self.frame_obus(plan)?,
                    ]
                    .concat(),
                    self.xlayer,
                ),
                (qindex, mv, filter, deblocking),
            )?;
            let (core, frame) = self
                .references
                .tip_output(&core)
                .map_err(coding("TIP output"))?;
            let recon = visible_planes(&frame)?;
            if recon
                .iter()
                .zip(source.planes())
                .any(|(recon, source)| recon.len() != source.len())
            {
                return Err(Error::Unsupported {
                    what: "a TIP output frame whose size differs from the source",
                });
            }
            let tip_cost = cost(&recon, temporal_unit.len());
            Ok::<_, Error>((
                tip_cost,
                (mv, filter, deblocking, hole_fill),
                (core, temporal_unit, recon),
            ))
        };
        let zero = TipGlobalMv::default();
        #[cfg(test)]
        if let Some(choice) = TIP_OUTPUT_FORCED.get() {
            let (tip_cost, _, (core, temporal_unit, recon)) =
                trial((choice.0, choice.1, choice.2, tip.hole_fill))?;
            let normal = cost(&coded.recon, coded.temporal_unit.len());
            return Ok(
                (tip_cost * 100 <= normal * u128::from(self.preset.tip_output)).then(|| {
                    CodedFrame {
                        film_grain_model: false,
                        temporal_unit,
                        recon,
                        frame_type: plan.frame_type,
                        display_index: plan.display_index,
                        reference: None,
                        tip_output: Some(core),
                        bru_inactive: None,
                        bru_source: None,
                        warp: None,
                        intra_cells: None,
                        trace: None,
                        global_leaves: 0,
                    }
                }),
            );
        }
        let initial_hole_fill = !self.preset.tip_hole_fill_choose && tip.hole_fill;
        let mut best = trial((zero, None, false, initial_hole_fill))?;
        let keep = |best: &mut (u128, _, _), candidate: (u128, _, _)| {
            if candidate.0 < best.0 {
                *best = candidate;
            }
        };
        if self.preset.tip_hole_fill_choose {
            keep(&mut best, trial((zero, None, false, true))?);
        }
        let hole_fill = best.1.3;
        if self.preset.tip_output_search >= 1 {
            for filter in [
                InterpolationFilter::Eighttap,
                InterpolationFilter::EighttapSmooth,
            ] {
                keep(&mut best, trial((zero, Some(filter), false, hole_fill))?);
            }
        }
        if self.preset.tip_output_search >= 2 {
            let filter = best.1.1;
            let mut axis = |mv: fn(i32) -> TipGlobalMv| -> Result<i32> {
                let mut pick = (best.0, 0);
                for step in [-2, -1, 1, 2] {
                    let candidate = trial((mv(step), filter, false, hole_fill))?;
                    if candidate.0 < pick.0 {
                        pick = (candidate.0, step);
                    }
                    keep(&mut best, candidate);
                }
                Ok(pick.1)
            };
            let row = axis(|step| TipGlobalMv::new(step, 0))?;
            let col = axis(|step| TipGlobalMv::new(0, step))?;
            if row != 0 && col != 0 {
                keep(
                    &mut best,
                    trial((TipGlobalMv::new(row, col), filter, false, hole_fill))?,
                );
            }
            if self.params.tools.df_sub_pu {
                let (mv, filter, _, hole_fill) = best.1;
                keep(&mut best, trial((mv, filter, true, hole_fill))?);
            }
        }
        let (tip, _, (core, temporal_unit, recon)) = best;
        let normal = cost(&coded.recon, coded.temporal_unit.len());
        Ok(
            (tip * 100 <= normal * u128::from(self.preset.tip_output)).then(|| CodedFrame {
                film_grain_model: false,
                temporal_unit,
                recon,
                frame_type: plan.frame_type,
                display_index: plan.display_index,
                reference: None,
                tip_output: Some(core),
                bru_inactive: None,
                bru_source: None,
                warp: None,
                intra_cells: None,
                trace: None,
                #[cfg(test)]
                global_leaves: 0,
            }),
        )
    }
}

#[cfg(test)]
thread_local! {
    /// The `(TipGlobalMv, TipInterpFilter, TIP deblocking)` every TIP output
    /// frame on this thread codes instead of the searched one.
    pub(crate) static TIP_OUTPUT_FORCED: core::cell::Cell<
        Option<(TipGlobalMv, Option<InterpolationFilter>, bool)>,
    > = const { core::cell::Cell::new(None) };
}

/// The `(frame, reference)` display indices of each list reference of
/// `plan` from the frame's `order_hints`, which count from the last key
/// frame; `None` for an unused reference.
pub(crate) fn reference_pairs<'a>(
    plan: &GopFrame,
    order_hints: &'a [u32],
) -> impl Iterator<Item = Option<(u64, u64)>> + 'a {
    let (display, key) = (
        plan.display_index,
        plan.display_index - u64::from(plan.order_hint),
    );
    order_hints
        .iter()
        .map(move |&hint| (hint != RESTRICTED_ORDER_HINT).then(|| (display, key + u64::from(hint))))
}

/// `f` of each item, in order: on `pool` when there is one, else in turn.
/// The error is the first in item order, whatever the thread count.
pub(crate) fn map_tiles<T: Send, R: Send>(
    pool: Option<&WorkerPool>,
    items: Vec<T>,
    f: impl Fn(T) -> Result<R> + Send + Sync,
) -> Result<Vec<R>> {
    match pool {
        Some(pool) => pool
            .install(|| items.into_par_iter().map(f).collect::<Vec<_>>())
            .into_iter()
            .collect(),
        None => items.into_iter().map(f).collect(),
    }
}

/// Whether every in-frame leaf of `partition` of `node` (`node` itself for
/// `NONE`) may code an intra or an inter block.
pub(crate) fn codable_children(
    syntax: &IntraTileSyntax,
    node: PartitionNode,
    partition: Partition,
) -> core::result::Result<bool, TileWriterError> {
    let codable = |child: PartitionNode| -> core::result::Result<bool, TileWriterError> {
        if !syntax.in_frame(child) {
            return Ok(true);
        }
        let leaf = syntax.leaf(child)?;
        Ok(syntax.intra_allowed(&leaf) || syntax.inter_allowed(&leaf))
    };
    if partition == Partition::None {
        return codable(node);
    }
    for child in syntax.children(node, partition)? {
        if !codable(child)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Transforms and quantizes the source residual of each transform block, by
/// RDOQ when the preset asks for it, else by a deadzone quantizer, and picks
/// each luma transform type by rate and distortion.
pub(crate) struct SourceResidualCoder<'a> {
    pub(crate) source: &'a PaddedSource,
    qindex: u32,
    /// The frame is coded lossless (`base_q_idx = 0`, § 5.18.6.1).
    lossless: bool,
    pub(crate) bit_depth: BitDepth,
    preset: &'a PresetParams,
    lambda: Lambda,
    /// A deadzone candidate trial, used when `full_trials` is 0 or to rank
    /// (MDS1): quantize with the deadzone and code `DCT_DCT`.
    pub(crate) candidate: bool,
    /// A mode trial of the search: a block that hides the other parity moves
    /// its scan index 0 level instead of pricing every move.
    pub(crate) trial: bool,
    /// Price TCQ blocks as plain levels ([`IntraTileSyntax::set_scalar_trial`]).
    pub(crate) scalar: bool,
    /// Residual, coefficient, and dequantized buffers reused across blocks.
    scratch: [Vec<i32>; 3],
    /// The U and V coefficients of a CCTX trial.
    pair: [Vec<i32>; 2],
    /// The row costs and the trellis buffers reused across blocks.
    rates: (RowCaches, TcqScratch),
    /// The reconstruction buffers of the transform-type and CCTX costs.
    recon: tx_choice::ReconScratch,
    pub(crate) palette: PaletteSearch,
    /// The block hashes of the frame source, in a frame with IntraBC.
    pub(crate) intrabc: Option<&'a BvSearch>,
    /// The context of the frame's [`crate::preset::Levels`] fields.
    pub(crate) context: PresetContext,
    /// Active frame `opfl_refine_type` (§ 5.18.3.2): `0` none, `1` switchable, `2` all.
    pub(crate) opfl_refine_type: u8,
    /// Stops the block search of a cancelled encoder.
    pub(crate) cancel: Option<&'a crate::cancel::CancelToken>,
    /// The decision trace of the superblock in search.
    pub(crate) trace: Option<crate::trace::SearchTrace>,
    /// Per-superblock scratch buffers reused across [`two_pass_partition`] calls.
    pub(crate) trial_scratch: crate::mode_decision::TrialScratch,
}

impl<'a> SourceResidualCoder<'a> {
    /// Quantizes the following blocks at `qindex` and prices them with `lambda`.
    pub(crate) const fn set_quantizer(&mut self, qindex: u32, lambda: Lambda) {
        self.qindex = qindex;
        self.lambda = lambda;
    }

    pub(crate) fn new(
        source: &'a PaddedSource,
        qindex: u32,
        bit_depth: BitDepth,
        preset: &'a PresetParams,
        lambda: Lambda,
    ) -> Self {
        Self {
            source,
            qindex,
            lossless: qindex == 0,
            bit_depth,
            preset,
            lambda,
            candidate: false,
            trial: false,
            scalar: false,
            scratch: Default::default(),
            pair: Default::default(),
            rates: Default::default(),
            recon: tx_choice::ReconScratch::default(),
            palette: PaletteSearch::default(),
            intrabc: None,
            context: PresetContext::default(),
            opfl_refine_type: match (preset.opfl, preset.opfl_refine_all) {
                (false, _) => gop::REFINE_NONE,
                (true, false) => gop::REFINE_SWITCHABLE,
                (true, true) => gop::REFINE_ALL,
            },
            cancel: None,
            trace: None,
            trial_scratch: crate::mode_decision::TrialScratch::default(),
        }
    }
}

#[cfg(test)]
thread_local! {
    /// The model rank of each exact type-search winner (tests only).
    pub(crate) static MODEL_RANKS: core::cell::RefCell<Vec<(usize, u128, u128)>> =
        const { core::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
thread_local! {
    /// Chroma pairs outside mode trials that code a CCTX rotation other than
    /// the one that leaves V the least energy (tests only).
    pub(crate) static CCTX_LATER_ROTATIONS: core::cell::Cell<usize> =
        const { core::cell::Cell::new(0) };
    /// Luma blocks outside mode trials whose RD-chosen IST kernel is
    /// not the one that keeps the most energy (tests only).
    pub(crate) static IST_RD_OTHER: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
}

impl ResidualCoder for SourceResidualCoder<'_> {
    fn palette_map(
        &mut self,
        leaf: &LeafBlock,
        palette: &Palette,
    ) -> core::result::Result<&[u8], TileWriterError> {
        self.palette.map(self.source, leaf, palette)
    }

    /// The offered type of the preset's leading `tx_types` with the lowest
    /// `D + lambda * R`, with the exact coefficient and type rate.
    fn code_luma(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        prediction: &[u16],
        tx_types: &[TxType],
    ) -> core::result::Result<TransformDecision, TileWriterError> {
        let count = tx_choice::tx_type_candidates(self.preset).min(tx_types.len());
        let inter = syntax.leaf_is_inter();
        let ist_sets = if inter {
            u8::from(self.preset.inter_ist && !self.trial)
        } else {
            self.preset.ist_sets
        };
        if self.candidate || (count == 1 && ist_sets == 0) {
            let tx = TransformBlock {
                tx_type: tx_types[0],
                ..*tx
            };
            return self.code(syntax, &tx, prediction);
        }
        let (ist_probe, ist_rd) = if inter {
            (4, self.preset.inter_ist_rd)
        } else {
            (2, self.preset.intra_ist_rd)
        };
        let mut best: Option<(u128, TransformDecision)> = None;
        let keep = match self.preset.tx_type_model_keep {
            0 => count,
            keep => usize::from(keep).min(count),
        };
        let offered = &tx_types[..count];
        let ranked;
        let order = if keep < count {
            ranked = self.model_order(syntax, tx, prediction, offered, keep)?;
            &*ranked
        } else {
            offered
        };
        let scalar_types = (keep > 1 || ist_sets > 0) && !self.preset.tcq_type_trellis;
        let scalar = self.scalar;
        self.scalar |= scalar_types;
        #[cfg(test)]
        let mut exact = Vec::new();
        for (tried, &tx_type) in order.iter().enumerate() {
            if tried >= keep && best.is_some() {
                break;
            }
            let tx = TransformBlock { tx_type, ..*tx };
            let decision = self.code(syntax, &tx, prediction)?;
            let ist = ist_sets > 0
                && eob(&tx, &decision.levels)? > 1
                && syntax.ist_coded(&tx, ist_probe)?;
            if count == 1 && !ist {
                self.scalar = scalar;
                if scalar_types {
                    return self.code(syntax, &tx, prediction);
                }
                return Ok(decision);
            }
            let mut consider =
                |coder: &mut Self, syntax: &mut IntraTileSyntax, decision: TransformDecision| {
                    let coded = TransformBlock {
                        ist: decision.ist,
                        ..tx
                    };
                    let cost = coder.luma_cost(syntax, &coded, prediction, &decision.levels)?;
                    #[cfg(test)]
                    exact.extend(cost.map(|cost| (tx_type, cost)));
                    if let Some(cost) = cost
                        && best.as_ref().is_none_or(|(best_cost, _)| cost < *best_cost)
                    {
                        best = Some((cost, decision));
                    }
                    Ok::<_, TileWriterError>(())
                };
            consider(self, syntax, decision)?;
            if ist && ist_rd {
                for &ist in &*Self::ist_kernels(syntax, &tx, ist_sets)? {
                    let decision = self.code(syntax, &TransformBlock { ist, ..tx }, prediction)?;
                    consider(self, syntax, decision)?;
                }
            } else if ist {
                let ist = self.ist_choice(syntax, &tx, prediction, ist_sets)?;
                if ist != Ist::OFF {
                    let decision = self.code(syntax, &TransformBlock { ist, ..tx }, prediction)?;
                    consider(self, syntax, decision)?;
                }
            }
        }
        self.scalar = scalar;
        let (_, decision) = best.ok_or(TileWriterError::Shape("no luma transform type"))?;
        #[cfg(test)]
        if !self.trial && ist_rd && decision.ist != Ist::OFF {
            let plain = TransformBlock {
                tx_type: decision.tx_type,
                ..*tx
            };
            if self.ist_choice(syntax, &plain, prediction, ist_sets)? != decision.ist {
                IST_RD_OTHER.set(IST_RD_OTHER.get() + 1);
            }
        }
        #[cfg(test)]
        if keep == count && count > 1 {
            let ranked = self.model_ranking(syntax, tx, prediction, &tx_types[..count])?;
            let rank = ranked
                .iter()
                .position(|&(_, index)| tx_types[index] == decision.tx_type);
            let best_of = |top: usize| {
                exact
                    .iter()
                    .filter(|(t, _)| ranked[..top].iter().any(|&(_, i)| tx_types[i] == *t))
                    .map(|&(_, cost)| cost)
                    .min()
            };
            if let (Some(all), Some(two)) = (best_of(count), best_of(2)) {
                MODEL_RANKS.with_borrow_mut(|ranks| ranks.push((rank.unwrap_or(count), all, two)));
            }
        }
        if scalar_types {
            return self.code(
                syntax,
                &TransformBlock {
                    tx_type: decision.tx_type,
                    ist: decision.ist,
                    ..*tx
                },
                prediction,
            );
        }
        Ok(decision)
    }

    fn code(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        prediction: &[u16],
    ) -> core::result::Result<TransformDecision, TileWriterError> {
        let mut scratch = core::mem::take(&mut self.scratch);
        let [residual, coeffs, dequant] = &mut scratch;
        syntax.set_scalar_trial(self.candidate || self.trial || self.scalar);
        let (params, forward) = self.forward(
            tx,
            syntax,
            syntax.uses_tcq(tx),
            prediction,
            residual,
            coeffs,
        )?;
        if let Some(secondary) = syntax.secondary_transform(tx)? {
            kernels()
                .forward_ist(&secondary_transform_layout(&secondary)?, coeffs)
                .map_err(kernel)?;
        }
        let levels = self.levels(syntax, tx, (&params, &forward), coeffs, dequant);
        self.scratch = scratch;
        Ok(TransformDecision {
            tx_type: tx.tx_type,
            ist: tx.ist,
            cctx: 0,
            levels: levels?,
        })
    }

    /// Both blocks coded plainly, and in a leaf's final trial with the
    /// rotation that leaves V the least energy when it leaves less than either
    /// plain plane; the pair with the lower `D + lambda * R` wins.
    fn code_chroma_pair(
        &mut self,
        syntax: &mut IntraTileSyntax,
        [u, v]: [&TransformBlock; 2],
        predictions: [&[u16]; 2],
    ) -> core::result::Result<[TransformDecision; 2], TileWriterError> {
        let plain = [
            self.code(syntax, u, predictions[0])?,
            self.code(syntax, v, predictions[1])?,
        ];
        if self.candidate || !self.preset.cctx || u.tx_type != v.tx_type || !syntax.cctx_coded(u, 2)
        {
            return Ok(plain);
        }
        let mut scratch = core::mem::take(&mut self.scratch);
        let mut pair = core::mem::take(&mut self.pair);
        let rotated = self.rotated_pairs(syntax, [u, v], predictions, &mut scratch, &mut pair);
        (self.scratch, self.pair) = (scratch, pair);
        let mut best_cost: Option<u128> = None;
        let mut winner: Option<[TransformDecision; 2]> = None;
        let rotated = rotated?;
        #[cfg(test)]
        let least_energy = rotated.first().map(|&(_, _, cctx)| cctx);
        for (u_levels, v_levels, cctx) in rotated {
            let coded = TransformBlock { cctx, ..*u };
            if !syntax.cctx_coded(&coded, eob(&coded, &u_levels)?) {
                continue;
            }
            let current_best = match best_cost {
                Some(cost) => cost,
                None => *best_cost.insert(self.pair_cost(
                    syntax,
                    [u, v],
                    predictions,
                    [&plain[0].levels, &plain[1].levels],
                    None,
                )?),
            };
            let cost = self.pair_cost(
                syntax,
                [&coded, v],
                predictions,
                [&u_levels, &v_levels],
                Some(()),
            )?;
            if cost < current_best {
                best_cost = Some(cost);
                winner = Some([
                    TransformDecision {
                        cctx: coded.cctx,
                        levels: u_levels,
                        tx_type: plain[0].tx_type,
                        ist: plain[0].ist,
                    },
                    TransformDecision {
                        cctx: 0,
                        levels: v_levels,
                        tx_type: plain[1].tx_type,
                        ist: plain[1].ist,
                    },
                ]);
            }
        }
        #[cfg(test)]
        if !self.trial
            && winner
                .as_ref()
                .is_some_and(|[u, _]| u.cctx != 0 && Some(u.cctx) != least_energy)
        {
            CCTX_LATER_ROTATIONS.set(CCTX_LATER_ROTATIONS.get() + 1);
        }
        Ok(winner.unwrap_or(plain))
    }
}

impl SourceResidualCoder<'_> {
    /// The levels of `u` and `v` rotated by each of the preset's
    /// `cctx_candidates` CCTX rotations that leave V the least energy, with
    /// their `cctx_type`, least energy first. One candidate is tried only when
    /// it leaves less than the smaller plain plane.
    fn rotated_pairs(
        &mut self,
        syntax: &mut IntraTileSyntax,
        [u, v]: [&TransformBlock; 2],
        [u_prediction, v_prediction]: [&[u16]; 2],
        [residual, plain_u, dequant]: &mut [Vec<i32>; 3],
        [u_coeffs, v_coeffs]: &mut [Vec<i32>; 2],
    ) -> core::result::Result<Vec<RotatedPair>, TileWriterError> {
        let (u_params, u_forward) =
            self.forward(u, syntax, false, u_prediction, residual, u_coeffs)?;
        let (v_params, v_forward) =
            self.forward(v, syntax, false, v_prediction, residual, v_coeffs)?;
        let [uu, vv, uv] = kernels().cctx_stats(u_coeffs, v_coeffs);
        let energy = |[c, s]: [i32; 2]| {
            let (c, s) = (i128::from(c), i128::from(s));
            s * s * i128::from(uu) + c * c * i128::from(vv) - 2 * c * s * i128::from(uv)
        };
        let mut ranked = [(0i128, 0usize); CCTX_MTX.len()];
        for (index, &rotation) in CCTX_MTX.iter().enumerate() {
            ranked[index] = (energy(rotation), index);
        }
        ranked.sort_unstable();
        let keep = usize::from(self.preset.cctx_candidates.max(1));
        if keep == 1 && ranked[0].0 >= i128::from(uu.min(vv)) << 16 {
            return Ok(Vec::new());
        }
        let plain_v = (keep > 1).then(|| {
            plain_u.clone_from(u_coeffs);
            v_coeffs.clone()
        });
        let mut out = Vec::with_capacity(keep);
        for (tried, &(_, index)) in ranked.iter().take(keep).enumerate() {
            if let Some(plain_v) = plain_v.as_ref().filter(|_| tried > 0) {
                u_coeffs.clone_from(plain_u);
                v_coeffs.clone_from(plain_v);
            }
            kernels().cctx_rotate(u_coeffs, v_coeffs, CCTX_MTX[index]);
            let cctx =
                u8::try_from(index + 1).map_err(|_| TileWriterError::Unsupported("CCTX type"))?;
            let coded = TransformBlock { cctx, ..*u };
            let u_levels =
                self.levels(syntax, &coded, (&u_params, &u_forward), u_coeffs, dequant)?;
            let v_levels = self.levels(syntax, v, (&v_params, &v_forward), v_coeffs, dequant)?;
            out.push((u_levels, v_levels, cctx));
        }
        Ok(out)
    }

    /// `D + lambda * R` of chroma blocks `u` and `v` coded as `levels`, with
    /// the decoder's cross-chroma reconstruction when `cctx` is `Some`.
    fn pair_cost(
        &mut self,
        syntax: &mut IntraTileSyntax,
        [u, v]: [&TransformBlock; 2],
        predictions: [&[u16]; 2],
        levels: [&[i32]; 2],
        cctx: Option<()>,
    ) -> core::result::Result<u128, TileWriterError> {
        let u_eob = eob(u, levels[0])?;
        let distortion = if let Some(()) = cctx {
            let recon = syntax.cctx_reconstruction([u, v], predictions, levels)?;
            self.source.sse(u, &recon[0])? + self.source.sse(v, &recon[1])?
        } else {
            let eobs = [u_eob, eob(v, levels[1])?];
            let mut distortion = 0;
            for (index, tx) in [u, v].into_iter().enumerate() {
                if eobs[index] == 0 {
                    distortion += self.source.sse(tx, predictions[index])?;
                } else {
                    tx_choice::reconstruct(
                        syntax,
                        predictions[index],
                        tx,
                        levels[index],
                        (self.qindex, self.bit_depth),
                        &mut self.recon,
                    )?;
                    distortion += self.source.sse(tx, &self.recon.recon)?;
                }
            }
            distortion
        };
        let mut sink = RateSink::frozen();
        let rate = block_rate(syntax, &mut sink, u, levels[0], false)?
            + block_rate(syntax, &mut sink, v, levels[1], u_eob != 0)?;
        let (sx, sy) = self.source.subsampling();
        let lambda = Lambda::for_chroma(self.lambda, self.preset.chroma_lambda_pct, sx, sy);
        Ok(RdCost { distortion, rate }.cost(lambda))
    }

    /// The levels of the forward coefficients `coeffs` of `tx`: the
    /// coefficients themselves in a lossless frame, where § 7.14.4 dequantizes
    /// a level `l` to `8 * l`, else [`Self::quantize`]. The lossless copy stays
    /// out of `quantize`, whose lossy code it would slow down.
    fn levels(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        blocks: (&DequantBlockParams, &ForwardTransform2d),
        coeffs: &[i32],
        dequant: &mut Vec<i32>,
    ) -> core::result::Result<Vec<i32>, TileWriterError> {
        if !self.lossless {
            return self.quantize(syntax, tx, blocks, coeffs, dequant);
        }
        dequant.clear();
        dequant.extend(coeffs.iter().map(|&c| c * 8));
        Ok(coeffs.to_vec())
    }

    /// The levels of the forward coefficients `coeffs` of `tx`: TCQ, RDOQ or
    /// the deadzone quantizer as the preset and the trial ask, with parity
    /// hiding.
    fn quantize(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        (params, forward): (&DequantBlockParams, &ForwardTransform2d),
        coeffs: &[i32],
        dequant: &mut Vec<i32>,
    ) -> core::result::Result<Vec<i32>, TileWriterError> {
        let len = coeffs.len();
        dequant.resize(len, 0);
        let use_tcq = syntax.uses_tcq(tx);
        let mut levels = vec![0; len];
        let mut user_4x4 = [0u8; 16];
        let (block, lambda_q8) = self.rdoq_block(tx, params, forward, &mut user_4x4)?;
        let parity = syntax.parity_hiding(tx);
        let (rows, trellis) = &mut self.rates;
        let fsc = syntax.uses_fsc(tx);
        let mut rates = CdfCoeffRates::new(syntax, tx, rows);
        let every_type = self.preset.rdoq_every_type && !self.trial;
        let rdoq_type = every_type || (tx.tx_type as u8) < TxType::Idtx as u8;
        if use_tcq {
            let lambda_q8 = lambda_q8 * TCQ_LAMBDA_PERCENT / 100;
            tcq(
                kernels(),
                &block,
                coeffs,
                (&mut rates, trellis),
                lambda_q8,
                &mut levels,
            )
            .map_err(kernel)?;
        } else if self.preset.rdoq && !self.candidate && rdoq_type && !fsc {
            rdoq(
                kernels(),
                &block,
                coeffs,
                &mut rates,
                lambda_q8,
                &mut levels,
                dequant,
            )
            .map_err(kernel)?;
        } else {
            let quantizer = block.quantizer(DEADZONE_ROUNDING_Q8).map_err(kernel)?;
            kernels()
                .quantize(&quantizer, coeffs, &mut levels, dequant)
                .map_err(kernel)?;
        }
        let rates = (!self.candidate && !self.trial).then_some(&mut rates);
        hide(
            parity,
            (&block, coeffs, lambda_q8),
            rates,
            (&mut levels, dequant),
        )?;
        Ok(levels)
    }

    /// The RDOQ view of `tx` and its coefficient lambda.
    #[inline]
    fn rdoq_block<'a>(
        &self,
        tx: &TransformBlock,
        params: &'a DequantBlockParams,
        forward: &ForwardTransform2d,
        user_4x4: &'a mut [u8; 16],
    ) -> core::result::Result<(RdoqBlock<'a>, u64), TileWriterError> {
        let (log2_w, log2_h) = tx_log2(tx.tx_size)?;
        let block = RdoqBlock {
            dc_q2: params.dc_quant,
            ac_q2: params.ac_quant,
            dq_denom: params.dq_denom,
            bit_depth: self.bit_depth,
            log2_width: forward.coeff_width().ilog2(),
            log2_height: forward.coeff_height().ilog2(),
            plane: tx.plane,
            tx_type: tx.tx_type,
            qm: user_qm::resolve_block_weights(params, user_4x4)?,
        };
        let (l, pct) = (self.lambda, self.preset.chroma_lambda_pct);
        let dq = Quantizer::dq_denom_without_tcq(log2_w, log2_h);
        let q8 = l.plane_coefficient_q8(tx.plane, dq, pct, self.source.subsampling());
        Ok((block, q8))
    }

    /// The source residual of `tx` over `prediction` and its primary forward
    /// transform into `coeffs`, with the block's dequantization parameters;
    /// a lossless `tx` with a `dpcm` direction codes its residual differences,
    /// a lossless IDTX `tx` the residual itself (§ 7.15.4).
    fn forward(
        &self,
        tx: &TransformBlock,
        syntax: &IntraTileSyntax,
        use_tcq: bool,
        prediction: &[u16],
        residual: &mut Vec<i32>,
        coeffs: &mut Vec<i32>,
    ) -> core::result::Result<(DequantBlockParams, ForwardTransform2d), TileWriterError> {
        let (log2_w, log2_h) = tx_log2(tx.tx_size)?;
        let (w, h) = (1usize << log2_w, 1usize << log2_h);
        let (source, stride) = self.source.at(tx);
        let dims = BlockDims::new(w, h).map_err(kernel)?;
        residual.resize(w * h, 0);
        kernels().residual(source, stride, prediction, w, dims, residual);
        let (params, transform) = recon_params_for_segment(
            self.qindex,
            plane_id(tx.plane)?,
            (log2_w, log2_h),
            (tx.tx_type, use_tcq, syntax.uses_ddt()),
            (
                self.bit_depth,
                syntax.quant_matrices(),
                syntax.quantizer_deltas(),
            ),
            syntax.user_quant_matrices(),
            syntax.leaf_segment_id(),
        )?;
        let forward = ForwardTransform2d::new(
            log2_w,
            log2_h,
            transform.row_type,
            transform.col_type,
            self.bit_depth,
        )
        .map_err(kernel)?;
        coeffs.resize(forward.coeff_width() * forward.coeff_height(), 0);
        if self.lossless && tx.tx_type == TxType::Idtx {
            coeffs.copy_from_slice(residual);
            return Ok((params, forward));
        }
        if self.lossless {
            let block = <&[i32; 16]>::try_from(residual.as_slice())
                .map_err(|_| TileWriterError::Shape("a lossless block that is not 4x4"))?;
            coeffs.copy_from_slice(&crate::kernels::forward_lossless_4x4(
                block,
                syntax.dpcm(tx),
            ));
            return Ok((params, forward));
        }
        kernels()
            .forward_transform_2d(&forward, residual, coeffs)
            .map_err(kernel)?;
        Ok((params, forward))
    }

    /// The offered luma `types` of `tx`: the `keep` with the lowest
    /// [`Self::model_cost`] in symbol order, then the others in symbol order.
    fn model_order(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        prediction: &[u16],
        types: &[TxType],
        keep: usize,
    ) -> core::result::Result<splot_core::tile::InlineVec<TxType, 16>, TileWriterError> {
        let mut ranked = self.model_ranking(syntax, tx, prediction, types)?;
        let (best, rest) = ranked.split_at_mut(keep);
        best.sort_unstable_by_key(|&(_, index)| index);
        rest.sort_unstable_by_key(|&(_, index)| index);
        let mut ordered = splot_core::tile::InlineVec::empty(TxType::DctDct);
        for &(_, index) in &ranked {
            ordered.push(types[index]);
        }
        Ok(ordered)
    }

    /// `(model cost, index)` of each of `types`, lowest cost first (ties in
    /// symbol order).
    fn model_ranking(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        prediction: &[u16],
        types: &[TxType],
    ) -> core::result::Result<splot_core::tile::InlineVec<(u128, usize), 16>, TileWriterError> {
        let mut scratch = core::mem::take(&mut self.scratch);
        let mut levels = core::mem::take(&mut self.pair[0]);
        syntax.set_scalar_trial(true);
        let mut ranked = splot_core::tile::InlineVec::empty((0u128, 0usize));
        let mut found = Ok(());
        for (index, &tx_type) in types.iter().enumerate() {
            let tx = TransformBlock { tx_type, ..*tx };
            match self.model_cost(syntax, &tx, prediction, &mut scratch, &mut levels) {
                Ok(cost) => {
                    ranked.push((cost.unwrap_or(u128::MAX), index));
                }
                Err(error) => {
                    found = Err(error);
                    break;
                }
            }
        }
        syntax.set_scalar_trial(self.candidate || self.trial || self.scalar);
        self.scratch = scratch;
        self.pair[0] = levels;
        found?;
        ranked.sort_unstable();
        Ok(ranked)
    }

    /// The model cost of luma block `tx` in RDOQ units: the coefficient-domain
    /// squared error of its plain deadzone levels plus lambda times their
    /// frozen rate; `None` when the decoder would infer another type for those
    /// levels or cannot code them. The caller sets the scalar trial.
    fn model_cost(
        &self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        prediction: &[u16],
        [residual, coeffs, dequant]: &mut [Vec<i32>; 3],
        levels: &mut Vec<i32>,
    ) -> core::result::Result<Option<u128>, TileWriterError> {
        let (params, forward) = self.forward(tx, syntax, false, prediction, residual, coeffs)?;
        let mut user_4x4 = [0u8; 16];
        let (block, lambda_q8) = self.rdoq_block(tx, &params, &forward, &mut user_4x4)?;
        let quantizer = block.quantizer(DEADZONE_ROUNDING_Q8).map_err(kernel)?;
        levels.resize(coeffs.len(), 0);
        dequant.resize(coeffs.len(), 0);
        let (_, error) = kernels()
            .quantize_error(&quantizer, coeffs, levels, dequant)
            .map_err(kernel)?;
        let moved = hide(
            syntax.parity_hiding(tx),
            (&block, coeffs, lambda_q8),
            None::<&mut CdfCoeffRates>,
            (levels, dequant),
        )?;
        let eob = eob(tx, levels)?;
        if eob > 0
            && syntax
                .inferred_luma_tx_type(tx, eob)?
                .is_some_and(|t| t != tx.tx_type)
        {
            return Ok(None);
        }
        let rate = block_rate(syntax, &mut RateSink::frozen(), tx, levels, false)?;
        if rate == Bits::IMPOSSIBLE {
            return Ok(None);
        }
        let error = u128::try_from((i128::from(error) << 16) + moved).unwrap_or(0);
        Ok(Some(error + u128::from(lambda_q8) * u128::from(rate.0)))
    }

    /// Every secondary transform of the first `sets` sets that `tx` can code.
    fn ist_kernels(
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        sets: u8,
    ) -> core::result::Result<splot_core::tile::InlineVec<Ist, 12>, TileWriterError> {
        let mut out = splot_core::tile::InlineVec::empty(Ist::OFF);
        for set in 0..sets.min(syntax.ist_sets(tx)?) {
            for sec_tx_type in 1..=3 {
                let ist = Ist { sec_tx_type, set };
                if syntax
                    .secondary_transform(&TransformBlock { ist, ..*tx })?
                    .is_some()
                {
                    out.push(ist);
                }
            }
        }
        Ok(out)
    }

    /// The secondary transform of the first `sets` sets whose outputs keep the
    /// most energy of the primary coefficients of `tx`.
    fn ist_choice(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        prediction: &[u16],
        sets: u8,
    ) -> core::result::Result<Ist, TileWriterError> {
        let sets = sets.min(syntax.ist_sets(tx)?);
        let mut scratch = core::mem::take(&mut self.scratch);
        let [residual, coeffs, work] = &mut scratch;
        let found = self.forward(
            tx,
            syntax,
            syntax.uses_tcq(tx),
            prediction,
            residual,
            coeffs,
        );
        let mut best = (0, Ist::OFF);
        if found.is_ok() {
            for set in 0..sets {
                for sec_tx_type in 1..=3 {
                    let ist = Ist { sec_tx_type, set };
                    let Some(params) =
                        syntax.secondary_transform(&TransformBlock { ist, ..*tx })?
                    else {
                        continue;
                    };
                    let layout = secondary_transform_layout(&params)?;
                    work.clone_from(coeffs);
                    kernels().forward_ist(&layout, work).map_err(kernel)?;
                    let energy: u64 = layout.inputs[..layout.n]
                        .iter()
                        .map(|&pos| u64::from(work[usize::from(pos)].unsigned_abs()).pow(2))
                        .sum();
                    if energy > best.0 {
                        best = (energy, ist);
                    }
                }
            }
        }
        self.scratch = scratch;
        found?;
        Ok(best.1)
    }

    /// `D + lambda * R` of luma block `tx` coded as `levels`, from its exact
    /// reconstruction and the frozen CDF rows; `None` when the decoder would
    /// infer another type for the levels.
    fn luma_cost(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        prediction: &[u16],
        levels: &[i32],
    ) -> core::result::Result<Option<u128>, TileWriterError> {
        let eob = eob(tx, levels)?;
        if eob > 0
            && syntax
                .inferred_luma_tx_type(tx, eob)?
                .is_some_and(|t| t != tx.tx_type)
            || tx.ist != Ist::OFF && !syntax.ist_coded(tx, eob)?
        {
            return Ok(None);
        }
        let distortion = if eob == 0 {
            self.source.sse(tx, prediction)?
        } else {
            tx_choice::reconstruct(
                syntax,
                prediction,
                tx,
                levels,
                (self.qindex, self.bit_depth),
                &mut self.recon,
            )?;
            self.source.sse(tx, &self.recon.recon)?
        };
        let cost = RdCost {
            distortion,
            rate: block_rate(syntax, &mut RateSink::frozen(), tx, levels, false)?,
        };
        Ok(Some(cost.cost(self.lambda)))
    }
}

/// Moves one level of `levels` (and its `dequant`) so that the block keeps
/// the § 5.20.7.27 hidden parity `parity`; `rates` ranks the moves, else only
/// the scan index 0 level moves. Returns the `J` change of the move.
fn hide<R: CoeffRates>(
    parity: Option<ParityHiding>,
    (block, coeffs, lambda_q8): (&RdoqBlock<'_>, &[i32], u64),
    rates: Option<&mut R>,
    (levels, dequant): (&mut [i32], &mut [i32]),
) -> core::result::Result<i128, TileWriterError> {
    let Some(parity) = parity else {
        return Ok(0);
    };
    let holds = |levels: &[i32]| parity.holds(levels).map_err(TileWriterError::from);
    if holds(levels)? {
        return Ok(0);
    }
    let moves = parity_moves(block, coeffs, rates, lambda_q8, levels).map_err(kernel)?;
    hide_parity(holds, moves, (levels, dequant))
}

/// Rotated U/V levels with their `cctx_type`.
type RotatedPair = (Vec<i32>, Vec<i32>, u8);

fn plane_id(plane: usize) -> core::result::Result<PlaneId, TileWriterError> {
    [PlaneId::Y, PlaneId::U, PlaneId::V]
        .get(plane)
        .copied()
        .ok_or(TileWriterError::Unsupported("plane index"))
}

fn kernel(error: crate::kernels::KernelError) -> TileWriterError {
    TileWriterError::Kernel(error)
}

#[cfg(test)]
#[path = "intra_frame_tests.rs"]
mod tests;
