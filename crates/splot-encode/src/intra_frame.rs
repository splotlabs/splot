// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Frame coding: the RD partition and mode search of each superblock, with
//! intra and single-reference inter leaves, residual coding, and the temporal
//! unit of a key or inter frame.

use std::sync::Arc;

use crate::encoder_syntax::{
    BruMode, EncoderReferences, IntraTileSyntax, Ist, LeafBlock, Palette, ParityHiding, Partition,
    PartitionNode, Samples, SharedRecon, TransformBlock, TxType, recon_params_for_segment,
    tile_count, tx_log2,
};
use crate::headers::{
    EncoderStreamParams, EncoderToolFlags, FrameFilterParams, FrameTiles, SeqTiles,
    build_encoder_sequence_header,
};
#[cfg(test)]
use splot_core::headers::frame::FrameHeaderCore;
use splot_core::headers::frame::{FrameSize, RESTRICTED_ORDER_HINT};
use splot_core::headers::sequence::{
    BitDepthIdc, CdefOnSkipTxfm, ChromaFormatIdc, LcrId, SequenceHeader, SuperblockSize,
};
use splot_core::types::ExtendedLayerId;
use splot_parallel::{Background, WorkerPool};
use splot_recon::{
    BitDepth, CCTX_MTX, DequantBlockParams, PixelFormat, PlaneId, secondary_transform_layout,
};

use crate::bru::{self, BruPrepared};
use crate::cfl_filter::cfl_ds_filter;
pub(crate) use crate::coded_state::{CodedState, PastFrames};
use crate::coded_state::{IntraCells, intra_leaves};
use crate::config::{Config, TileLayout};
use crate::encoder::CodedFrame;
pub(crate) use crate::error::coding;
use crate::error::{Error, Result};
use crate::frame::{SourceFrame, by_depth};
use crate::gop::{self, GopFrame, GopStep};
use crate::grain;
use crate::intrabc::BvSearch;
use crate::kernels::rdoq::{
    Coded, CoeffRates, QuantizedSpan, RdoqBlock, hide_parity, rdoq, rdoq_fsc,
};
use crate::kernels::tcq::{TcqScratch, tcq};
use crate::kernels::{ForwardTransform2d, Quantizer, kernels};
use crate::level::removal_timing_obu;
use crate::loop_filter::{CodedTile, FilteredFrame, FirstPass, FrameDecisions, finish_frame};
use crate::mode_decision::{TrialScratch, TrialWorkers, refine_tree};
use crate::motion_search::MotionSearch;
use crate::padded_source::Source;
use crate::palette::PaletteSearch;
use crate::preset::{
    CoeffLevel, FrameKind, LeafRefine, PresetContext, PresetParams, ResolutionClass,
};
use crate::rate_control::FrameType;
use crate::rd::coeff_rate::{CdfCoeffRates, RateSink, RowCaches, block_rate};
use crate::rd::{Lambda, RdCost};
use crate::screen::SourceHashTables;
use crate::tile_writer::coeffs::{eob, known_eob};
use crate::tile_writer::{
    KeyFrameTileWriter, ResidualCoder, SuperblockDecision, TileWriterError, TransformDecision,
};
use crate::tpl;
use crate::tx_choice;
use crate::user_qm;
use crate::wavefront;

/// The steps that a frame with TCQ adds to `base_q_idx` at the same lambda
/// where [`PresetParams::tcq_own_step`] is on: TCQ has a lower distortion than a scalar
/// quantizer of the same step.
const TCQ_QINDEX_OFFSET: u16 = 2;
/// The largest `delta_q` of a frame, an `su(7)` (§ 5.18.6.3).
const MAX_FRAME_DELTA_Q: i8 = 63;
/// The trellis multiplier of the other frames in percent of the RDOQ one.
const TCQ_LAMBDA_PERCENT: u64 = 80;

/// The chroma delta of all frames, which takes [`TCQ_QINDEX_OFFSET`] back: TCQ
/// codes luma only, so a larger chroma step has no lower distortion that pays
/// for it. A frame without the offset codes the opposite delta.
fn tcq_base_uv_delta_q(preset: &PresetParams) -> i8 {
    if preset.tcq_own_step() {
        -(TCQ_QINDEX_OFFSET as i8)
    } else {
        0
    }
}

/// Quantizer deadzone in Q8 (`128` rounds to nearest).
pub(crate) const DEADZONE_ROUNDING_Q8: u32 = 96;

/// What the plan of a lookahead window knows about its frames.
#[derive(Clone, Default)]
pub(crate) struct PlannedWindow {
    global_models: Arc<crate::global_motion::GlobalModels>,
    /// The lookahead's open-loop motion.
    open_loop: Arc<crate::lookahead::OpenLoopMotion>,
    /// The frames that code `allow_bawp = 0`.
    steady_frames: Arc<Vec<u64>>,
    importance: Arc<tpl::BlockImportance>,
}

/// Codes key frames and inter frames.
pub(crate) struct IntraFrameCoder {
    params: EncoderStreamParams,
    pub(crate) sequence: SequenceHeader,
    pub(crate) bit_depth: BitDepth,
    pub(crate) chroma: PixelFormat,
    preset: PresetParams,
    /// Whether the stream uses low-delay (`mini_gop_size == 1`) hierarchy.
    low_delay: bool,
    /// Whether inter frames search the block hashes of the coded sources.
    hashes_sources: bool,
    /// What the next frame in coding order codes against.
    pub(crate) state: CodedState,
    /// Global atlas and local LCR/OPS before the sequence header (§ 7.3.6).
    pre_seq_obus: Vec<u8>,
    /// Extended layer id (`obu_xlayer_id`, `0..=30`) of this stream (§ 5.2.2).
    pub(crate) xlayer: ExtendedLayerId,
    atlas: bool,
    /// Content and multi-frame headers at each random access point.
    content_obus: Vec<u8>,
    key_metadata: Vec<u8>,
    /// [`crate::Config::frame_metadata`] and the frame rate it counts in.
    frame_metadata: (crate::content::FrameMetadata, (u32, u32)),
    /// [`crate::Config::multi_frame_header`].
    multi_frame_header: bool,
    pub(crate) tiles: FrameTiles,
    /// [`crate::Config::tile_groups`].
    tile_groups: u32,
    /// Codes the frames of the line and the tiles of a frame; `None` with one thread.
    pool: Option<WorkerPool>,
    /// The global motion models every inter frame codes, set by tests.
    #[cfg(test)]
    global_motion: [Option<[i32; 6]>; splot_core::headers::frame::REFS_PER_FRAME],
    /// What the plan knows about the next frames to code.
    pub(crate) window: PlannedWindow,
    /// The film grain of the planned frames.
    grain: grain::GrainSession,
    /// Active § 5.13 user-defined quantizer matrices (`quant_matrices == 4`).
    user_qm: Option<Arc<user_qm::UserQmConfig>>,
    /// What the committed frames leave besides their references.
    pub(crate) past: PastFrames,
    /// Source frame and base qindex cached for reference slot 0 when BRU is on.
    pub(crate) slot0_source: Option<(Arc<SourceFrame>, u32)>,
    /// Stops the frames of a cancelled encoder.
    pub(crate) cancel: crate::cancel::CancelToken,
    /// Counts the searched superblocks of the encoder's frames.
    pub(crate) progress: crate::progress::Progress,
    /// The frames that tests code in place of real ones.
    #[cfg(test)]
    pub(crate) fake: Option<crate::test_support::FakeFrames>,
    /// What the next frames collect for the encoder's decision trace.
    trace: Option<crate::trace::FrameSpec>,
}

pub(crate) use crate::gop::frame_tiles;

impl IntraFrameCoder {
    #[cfg(test)]
    pub(crate) fn new(config: &Config) -> Result<Self> {
        let [normal, _] = config.validated_presets(|_, _| {})?;
        Self::with_preset(config, &normal)
    }

    /// The stream of `config` and `preset`. A single picture codes no
    #[cold]
    fn stream_params(
        config: &Config,
        preset: &PresetParams,
        seq_id: u8,
    ) -> Result<EncoderStreamParams> {
        let sb_size = match preset.max_block_log2 {
            8.. if config.height >= u32::from(preset.sb256_min_height) => {
                SuperblockSize::Block256x256
            }
            7.. => SuperblockSize::Block128x128,
            _ => SuperblockSize::Block64x64,
        };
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
            sb_size,
            tools: EncoderToolFlags {
                cdef: true,
                loop_restoration: true,
                ccso: preset.ccso_candidates > 0,
                gdf: preset.gdf_candidates > 0,
                cfl: true,
                ibp: true,
                intra_edge_filter: true,
                mrls: preset.mrl_trials > 0,
                intra_ist: preset.intra_ist_trials > 0,
                inter_ddt: preset.inter_ddt,
                inter_ist: preset.inter_ist_trials > 0,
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
                avg_cdf: preset.cdf_carry.then_some(
                    preset.cdf_avg_across_tiles
                        && preset.cdf_update_tile == 0
                        && config.tiles.has_multiple_tiles(
                            preset.auto_tiles,
                            (config.width, config.height),
                            sb_size,
                        ),
                ),
                ref_frame_mvs: preset.mv_prediction,
                refmvbank: preset.mv_prediction,
                drl_reorder: preset.mv_prediction.then_some(!preset.drl_reorder_always),
                mv_traj: preset.mv_prediction && preset.mv_traj,
                max_drl_bits_minus_1: u32::from(preset.drl_bits.saturating_sub(1)),
                max_bvp_drl_bits_minus_1: u32::from(preset.intrabc_drl),
                same_ref_compound: preset.searches_same_ref_pairs(),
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
                explicit_ref_frame_map: !config.single_picture,
                seq_tiles: match config.tiles {
                    TileLayout::Auto | TileLayout::Uniform { .. } if preset.seq_tile_info > 0 => {
                        let size = (config.width, config.height);
                        let (cols_log2, rows_log2) =
                            config.tiles.uniform_log2(preset.auto_tiles, size);
                        Some(SeqTiles {
                            cols_log2,
                            rows_log2,
                            allow_tile_info_change: preset.seq_tile_info > 1,
                        })
                    }
                    _ => None,
                },
                disable_loopfilters_across_tiles: config.disable_loopfilters_across_tiles,
                short_refresh: preset.short_refresh,
                plane_delta_q: preset.plane_delta_q(),
                base_uv_delta_q: tcq_base_uv_delta_q(preset),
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

    /// A coder of `config` with the search limits of `preset`.
    #[cfg(test)]
    pub(crate) fn with_preset(config: &Config, preset: &PresetParams) -> Result<Self> {
        Self::from_preset(
            config,
            preset,
            worker_pool(config, None)?,
            0,
            crate::simd_backend(),
        )
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn from_preset(
        config: &Config,
        preset: &PresetParams,
        pool: Option<WorkerPool>,
        seq_header_id: u8,
        backend: Option<splot_core::simd::SimdBackend>,
    ) -> Result<Self> {
        let params = Self::stream_params(config, preset, seq_header_id)?;
        let (sequence, references) = sequence_state(&params, backend)?;
        let grain = grain::GrainSession::new(config, references.backend);
        let xlayer = ExtendedLayerId::from_bits(config.extended_layer);
        let pre_seq_obus = crate::content::pre_sequence_obus(
            config.atlas,
            preset.layer_records,
            &sequence,
            xlayer,
        )?;
        let tiles = frame_tiles(config, preset, (&params, &sequence))?;
        let user_qm =
            user_qm::UserQmConfig::for_preset(preset, sequence.general.chroma_format_idc)?;
        Ok(Self {
            params,
            state: CodedState::new(references),
            pre_seq_obus,
            xlayer,
            atlas: config.atlas,
            content_obus: crate::content::content_obus(config, xlayer, seq_header_id)?,
            key_metadata: config.key_frame_metadata.obus(xlayer)?,
            frame_metadata: (config.frame_metadata.clone(), config.frame_rate),
            multi_frame_header: config.multi_frame_header,
            sequence,
            bit_depth: config.bit_depth,
            chroma: config.chroma,
            preset: *preset,
            low_delay: crate::encoder::base_mini_gop_size(config, preset) == 1
                && !config.bru
                && config.embedded_layers == 1
                && preset.max_tlayer_id == 0,
            hashes_sources: preset.palette
                && preset.fsc
                && !config.single_picture
                && config.keyint.get() > 1,
            tile_groups: config.tile_groups.get(),
            tiles,
            pool,
            #[cfg(test)]
            global_motion: [None; splot_core::headers::frame::REFS_PER_FRAME],
            window: PlannedWindow::default(),
            grain,
            user_qm: user_qm.map(Arc::new),
            past: PastFrames::default(),
            slot0_source: None,
            cancel: crate::cancel::CancelToken::default(),
            progress: crate::progress::Progress::default(),
            #[cfg(test)]
            fake: None,
            trace: None,
        })
    }
}

impl IntraFrameCoder {
    /// Starts the sequence at coding index `next_frame` and `display_index`.
    pub(crate) fn set_sequence_start(&mut self, next_frame: u64, display_index: u64) {
        self.past.frames = next_frame;
        self.past.random_access = next_frame;
        self.past.presentation = crate::content::PresentationClock::at(display_index);
    }

    /// Receives the block importances of the next frames to code, which
    /// replace the previous ones.
    pub(crate) fn set_block_importance(&mut self, importance: tpl::BlockImportance) {
        self.window.importance = Arc::new(importance);
    }

    /// Whether the coder codes global motion models.
    pub(crate) fn wants_global_motion(&self) -> bool {
        self.preset.global_motion > 0
    }

    /// Receives the global motion models of the next frames to code, which
    /// replace the previous ones.
    pub(crate) fn set_global_motion(&mut self, models: crate::global_motion::GlobalModels) {
        self.window.global_models = Arc::new(models);
    }

    /// Receives the open-loop motion of the next frames to code, which
    /// replaces the previous one.
    pub(crate) fn set_open_loop_motion(&mut self, motion: crate::lookahead::OpenLoopMotion) {
        self.window.open_loop = Arc::new(motion);
    }

    /// Receives the display indices of the next frames to code that need no
    /// BAWP, which replace the previous ones.
    pub(crate) fn set_steady_frames(&mut self, frames: Vec<u64>) {
        self.window.steady_frames = Arc::new(frames);
    }

    /// The worker pool the coder runs on, which the lookahead shares.
    pub(crate) fn pool(&self) -> Option<WorkerPool> {
        self.pool.clone()
    }

    /// Receives what the next frames collect for the decision trace.
    pub(crate) fn set_decision_trace(&mut self, trace: Option<crate::trace::FrameSpec>) {
        self.trace = trace;
    }

    /// Stores a coded frame in the references, in coding order.
    pub(crate) fn commit(&mut self, frame: &mut CodedFrame) -> Result<()> {
        if let Some(used) = frame.warp {
            self.state.warp_gate.record(used);
        }
        self.grain.commit();
        #[cfg(test)]
        if self.fake.is_some() {
            return Ok(());
        }
        let index = self.past.frames;
        self.past.frames += 1;
        if let Some(core) = frame.tip_output.take() {
            return self
                .state
                .references
                .update_tip_output(&core)
                .map_err(coding("TIP output update"));
        }
        if let Some(inactive) = frame.bru_inactive.take() {
            return bru::commit_bru_inactive(self, inactive, frame.recon.share());
        }
        let core = self.state.store(frame)?;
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
            self.past.random_access = index;
        }
        if frame.frame_type == FrameType::Key {
            self.past.key_frames = self.past.key_frames.wrapping_add(1);
            self.past.presentation.key(frame.display_index);
        }
        Ok(())
    }

    /// Makes the reference changes the decoder makes at the header of
    /// `first`, the first frame of a wave, before the wave codes: the end of
    /// the leading frames of an open-loop key frame at a regular frame
    /// (§ 5.18.1) and the restricted references of a restricted switch frame
    /// (§ 5.18.2).
    pub(crate) fn start_wave(&mut self, first: &GopFrame) -> Result<()> {
        if !first.leading && first.opens_temporal_unit {
            self.state
                .references
                .end_leading_frames()
                .map_err(coding("leading frames"))?;
        }
        if first.switch == Some(gop::SwitchKind::Restricted) {
            self.state
                .references
                .restrict_for_switch()
                .map_err(coding("restricted switch frame"))?;
        }
        Ok(())
    }

    /// Emits `OBU_BRIDGE_FRAME`s (plus a leading temporal delimiter when
    /// `plan.opens_temporal_unit`) before coding a down-scaled inter frame.
    pub(crate) fn emit_bridges(
        &mut self,
        plan: &mut GopFrame,
        target: FrameSize,
        protected_slots: u32,
    ) -> Result<Vec<u8>> {
        crate::bridge::emit_bridges_for_frame(self, plan, target, protected_slots)
    }

    /// A temporal delimiter (when `opens_temporal_unit`), the metadata OBUs of
    /// the output frame `display_index` and the show-existing frame that
    /// outputs the frame in `slot`, with the explicit `order_hint` when given,
    /// as an `OBU_LEADING_SEF` when `leading`.
    pub(crate) fn show_existing_frame(
        &mut self,
        slot: u32,
        order_hint: Option<u32>,
        flags: gop::ShowExistingFlags,
        display_index: u64,
    ) -> Result<Vec<u8>> {
        #[cfg(test)]
        if self.fake.is_some() {
            return Ok(crate::test_support::FakeFrames::show(
                slot, order_hint, flags,
            ));
        }
        let (film_grain, grain_obu) = if self.params.tools.film_grain {
            self.grain.take_shown()?
        } else {
            (None, Vec::new())
        };
        let tlayer = self
            .state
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
            &self.sequence,
            slot,
            order_hint,
            (film_grain, self.multi_frame_header, flags, &metadata),
            (self.xlayer, tlayer),
        )?;
        if let Some((previous, hash)) = &self.state.shown_hash
            && slot == *previous
        {
            unit.extend_from_slice(hash);
        } else if let Some(hash) = self.frame_metadata.0.decoded_frame_hash {
            let refs = &self.state.references;
            let (Some(recon), Some(mlayer)) =
                (refs.reference_slot_frame(slot), refs.slot_mlayer_id(slot))
            else {
                return Err(Error::Unsupported {
                    what: "a show-existing frame without a stored reference",
                });
            };
            let layers = (self.xlayer, mlayer, tlayer);
            let obu =
                by_depth!(&recon, recon => hash.obu(refs.backend, recon, &self.sequence, layers))?;
            unit.extend_from_slice(&obu);
            self.state.shown_hash = Some((slot, obu));
        }
        let obu_type = if flags.leading {
            splot_core::types::ObuType::LeadingSef
        } else {
            splot_core::types::ObuType::RegularSef
        };
        self.state
            .references
            .show_existing(slot, order_hint.is_none(), obu_type)
            .map_err(coding("show-existing frame"))?;
        Ok(unit)
    }

    /// Fixes the sequence tools for the `first` frame. A single picture
    /// infers `apply_grain = 1` (§ 5.18.10.1), so a frame without noise
    /// takes a sequence without film grain.
    #[cold]
    pub(crate) fn start_sequence(&mut self, first: grain::GrainInput<'_>) -> Result<()> {
        let mut tools = self.params.tools;
        if self.preset.cfl_filter {
            tools.cfl_ds_filter = cfl_ds_filter(self.state.references.backend, first.frame);
        }
        if tools.single_picture && tools.film_grain {
            tools.film_grain = self.grain.estimate(first, self.chroma)?.is_some();
        }
        self.set_tools(tools)
    }

    /// Plans the film grain of `step` from its source before a filter, which would smooth the
    /// noise. The steps come in coding order.
    pub(crate) fn plan_grain(
        &mut self,
        step: &GopStep,
        input: grain::GrainInput<'_>,
    ) -> Result<()> {
        if !self.params.tools.film_grain {
            return Ok(());
        }
        let (chroma, chroma_idc) = (self.chroma, self.params.chroma);
        match *step {
            GopStep::Code(plan) => self.grain.plan_frame(input, &plan, chroma, chroma_idc),
            GopStep::ShowExisting { slot, leading, .. } => {
                let tlayer =
                    self.state
                        .references
                        .slot_tlayer_id(slot)
                        .ok_or(Error::Unsupported {
                            what: "a show-existing frame of a slot outside the sequence",
                        })?;
                self.grain
                    .plan_shown(input, chroma, chroma_idc, tlayer, leading)
            }
        }
    }
}

/// The workers of an encoder of `config`, which do the [`Background`] while they
/// are free; `None` with one thread.
pub(crate) fn worker_pool(
    config: &Config,
    background: Option<Background>,
) -> Result<Option<WorkerPool>> {
    (config.threads.resolve().get() > 1)
        .then(|| match background {
            Some(background) => WorkerPool::with_background(config.threads, background),
            None => WorkerPool::new(config.threads),
        })
        .transpose()
        .map_err(coding("worker pool"))
}

/// Checks the frame setup without starting a worker pool.
pub(crate) fn check_frame_setup(config: &Config, preset: &PresetParams) -> Result<()> {
    let params = IntraFrameCoder::stream_params(config, preset, 0)?;
    let sequence = sequence_view(&params)?;
    let xlayer = ExtendedLayerId::from_bits(config.extended_layer);
    crate::content::pre_sequence_obus(config.atlas, preset.layer_records, &sequence, xlayer)?;
    frame_tiles(config, preset, (&params, &sequence))?;
    crate::content::content_obus(config, xlayer, 0)?;
    config.key_frame_metadata.obus(xlayer)?;
    Ok(())
}

pub(crate) fn sequence_view(params: &EncoderStreamParams) -> Result<SequenceHeader> {
    build_encoder_sequence_header(params).map_err(coding("sequence header"))
}

/// The sequence header of the stream and empty references.
fn sequence_state(
    params: &EncoderStreamParams,
    backend: Option<splot_core::simd::SimdBackend>,
) -> Result<(SequenceHeader, EncoderReferences)> {
    let sequence = sequence_view(params)?;
    let references =
        EncoderReferences::with_backend(&sequence, backend).map_err(coding("reference buffer"))?;
    Ok((sequence, references))
}

mod fork;
mod tip_output;
#[cfg(test)]
pub(crate) use tip_output::TIP_OUTPUT_FORCED;

impl IntraFrameCoder {
    /// Whether the coded blocks of a frame decide on the tools of later ones.
    pub(crate) const fn gates_warp(&self) -> bool {
        self.preset.warp > 2
    }

    /// Rebuilds the sequence with `tools`; call it before the first frame.
    #[cold]
    #[inline(never)]
    fn set_tools(&mut self, tools: EncoderToolFlags) -> Result<()> {
        if tools != self.params.tools {
            self.params.tools = tools;
            let (sequence, references) =
                sequence_state(&self.params, Some(self.state.references.backend))?;
            (self.sequence, self.state) = (sequence, CodedState::new(references));
            self.pre_seq_obus = crate::content::pre_sequence_obus(
                self.atlas,
                self.preset.layer_records,
                &self.sequence,
                self.xlayer,
            )?;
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

    /// The importance of the blocks of `plan`, unless `src` has another size than the
    /// frames of the lookahead.
    fn importance(&self, plan: &GopFrame, src: &SourceFrame) -> Option<tpl::FrameImportance<'_>> {
        let max_size = (self.params.width, self.params.height);
        crate::resize::frame_size_override(src, max_size)
            .is_none()
            .then(|| self.window.importance.frame(plan))
            .flatten()
    }

    /// The `(qindex offset, lambda log2 Q8)` of each superblock of `plan`
    fn superblock_quant(&self, plan: &GopFrame, src: &SourceFrame) -> Vec<(i16, i16)> {
        let grid = self.superblock_grid(plan, src);
        tpl::superblock_quant(self.importance(plan, src), grid, &self.preset)
    }

    /// The `(columns, rows, luma side)` of the superblocks of `plan` at `source`'s size.
    pub(crate) fn superblock_grid(
        &self,
        plan: &GopFrame,
        source: &SourceFrame,
    ) -> (usize, usize, usize) {
        let sb_size = self.sequence.frame_sb_size(plan.is_intra());
        let sb = 4 * splot_core::tile::num_4x4_blocks_wide(sb_size) as usize;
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
            self.past.presentation,
            (*frame_rate, self.xlayer, mlayer, tlayer),
        )
    }

    /// Codes `source` as `plan` at quantizer `qp` against the committed
    /// references; non-empty `sb_quant`, one `(qindex offset, lambda log2
    /// Q8)` per superblock in frame raster order, moves the qindex of each
    /// superblock through `delta_q` and scales its lambda.
    /// The context of the [`crate::preset::Levels`] fields for `plan` coded
    /// at `qindex`.
    pub(crate) const fn preset_context(&self, plan: &GopFrame, qindex: u32) -> PresetContext {
        let frame = if self.low_delay && !plan.is_intra() && plan.show_frame {
            FrameKind::Base
        } else {
            FrameKind::of(plan.is_intra(), plan.layer, plan.refresh_frame_flags)
        };
        PresetContext {
            resolution: ResolutionClass::of(self.params.width, self.params.height),
            frame,
            coeff: CoeffLevel::of(crate::rd::qindex_8bit(qindex, self.bit_depth)),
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
        let state = &self.state;
        let plan = &GopFrame {
            primary_slot: plan.primary_slot.filter(|_| self.preset.cdf_carry),
            ..*plan
        };
        let qindex = u32::from(qp);
        let context = self.preset_context(plan, qindex);
        let qindex_8bit = crate::rd::qindex_8bit(qindex, self.bit_depth);
        let mut tools = gop::frame_tools((&self.preset, context), &self.tiles, qindex_8bit);
        if plan.switch.is_some() {
            (tools.2.1, tools.2.3, tools.2.9) = (false, None, None);
        }
        let single = self.params.tools.single_picture;
        tools.0.allow_tcq = self.preset.tcq.at(context) && !single;
        let post_restricted_switch = state.restricted_switch_open
            && (self.params.tools.opfl_refine || self.params.tools.refinemv);
        if !plan.is_intra() {
            tools.0.allow_intrabc = self.preset.intrabc_inter
                && !(post_restricted_switch && self.params.tools.refmvbank);
        }
        let ids = (1u32 << self.preset.long_term_id_bits) - 1;
        if plan.frame_type == FrameType::Key && ids > 0 && !single {
            tools.0.long_term_id_plus_1 = 1 + self.past.key_frames % ids;
        }
        tools.0.disable_cdf_update = self.preset.disable_cdf_update;
        tools.0.disable_cross_frame_cdf_init = self.preset.primary_default_cdfs;
        tools.0.choose_primary_ref_frame = self.preset.primary_ref_choose;
        tools.0.allow_bawp =
            !self.window.steady_frames.contains(&plan.display_index) && !post_restricted_switch;
        let nominal = qindex;
        let tcq = tools.0.allow_tcq || (single && self.params.tools.tcq);
        let offset = if tcq && qp > 0 && self.preset.tcq_own_step() {
            TCQ_QINDEX_OFFSET.min(crate::rate_control::max_qindex(self.bit_depth) - qp)
        } else {
            0
        };
        let qindex = nominal + u32::from(offset);
        let user_qm = self.user_qm.as_deref();
        let frame_qm = user_qm::frame_qm_level(user_qm, &self.preset, qindex, self.bit_depth);
        tools.0.qm_level = frame_qm;
        if qindex == 0 {
            tools.0.tx_mode = splot_core::headers::frame::TxMode::Only4x4;
        }
        let [y, u, v] = self.preset.plane_delta_q();
        let uv = tcq_base_uv_delta_q(&self.preset) + offset as i8;
        let [u, v] = [u, v].map(|delta| (delta - uv).min(MAX_FRAME_DELTA_Q));
        tools.0.plane_delta_q = [y, u, v];
        tools.0.multi_frame_header = self.multi_frame_header;
        let max_size = (self.params.width, self.params.height);
        tools.0.frame_size = crate::resize::frame_size_override(source, max_size);
        #[cfg(test)]
        {
            tools.2.7 = self.global_motion;
        }
        if !plan.is_intra() && tools.0.frame_size.is_none() && !self.window.global_models.is_empty()
        {
            let probe = plan.header(
                &self.sequence,
                &state.references,
                qindex,
                &FrameFilterParams::default(),
                tools,
            )?;
            crate::resize::fill_unscaled_global_models(
                &mut tools.2.7,
                plan,
                probe.inter.as_ref(),
                state.references.header_view(),
                &self.window.global_models,
                max_size,
            );
        }
        let turns = crate::global_motion::turns(&self.window.global_models, plan.display_index);
        tools.2.6 &= match self.preset.warp {
            0..=1 => turns,
            2 => true,
            _ => state.warp_gate.allows(plan.layer),
        };
        let codes_delta_q = sb_quant.iter().any(|&(offset, _)| offset != 0);
        tools.0.delta_q_res = codes_delta_q.then_some(self.preset.delta_q_res);
        let segments = if self.preset.segmentation > 0 {
            crate::segmentation::configure_frame(
                &self.preset,
                &self.sequence,
                &state.references,
                plan,
                source,
                self.importance(plan, source),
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
        let (film_grain, grain_obu) = if self.params.tools.film_grain {
            self.grain.of_frame(plan)?
        } else {
            (None, &[][..])
        };
        let removal = removal_timing_obu(
            &self.params.tools,
            plan,
            self.past.random_access,
            self.xlayer,
        )?;
        let key = plan.frame_type == FrameType::Key;
        let chroma = self.sequence.general.chroma_format_idc;
        let qm_obu = user_qm::obu_for_frame(user_qm, &self.preset, chroma, self.xlayer, plan)?;
        let key_obus = [
            if plan.is_random_access() {
                &self.content_obus[..]
            } else {
                &[]
            },
            if key { &self.key_metadata } else { &[] },
            &removal,
            &qm_obu,
            grain_obu,
            &self.frame_obus(plan)?,
        ]
        .concat();
        tools.0.film_grain = film_grain;
        if tools.2.3.is_some() || tools.2.5 != 0 {
            let probe = plan.header(
                &self.sequence,
                &state.references,
                qindex,
                &FrameFilterParams::default(),
                tools,
            )?;
            if !state.references.tip_pair_available(&probe) {
                tools.2.3 = None;
                if !self.preset.opfl_refine_choose {
                    tools.2.5 = gop::REFINE_NONE;
                }
            } else if crate::resize::any_ref_scaled(&probe, state.references.header_view()) {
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
                    &self.sequence,
                    &state.references,
                    qindex,
                    &FrameFilterParams::default(),
                    tools,
                )?;
                tools.2.5 = crate::mode_decision::choose_opfl_refine_type(
                    &self.sequence,
                    &probe,
                    &state.references,
                    source,
                    (self.chroma, self.bit_depth, nominal),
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
            plan.header_with_bru(
                &self.sequence,
                &state.references,
                qindex,
                f,
                tools,
                bru_params,
            )
        };
        let core = header(&FrameFilterParams::default())?;
        let start = state
            .references
            .frame_start(&core)
            .map_err(coding("initial CDFs"))?;
        let initial = user_qm::attach_frame_start(user_qm, start);
        let new_writer = |tile| {
            KeyFrameTileWriter::with_start(&self.sequence, &core, &state.references, &initial, tile)
                .map_err(coding("tile setup"))
        };
        let mut writers = (0..tile_count(&core))
            .map(new_writer)
            .collect::<Result<Vec<_>>>()?;
        let bru_tile_active = bru_modes
            .as_ref()
            .map(|(modes, cols)| bru::apply_bru_tile_actives(&mut writers, modes, *cols));
        let first = writers.first().ok_or(Error::Unsupported {
            what: "a frame without tiles",
        })?;
        let (mi_rows, mi_cols) = first.syntax().mi_dimensions();
        let sb = first.syntax().superblock_size4() * 4;
        let padded = Source::for_tile(source, self.chroma, first.syntax());
        let lambda = Lambda::from_qindex(nominal, self.bit_depth).map_err(coding("lambda"))?;
        let lambda = lambda.with_scale_pct(u16::from(self.preset.lambda_pct));
        let tip_output = match tools.2.3 {
            Some(tip)
                if self.params.tools.tip_output
                    && plan.refresh_frame_flags == 0
                    && plan.show_frame =>
            {
                let tip = self.tip_output(
                    &padded,
                    plan,
                    (tip, film_grain, tools.0.frame_size),
                    &[&removal, grain_obu, &self.frame_obus(plan)?].concat(),
                    (&core, nominal, lambda),
                )?;
                if self.preset.tip_output >= 100 && tip.keeps_quality(state, &core) {
                    let (columns, rows, _) = self.superblock_grid(plan, source);
                    self.progress.superblocks(columns * rows);
                    return Ok(tip.frame);
                }
                Some(tip)
            }
            _ => None,
        };
        let open_loop = match &core.inter {
            Some(inter) if tools.0.frame_size.is_none() && !self.window.open_loop.is_empty() => {
                crate::resize::collect_unscaled_open_loop(
                    plan,
                    inter,
                    state.references.header_view(),
                    &self.window.open_loop,
                    max_size,
                )
            }
            _ => Vec::new(),
        };
        let mut motion = MotionSearch::new_cached(
            first.syntax(),
            &padded,
            (&self.preset, context),
            lambda,
            open_loop,
            Some(&state.references),
        )
        .map_err(coding("motion search"))?;
        if let Some(motion) = motion.as_mut().filter(|_| self.preset.warp == 2 && !turns) {
            motion.warp_bits = crate::warp::STEADY_BITS;
        }
        let fast_md_level = self.preset.fast_md.at(context);
        let inter_ibc = core
            .inter
            .as_ref()
            .is_some_and(|i| i.allow_intrabc == Some(true));
        let want_bv = core.allow_intrabc == Some(true)
            || (inter_ibc
                && (fast_md_level < 2 || (context.frame != FrameKind::Leaf && qindex_8bit < 160)));
        let bv_search =
            want_bv.then(|| BvSearch::with_backend(state.references.backend, &padded, sb));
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
        let single_pass = fast_md_level >= 2
            && self.preset.fast_partition.at(context) >= 4
            && bru_modes.is_none();
        let publishes = self.preset.ref_intra_margin != u8::MAX;
        let skips_intra = publishes
            && plan.frame_type == FrameType::Inter
            && (single_pass || self.preset.intra_gate.at(context) == u8::MAX);
        let frame_size = (mi_cols * 4, mi_rows * 4);
        let reference_intra = plan
            .primary_slot
            .filter(|_| skips_intra)
            .and_then(|slot| state.slot_intra.get(slot as usize)?.clone())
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
        let may_replay =
            crate::loop_filter::may_need_tile_replay(&self.sequence, &self.preset, context, qindex);
        let open_loop_slice = motion.map_or(&[][..], MotionSearch::open_loop);
        let guide = self.preset.guide(context);
        let fast_inputs = crate::fast_md::FastMdInputs {
            preset,
            context,
            motion,
            open_loop: open_loop_slice,
            reference_intra: reference_intra.as_deref(),
            level: fast_md_level,
            far_references: core.inter.as_ref().is_some_and(|inter| {
                reference_pairs(plan, &inter.order_hints)
                    .flatten()
                    .all(|(display, reference)| display.abs_diff(reference) > 1)
            }),
        };
        let wavefront = self.preset.wavefront && !single_pass && bru_params.is_none();
        let importance = self.importance(plan, source);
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
                return Ok((bru::non_active_decision(mode), None, None));
            }
            let segment = segments.get(index).copied();
            let (lambda, target, block_qindex) = crate::fast_md::resolve_superblock_quant(
                writer.syntax_mut(),
                coder,
                (root, sb),
                &self.preset,
                tools.0.segmentation.as_ref(),
                sb_quant.get(index).copied(),
                segment,
                (qindex, bit_depth, lambda),
                wavefront,
            )?;
            coder.trace = trace.as_ref().and_then(|trace| {
                trace.superblock(writer.tile(), root, (block_qindex, lambda, segment))
            });
            let mut tree = writer
                .search_superblock(|syntax, root| {
                    crate::fast_md::search_superblock(syntax, coder, lambda, &fast_inputs, root)
                })
                .map_err(coding("superblock search"))?;
            let mut coded = None;
            if preset.leaf_refine.at(context) != LeafRefine::Off {
                coded = writer
                    .search_superblock(|syntax, root| {
                        refine_tree(syntax, coder, lambda, &fast_inputs, (root, &mut tree))
                    })
                    .map_err(coding("leaf refinement"))?;
            }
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
                coded,
            ))
        };
        let writers = writers.into_iter().enumerate().collect();
        let with_source = |mut writer: KeyFrameTileWriter| {
            let samples = &mut writer.syntax_mut().samples;
            samples.set_source(padded).map_err(coding("tile source"))?;
            Ok(writer)
        };
        let tiles = map_tiles(self.pool.as_ref(), writers, |(tile, writer)| {
            let new_coder = || {
                let mut coder = SourceResidualCoder::new(
                    padded.subsampling(),
                    qindex,
                    bit_depth,
                    preset,
                    lambda,
                );
                coder.importance = importance.map(|f| tpl::SuperblockImportance::new(f, lambda));
                coder.intrabc = bv_search;
                coder.guide = guide.as_ref();
                coder.context = context;
                coder.opfl_refine_type = tools.2.5;
                coder.cancel = Some(&self.cancel);
                coder.fast_zero_cache.configure(
                    fast_md_level >= 2,
                    context.frame == crate::preset::FrameKind::Leaf,
                );
                coder
            };
            let mut writer = with_source(writer)?;
            if single_pass {
                return crate::fast_md::code_tile_single_pass(crate::fast_md::SinglePassTile {
                    writer,
                    coder: new_coder(),
                    inputs: &fast_inputs,
                    base_lambda: lambda,
                    qindex,
                    bit_depth,
                    sb,
                    sb_cols,
                    superblocks,
                    sb_quant,
                    segments: &segments,
                    segmentation: tools.0.segmentation.as_ref(),
                    may_replay,
                    publishes,
                    intra: &intra,
                    cancel: &self.cancel,
                    progress: &self.progress,
                    trace: trace.as_ref(),
                });
            }
            let grid = writer.superblock_grid();
            let sb_rows = grid.0;
            let trial_worker = || {
                let refs = &state.references;
                let mut syntax =
                    IntraTileSyntax::with_start(&self.sequence, &core, refs, &initial, tile)?;
                syntax.samples.set_source(padded)?;
                Ok((syntax, new_coder()))
            };
            let threads = self.pool.as_ref().filter(|pool| pool.threads().get() > 1);
            let inputs = (&fast_inputs, guide.as_ref());
            let workers =
                threads.map(|pool| TrialWorkers::new(pool, &trial_worker, inputs, grid.0 * grid.1));
            let code = || {
                if wavefront && sb_rows > 1 {
                    let row_writer = || new_writer(tile).and_then(with_source);
                    let row_coder = || {
                        let mut c = new_coder();
                        c.workers.clone_from(&workers);
                        c
                    };
                    return wavefront::code_tile(
                        self.pool.as_ref(),
                        writer,
                        row_writer,
                        row_coder,
                        search,
                    );
                }
                let mut coder = new_coder();
                coder.workers.clone_from(&workers);
                let mut decisions = if may_replay {
                    FrameDecisions::default()
                } else {
                    FrameDecisions::without_replay()
                };
                while writer.next_superblock_root().is_some() {
                    let decided = search(&mut writer, &mut coder)?;
                    decisions
                        .write_superblock(&mut writer, decided, &mut coder)
                        .map_err(coding("superblock"))?;
                }
                CodedTile::finish(writer, decisions).map_err(coding("tile finish"))
            };
            match &workers {
                Some(workers) => workers.serve(code),
                None => code(),
            }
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
            .map(|tile| tile.global_leaves_or(&tests::is_global))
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
            (padded, &state.references, self.pool.as_ref()),
            &self.cancel,
            FirstPass {
                core,
                lambda,
                start: initial.clone(),
                tiles,
                bru_tile_active: bru_tile_active.clone(),
            },
        )?;
        let tiles: Vec<&[u8]> = tiles.iter().map(Vec::as_slice).collect();
        let temporal_unit = plan.temporal_unit_with_bru(
            &self.sequence,
            &state.references,
            (qindex, &filters, tools),
            &core,
            (&tiles, self.tile_groups),
            (&self.pre_seq_obus, &key_obus, self.xlayer),
            bru_params.zip(bru_tile_active.as_deref()),
        )?;
        let source_hashes = (self.hashes_sources && plan.refresh_frame_flags != 0)
            .then(|| SourceHashTables::new(state.references.backend, source, preset))
            .flatten()
            .map(Arc::new);
        let layers = (plan.mlayer, plan.tlayer);
        let recon = SharedRecon::new(recon);
        let source_error = (self.params.tools.tip_output && plan.refresh_frame_flags != 0)
            .then(|| tip_output::frame_error(state, padded, &recon))
            .transpose()?;
        let reference = (
            core,
            initial,
            cdfs,
            ccso_blocks,
            layers,
            source_hashes,
            source_error,
        );
        let coded = CodedFrame {
            temporal_unit,
            recon,
            frame_type: plan.frame_type,
            display_index: plan.display_index,
            settled: None,
            reference: Some(reference),
            tip_output: None,
            bru_inactive: None,
            bru_source: (self.params.tools.bru && plan.refresh_frame_flags & 1 == 1)
                .then(|| (Arc::new(source.clone()), qindex)),
            intra_cells,
            trace: trace.map(crate::trace::FrameCollector::finish),
            warp: (!plan.is_intra()).then_some(crate::warp::WarpUse {
                layer: plan.layer,
                enabled: tools.2.6,
                leaves: warp_leaves,
            }),
            #[cfg(test)]
            global_leaves,
        };
        if let Some(tip) = tip_output {
            let error = match source_error {
                Some(error) => error,
                None => tip_output::frame_error(state, padded, &coded.recon)?,
            };
            let normal = tip_output::frame_cost(error, coded.temporal_unit.len(), lambda);
            if tip.cost * 100 <= normal * u128::from(self.preset.tip_output) {
                return Ok(tip.frame);
            }
        }
        Ok(coded)
    }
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
        Some(pool) => pool.try_map(items, f),
        None => items.into_iter().map(f).collect(),
    }
}

/// The children of `partition` of `node`, none for `NONE`; `None` when an
/// in-frame leaf of them, or `node` itself for `NONE`, may code neither an
/// intra nor an inter block.
pub(crate) fn codable_children(
    syntax: &IntraTileSyntax,
    node: PartitionNode,
    partition: Partition,
) -> core::result::Result<Option<Vec<PartitionNode>>, TileWriterError> {
    let codable = |child: PartitionNode| -> core::result::Result<bool, TileWriterError> {
        if !syntax.in_frame(child) {
            return Ok(true);
        }
        let leaf = syntax.leaf(child)?;
        Ok(syntax.intra_allowed(&leaf) || syntax.inter_allowed(&leaf))
    };
    if partition == Partition::None {
        return Ok(codable(node)?.then(Vec::new));
    }
    let children = syntax.children(node, partition)?;
    for &child in &children {
        if !codable(child)? {
            return Ok(None);
        }
    }
    Ok(Some(children))
}

/// Transforms and quantizes the source residual of each transform block, by
/// RDOQ when the preset asks for it, else by a deadzone quantizer, and picks
/// each luma transform type by rate and distortion.
pub(crate) struct SourceResidualCoder<'a> {
    /// The chroma subsampling shifts of the frame.
    pub(crate) subsampling: (u8, u8),
    pub(crate) qindex: u32,
    /// The frame is coded lossless (`base_q_idx = 0`, § 5.18.6.1).
    pub(crate) lossless: bool,
    pub(crate) bit_depth: BitDepth,
    preset: &'a PresetParams,
    pub(crate) lambda: Lambda,
    /// The importance of the blocks of the superblock, in a frame that has it.
    pub(crate) importance: Option<tpl::SuperblockImportance<'a>>,
    /// A deadzone candidate trial, used when `full_trials` is 0 or to rank
    /// (MDS1): quantize with the deadzone and code `DCT_DCT`.
    pub(crate) candidate: bool,
    /// A mode trial that prices plain levels: a block that hides the other
    /// parity moves its scan index 0 level instead of pricing every move.
    pub(crate) trial: bool,
    /// Price TCQ blocks as plain levels ([`IntraTileSyntax::set_scalar_trial`]).
    pub(crate) scalar: bool,
    pub(crate) fast_zero_cache: crate::fast_md::FastZeroCache,
    pub(crate) tip_satds: crate::fast_md::TipSatds,
    /// Residual, coefficient, and dequantized buffers reused across blocks.
    pub(crate) scratch: [Vec<i32>; 3],
    /// The block that is coded, with each type that its search tries, and the
    /// buffers of its secondary and dequantized coefficients.
    pub(crate) block: Option<Box<(PrimaryBlock, [Vec<i32>; 2])>>,
    /// Reused level buffer so zero-EOB blocks allocate nothing.
    levels_buf: Vec<i32>,
    /// The buffer of a type that lost its search, for the levels of the next type.
    lost_levels: Vec<i32>,
    /// The rate and the error of the block quantized last, when RDOQ or the
    /// trellis finds them.
    pub(crate) coded: Option<Coded>,
    /// The U and V coefficients of a CCTX trial.
    pub(crate) pair: [Vec<i32>; 2],
    /// The row costs and the trellis buffers reused across blocks.
    rates: (RowCaches, TcqScratch),
    /// The memo of the current superblock, in a coder that searches trees and
    /// transform partitions.
    pub(crate) types: Option<tx_choice::TypeMemo>,
    pub(crate) palette: PaletteSearch,
    /// The block hashes of the frame source, in a frame with IntraBC.
    pub(crate) intrabc: Option<&'a BvSearch>,
    /// The preset of the first search of each superblock, with a
    /// [`PresetParams::guide_margin`].
    pub(crate) guide: Option<&'a PresetParams>,
    /// The context of the frame's [`crate::preset::Levels`] fields.
    pub(crate) context: PresetContext,
    /// Active frame `opfl_refine_type` (§ 5.18.3.2): `0` none, `1` switchable, `2` all.
    pub(crate) opfl_refine_type: u8,
    /// Stops the block search of a cancelled encoder.
    pub(crate) cancel: Option<&'a crate::cancel::CancelToken>,
    /// The decision trace of the superblock in search.
    pub(crate) trace: Option<crate::trace::SearchTrace>,
    /// Per-superblock scratch buffers reused across the superblock searches.
    pub(crate) trial_scratch: TrialScratch,
    /// The workers of the tile that take leaf trials when idle.
    pub(crate) workers: Option<Arc<TrialWorkers<'a>>>,
    /// The buffers of the first partition pass, reused in the same way.
    pub(crate) first_pass: Option<crate::fast_md::FirstPass>,
}

impl<'a> SourceResidualCoder<'a> {
    /// Quantizes the following blocks at `qindex` and prices them with `lambda`.
    pub(crate) fn set_quantizer(&mut self, qindex: u32, lambda: Lambda) {
        self.qindex = qindex;
        self.lambda = lambda;
        self.fast_zero_cache
            .set_lambda(lambda, self.preset.chroma_lambda_pct, self.subsampling);
    }

    pub(crate) fn new(
        subsampling: (u8, u8),
        qindex: u32,
        bit_depth: BitDepth,
        preset: &'a PresetParams,
        lambda: Lambda,
    ) -> Self {
        Self {
            subsampling,
            qindex,
            lossless: qindex == 0,
            bit_depth,
            preset,
            lambda,
            importance: None,
            candidate: false,
            trial: false,
            scalar: false,
            tip_satds: crate::fast_md::TipSatds::new(crate::fast_md::TIP_VECTORS),
            fast_zero_cache: crate::fast_md::FastZeroCache::for_frame(preset, lambda, subsampling),
            scratch: [vec![0; 2048], vec![0; 2048], vec![0; 2048]],
            block: None,
            levels_buf: vec![0; 2048],
            lost_levels: Vec::new(),
            coded: None,
            pair: Default::default(),
            rates: Default::default(),
            types: None,
            palette: PaletteSearch::default(),
            intrabc: None,
            guide: None,
            context: PresetContext::default(),
            opfl_refine_type: match (preset.opfl, preset.opfl_refine_all) {
                (false, _) => gop::REFINE_NONE,
                (true, false) => gop::REFINE_SWITCHABLE,
                (true, true) => gop::REFINE_ALL,
            },
            cancel: None,
            trace: None,
            trial_scratch: TrialScratch::default(),
            workers: None,
            first_pass: None,
        }
    }

    /// Takes the state of `from`, a coder of the same tile, that a leaf trial reads.
    pub(crate) fn follow(&mut self, from: &Self) {
        (self.qindex, self.lambda) = (from.qindex, from.lambda);
        self.fast_zero_cache.clone_from(&from.fast_zero_cache);
        self.importance = from.importance;
        self.scalar = from.scalar;
        self.types = from.types.as_ref().map(tx_choice::TypeMemo::for_trials);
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
    /// not the first of its candidates, by `most_probable_stx_set` (tests only).
    pub(crate) static IST_LATER_KERNELS: core::cell::Cell<[usize; 4]> = const { core::cell::Cell::new([0; 4]) };
}

impl ResidualCoder for SourceResidualCoder<'_> {
    fn start_leaf(&mut self, leaf: &LeafBlock) -> core::result::Result<(), TileWriterError> {
        if let Some(importance) = &self.importance {
            let lambda = importance.leaf_lambda(crate::mode_decision::leaf_rect(leaf)?);
            self.set_quantizer(self.qindex, lambda);
        }
        Ok(())
    }

    fn prefers_dct_only(&self) -> bool {
        self.fast_zero_cache
            .prefers_dct_only(self.lossless, (self.preset, self.context))
    }

    fn take_last_eob(&mut self) -> Option<usize> {
        self.fast_zero_cache.take_last_eob()
    }

    fn palette_map(
        &mut self,
        samples: &Samples,
        leaf: &LeafBlock,
        palette: &Palette,
    ) -> core::result::Result<&[u8], TileWriterError> {
        self.palette.map(samples, leaf, palette)
    }

    fn code_luma_into(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        tx_types: &[TxType],
        out: &mut Vec<i32>,
    ) -> core::result::Result<(TxType, Ist, u8), TileWriterError> {
        let plan = tx_choice::plan_luma_types(
            (self.preset, self.context),
            tx_types,
            syntax.leaf_is_inter(),
            self.trial,
        );
        if let Some(tx) = plan.direct(self.candidate, tx) {
            return self.code_into(syntax, &tx, out);
        }
        let d = self.code_luma(syntax, tx, tx_types)?;
        self.lost_levels = core::mem::replace(out, d.levels);
        Ok((d.tx_type, d.ist, d.cctx))
    }

    /// The offered type of the preset's leading `tx_types` with the lowest
    /// `D + lambda * R`, with the exact coefficient and type rate.
    fn code_luma(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        tx_types: &[TxType],
    ) -> core::result::Result<TransformDecision, TileWriterError> {
        let mut plan = tx_choice::plan_luma_types(
            (self.preset, self.context),
            tx_types,
            syntax.leaf_is_inter(),
            self.trial,
        );
        if let Some(tx) = plan.direct(self.candidate, tx) {
            return self.code(syntax, &tx);
        }
        let cheapest;
        if plan.keep == 1 && plan.offered.len() > 1 {
            self.start_block(syntax, tx)?;
            cheapest = [self.cheapest_type(syntax, tx, plan.offered)?];
            plan.offered = &cheapest;
            if let Some(tx) = plan.direct(false, tx) {
                return self.code_type(syntax, &tx);
            }
        }
        let key = self.type_key(syntax, tx, &plan)?;
        if let Some(known) = self.code_known_type(syntax, tx, (key, &plan))? {
            return Ok(known);
        }
        self.start_block(syntax, tx)?;
        let scalar = self.scalar;
        self.scalar |= plan.scalar_types;
        let mut dct_cached = None;
        if plan.can_eob_skip() {
            let dct_tx = TransformBlock {
                tx_type: TxType::DctDct,
                ..*tx
            };
            #[cfg(test)]
            tx_choice::record_tx_evals(1);
            let decision = self.code_type(syntax, &dct_tx)?;
            let dct_eob = self.fast_zero_cache.take_last_eob();
            if tx_choice::tx_eob_skip_accepts(
                plan.eob_skip,
                eob(syntax.samples.backend(), &dct_tx, &decision.levels)?,
            ) {
                #[cfg(test)]
                tx_choice::record_eob_skip();
                let identity = TransformBlock {
                    tx_type: TxType::Idtx,
                    ..*tx
                };
                if plan.eob_skip < 3
                    || !plan.offered.contains(&TxType::Idtx)
                    || !syntax.uses_fsc(&identity)
                {
                    self.scalar = scalar;
                    if plan.scalar_types {
                        return self.code_type(syntax, &dct_tx);
                    }
                    self.fast_zero_cache.set_last_eob(dct_eob);
                    return Ok(decision);
                }
                plan.offered = &[TxType::DctDct, TxType::Idtx];
                plan.keep = plan.offered.len();
            }
            dct_cached = Some((decision, dct_eob, self.coded));
        }
        let energy = syntax.samples.whole_sse(tx)?;
        let mut best: Option<(u128, TransformDecision, Option<usize>)> = None;
        let ranked;
        let order = if plan.keep < plan.offered.len() {
            ranked = self.model_order(syntax, tx, plan.offered, plan.keep)?;
            &*ranked
        } else {
            plan.offered
        };
        #[cfg(test)]
        let mut exact = Vec::new();
        for (tried, &tx_type) in order.iter().enumerate() {
            if tried >= plan.keep && best.is_some() {
                break;
            }
            let tx = TransformBlock { tx_type, ..*tx };
            let (decision, cand_eob) = if tx_type == TxType::DctDct
                && let Some((decision, eob, coded)) = dct_cached.take()
            {
                self.coded = coded;
                (decision, eob)
            } else {
                #[cfg(test)]
                tx_choice::record_tx_evals(1);
                let d = self.code_type(syntax, &tx)?;
                (d, self.fast_zero_cache.take_last_eob())
            };
            let ist = plan.ist_trials > 0
                && known_eob(syntax.samples.backend(), &tx, &decision.levels, cand_eob)? > 1
                && syntax.ist_coded(&tx, plan.ist_probe)?;
            if plan.offered.len() == 1 && !ist {
                self.scalar = scalar;
                if plan.scalar_types {
                    return self.code_type(syntax, &tx);
                }
                self.fast_zero_cache.set_last_eob(cand_eob);
                return Ok(decision);
            }
            let mut consider = |coder: &mut Self,
                                syntax: &mut IntraTileSyntax,
                                decision: TransformDecision,
                                cand_eob: Option<usize>| {
                let coded = TransformBlock {
                    ist: decision.ist,
                    ..tx
                };
                let levels = (&*decision.levels, cand_eob);
                #[cfg(test)]
                exact.extend(
                    coder
                        .luma_cost(syntax, &coded, levels, (u128::MAX, None))?
                        .map(|cost| (tx_type, cost)),
                );
                let both_empty = cand_eob == Some(0) && matches!(best, Some((.., Some(0))));
                let cost = if both_empty {
                    None
                } else {
                    let limit = best.as_ref().map_or(u128::MAX, |&(cost, ..)| cost);
                    coder.luma_cost(syntax, &coded, levels, (limit, energy))?
                };
                let lost = match cost {
                    Some(cost) => best.replace((cost, decision, cand_eob)).map(|(_, d, _)| d),
                    None => Some(decision),
                };
                if let Some(lost) = lost {
                    coder.lost_levels = lost.levels;
                }
                Ok::<_, TileWriterError>(())
            };
            consider(self, syntax, decision, cand_eob)?;
            if ist {
                for &(_, ist) in &*self.ist_candidates(syntax, &tx, plan.ist_trials.into())? {
                    let d = self.code_type(syntax, &TransformBlock { ist, ..tx })?;
                    let cand_eob = self.fast_zero_cache.take_last_eob();
                    consider(self, syntax, d, cand_eob)?;
                }
            }
        }
        self.scalar = scalar;
        let (_, decision, winner_eob) =
            best.ok_or(TileWriterError::Shape("no luma transform type"))?;
        let chosen = TransformBlock {
            tx_type: decision.tx_type,
            ist: decision.ist,
            ..*tx
        };
        self.remember_type(key, &chosen)?;
        #[cfg(test)]
        if !self.trial && decision.ist != Ist::OFF {
            let plain = TransformBlock {
                tx_type: decision.tx_type,
                ..*tx
            };
            if self.ist_candidates(syntax, &plain, 1)?.first().map(|k| k.1) != Some(decision.ist) {
                let mut later = IST_LATER_KERNELS.get();
                later[usize::from(decision.ist.set)] += 1;
                IST_LATER_KERNELS.set(later);
            }
        }
        #[cfg(test)]
        if plan.keep == plan.offered.len() && plan.offered.len() > 1 {
            let ranked = self.model_ranking(syntax, tx, plan.offered)?;
            let rank = ranked
                .iter()
                .position(|&(_, index)| plan.offered[index] == decision.tx_type);
            let best_of = |top: usize| {
                exact
                    .iter()
                    .filter(|(t, _)| ranked[..top].iter().any(|&(_, i)| plan.offered[i] == *t))
                    .map(|&(_, cost)| cost)
                    .min()
            };
            if let (Some(all), Some(two)) = (best_of(plan.offered.len()), best_of(2)) {
                MODEL_RANKS.with_borrow_mut(|ranks| {
                    ranks.push((rank.unwrap_or(plan.offered.len()), all, two));
                });
            }
        }
        if plan.scalar_types {
            return self.code_type(syntax, &chosen);
        }
        self.fast_zero_cache.set_last_eob(winner_eob);
        Ok(decision)
    }

    fn code(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
    ) -> core::result::Result<TransformDecision, TileWriterError> {
        TransformDecision::from_into(|levels| self.code_into(syntax, tx, levels))
    }

    fn code_into(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        out: &mut Vec<i32>,
    ) -> core::result::Result<(TxType, Ist, u8), TileWriterError> {
        self.start_block(syntax, tx)?;
        self.code_type_into(syntax, tx, out)
    }

    /// Both blocks coded plainly, and in a leaf's final trial with the
    /// rotation that leaves V the least energy when it leaves less than either
    /// plain plane; the pair with the lower `D + lambda * R` wins.
    fn code_chroma_pair(
        &mut self,
        syntax: &mut IntraTileSyntax,
        [u, v]: [&TransformBlock; 2],
    ) -> core::result::Result<[TransformDecision; 2], TileWriterError> {
        if self.candidate || !self.preset.cctx || u.tx_type != v.tx_type || !syntax.cctx_coded(u, 2)
        {
            return Ok([self.code(syntax, u)?, self.code(syntax, v)?]);
        }
        let mut scratch = core::mem::take(&mut self.scratch);
        let mut pair = core::mem::take(&mut self.pair);
        let res = self.code_and_rotate_chroma_pair(syntax, [u, v], &mut scratch, &mut pair);
        (self.scratch, self.pair) = (scratch, pair);
        let (plain, rotated) = res?;
        let mut best_cost: Option<u128> = None;
        let mut winner: Option<[TransformDecision; 2]> = None;
        #[cfg(test)]
        let least_energy = rotated.first().map(|&(_, _, cctx)| cctx);
        for (u_levels, v_levels, cctx) in rotated {
            let coded = TransformBlock { cctx, ..*u };
            if !syntax.cctx_coded(&coded, eob(syntax.samples.backend(), &coded, &u_levels)?) {
                continue;
            }
            let current_best = match best_cost {
                Some(cost) => cost,
                None => *best_cost.insert(self.pair_cost(
                    syntax,
                    [u, v],
                    [&plain[0].levels, &plain[1].levels],
                    None,
                )?),
            };
            let cost = self.pair_cost(syntax, [&coded, v], [&u_levels, &v_levels], Some(()))?;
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
    /// Reads the residual of `tx` for the [`Self::code_type`] calls that follow.
    fn start_block(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
    ) -> core::result::Result<(), TileWriterError> {
        self.rates.0.invalidate();
        let (block, _) = &mut **self.block.get_or_insert_default();
        block.kind = None;
        syntax.samples.block_residual(tx, &mut block.residual)?;
        if self.fast_zero_cache.is_enabled() {
            self.find_empty(syntax, tx)?;
        }
        Ok(())
    }

    /// The started block `tx` coded with its type and secondary transform.
    fn code_type(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
    ) -> core::result::Result<TransformDecision, TileWriterError> {
        let mut levels = core::mem::take(&mut self.lost_levels);
        let (tx_type, ist, cctx) = self.code_type_into(syntax, tx, &mut levels)?;
        Ok(TransformDecision {
            tx_type,
            ist,
            cctx,
            levels,
        })
    }

    fn code_type_into(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        out: &mut Vec<i32>,
    ) -> core::result::Result<(TxType, Ist, u8), TileWriterError> {
        syntax.set_scalar_trial(self.candidate || self.trial || self.scalar);
        let mut buffers = self.block.take().unwrap_or_default();
        let (block, [secondary, dequant]) = &mut *buffers;
        let tcq_on = syntax.uses_tcq(tx);
        if block.empty && !tcq_on {
            self.block = Some(buffers);
            self.coded = None;
            self.fast_zero_cache.set_last_eob(Some(0));
            out.clear();
            return Ok((tx.tx_type, tx.ist, 0));
        }
        let res = self.primary(syntax, tx, block).and_then(|primary| {
            let (params, forward, mut coeffs) = primary;
            if let Some(params) = syntax.secondary_transform(tx)? {
                if secondary.len() < coeffs.len() {
                    secondary.resize(coeffs.len(), 0);
                }
                let out = &mut secondary[..coeffs.len()];
                kernels()
                    .forward_ist(
                        syntax.samples.backend(),
                        &secondary_transform_layout(&params)?,
                        coeffs,
                        out,
                    )
                    .map_err(kernel)?;
                coeffs = out;
            }
            let eob = if tcq_on {
                self.trellis_into(syntax, tx, (params, forward), coeffs, out)?
            } else {
                self.levels_into(syntax, tx, (params, forward), coeffs, dequant, out)?
            };
            self.finish_levels(syntax, tx, coeffs, out, (tcq_on, params, eob));
            Ok(())
        });
        self.block = Some(buffers);
        res?;
        Ok((tx.tx_type, tx.ist, 0))
    }

    fn finish_levels(
        &mut self,
        syntax: &IntraTileSyntax,
        tx: &TransformBlock,
        coeffs: &[i32],
        out: &mut Vec<i32>,
        (tcq_on, params, eob): (bool, &DequantBlockParams, Option<usize>),
    ) {
        self.fast_zero_cache.set_last_eob(eob);
        let tcq_error = match self.coded {
            Some((_, error)) if tcq_on => Some(error),
            None if tcq_on => return,
            _ => None,
        };
        let q = (
            self.lossless,
            tcq_error,
            params.dc_quant,
            params.ac_quant,
            params.dq_denom >> u32::from(tcq_on),
        );
        let zero = out.is_empty();
        self.fast_zero_cache
            .drop_sparse_inter(syntax, tx, coeffs, out, q);
        if out.is_empty() && !zero {
            self.coded = None;
        }
    }

    /// Codes plain `u` and `v` and their rotated CCTX candidates from a single
    /// forward transform of each plane.
    fn code_and_rotate_chroma_pair(
        &mut self,
        syntax: &mut IntraTileSyntax,
        [u, v]: [&TransformBlock; 2],
        [residual, plain_u, dequant]: &mut [Vec<i32>; 3],
        [u_coeffs, v_coeffs]: &mut [Vec<i32>; 2],
    ) -> core::result::Result<([TransformDecision; 2], Vec<RotatedPair>), TileWriterError> {
        syntax.set_scalar_trial(self.candidate || self.trial || self.scalar);
        let (mut u_made, mut v_made) = (None, None);
        let (u_params, u_forward) =
            self.forward(u, syntax, false, [residual, u_coeffs], &mut u_made)?;
        let (v_params, v_forward) =
            self.forward(v, syntax, false, [residual, v_coeffs], &mut v_made)?;
        u_coeffs.truncate(u_forward.coeff_width() * u_forward.coeff_height());
        v_coeffs.truncate(v_forward.coeff_width() * v_forward.coeff_height());
        let [plain_u_res, plain_v_res] = [
            (u, u_params, u_forward, u_coeffs.as_slice()),
            (v, v_params, v_forward, v_coeffs.as_slice()),
        ]
        .map(
            |(tx, p, f, c)| -> core::result::Result<_, TileWriterError> {
                self.rates.0.invalidate();
                let mut levels = Vec::new();
                let eob = self.levels_into(syntax, tx, (p, f), c, dequant, &mut levels)?;
                self.finish_levels(syntax, tx, c, &mut levels, (false, p, eob));
                Ok(TransformDecision {
                    tx_type: tx.tx_type,
                    ist: tx.ist,
                    cctx: 0,
                    levels,
                })
            },
        );
        let plain = [plain_u_res?, plain_v_res?];
        let backend = syntax.samples.backend();
        let [uu, vv, uv] = kernels().cctx_stats(backend, u_coeffs, v_coeffs);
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
            return Ok((plain, Vec::new()));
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
            kernels().cctx_rotate(backend, u_coeffs, v_coeffs, CCTX_MTX[index]);
            let cctx =
                u8::try_from(index + 1).map_err(|_| TileWriterError::Unsupported("CCTX type"))?;
            let coded = TransformBlock { cctx, ..*u };
            let (mut u_levels, mut v_levels) = (Vec::new(), Vec::new());
            self.levels_into(
                syntax,
                &coded,
                (u_params, u_forward),
                u_coeffs,
                dequant,
                &mut u_levels,
            )?;
            self.levels_into(
                syntax,
                v,
                (v_params, v_forward),
                v_coeffs,
                dequant,
                &mut v_levels,
            )?;
            out.push((u_levels, v_levels, cctx));
        }
        Ok((plain, out))
    }

    /// `D + lambda * R` of chroma blocks `u` and `v` coded as `levels`, with
    /// the decoder's cross-chroma reconstruction when `cctx` is `Some`.
    fn pair_cost(
        &mut self,
        syntax: &mut IntraTileSyntax,
        [u, v]: [&TransformBlock; 2],
        levels: [&[i32]; 2],
        cctx: Option<()>,
    ) -> core::result::Result<u128, TileWriterError> {
        let u_eob = eob(syntax.samples.backend(), u, levels[0])?;
        let (distortion, v_eob) = if let Some(()) = cctx {
            let [u_residual, v_residual] = syntax.cctx_residuals([u, v], levels)?;
            (
                syntax.samples.residual_sse(u, &u_residual)?
                    + syntax.samples.residual_sse(v, &v_residual)?,
                None,
            )
        } else {
            let v_eob = eob(syntax.samples.backend(), v, levels[1])?;
            (
                self.coded_sse(syntax, u, levels[0], u_eob)?
                    + self.coded_sse(syntax, v, levels[1], v_eob)?,
                Some(v_eob),
            )
        };
        let mut sink = RateSink::frozen();
        let rate = block_rate(syntax, &mut sink, u, levels[0], false, Some(u_eob))?
            + block_rate(syntax, &mut sink, v, levels[1], u_eob != 0, v_eob)?;
        let (sx, sy) = self.subsampling;
        let lambda = Lambda::for_chroma(self.lambda, self.preset.chroma_lambda_pct, sx, sy);
        Ok(RdCost { distortion, rate }.cost(lambda))
    }

    /// Writes the TCQ levels of the forward coefficients `coeffs` of `tx` into
    /// `out` and returns their `eob`.
    fn trellis_into(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        (params, forward): (&DequantBlockParams, &ForwardTransform2d),
        coeffs: &[i32],
        out: &mut Vec<i32>,
    ) -> core::result::Result<Option<usize>, TileWriterError> {
        let mut user_4x4 = [0u8; 16];
        let block = self.rdoq_block(tx, params, forward, &mut user_4x4)?;
        let mut lambda_q8 = self.coeff_lambda_q8(tx)?;
        if !self.preset.tcq_own_step() {
            lambda_q8 = lambda_q8 * TCQ_LAMBDA_PERCENT / 100;
        }
        out.resize(coeffs.len(), 0);
        let (rows, trellis) = &mut self.rates;
        let backend = syntax.samples.backend();
        let mut rates = CdfCoeffRates::new(syntax, tx, rows);
        let (eob, coded) = tcq(
            backend,
            &block,
            coeffs,
            (&mut rates, trellis),
            lambda_q8,
            out,
        )
        .map_err(kernel)?;
        self.coded = coded.map(|(rate, error)| (rates.with_dc_sign(rate, out[0]), error));
        if eob == 0 {
            out.clear();
        }
        Ok(Some(eob))
    }

    /// Writes the scalar or lossless levels of the forward coefficients `coeffs`
    /// of `tx` into `out` and returns their `eob` when the quantization finds it.
    fn levels_into(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        blocks: (&DequantBlockParams, &ForwardTransform2d),
        coeffs: &[i32],
        dequant: &mut Vec<i32>,
        out: &mut Vec<i32>,
    ) -> core::result::Result<Option<usize>, TileWriterError> {
        if !self.lossless {
            return self.quantize_into(syntax, tx, blocks, coeffs, dequant, out);
        }
        out.clear();
        out.extend_from_slice(coeffs);
        Ok(None)
    }

    /// [`Self::levels_into`] of a lossy block.
    fn quantize_into(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        (params, forward): (&DequantBlockParams, &ForwardTransform2d),
        coeffs: &[i32],
        dequant: &mut Vec<i32>,
        out: &mut Vec<i32>,
    ) -> core::result::Result<Option<usize>, TileWriterError> {
        let len = coeffs.len();
        if dequant.len() < len {
            dequant.resize(len, 0);
        }
        let dequant = &mut dequant[..len];
        let mut user_4x4 = [0u8; 16];
        let block = self.rdoq_block(tx, params, forward, &mut user_4x4)?;
        let parity = syntax.parity_hiding(tx);
        let fsc = syntax.uses_fsc(tx);
        let every_type = self.preset.rdoq_every_type && !self.trial;
        let rdoq_type = every_type || (tx.tx_type as u8) < TxType::Idtx as u8;
        let use_rdoq = self.preset.rdoq
            && !self.candidate
            && rdoq_type
            && !fsc
            && (!self.fast_zero_cache.is_enabled()
                || (!self.trial && !syntax.leaf_is_inter() && self.fast_zero_cache.is_screen()));
        let use_fsc_rdoq = fsc
            && self.preset.rdoq
            && self.preset.palette
            && !self.candidate
            && !self.fast_zero_cache.is_enabled();
        let rounding_q8 = self.fast_zero_cache.rounding_q8(
            syntax.leaf_is_inter(),
            crate::rd::qindex_8bit(self.qindex, self.bit_depth),
        );
        let lambda_q8 = if use_rdoq || use_fsc_rdoq || parity.is_some() {
            self.coeff_lambda_q8(tx)?
        } else {
            0
        };
        let levels = &mut self.levels_buf;
        if levels.len() < len {
            levels.resize(len, 0);
        }
        let dst = &mut levels[..len];
        let (rows, _) = &mut self.rates;
        self.coded = None;
        let backend = syntax.samples.backend();
        let span = if use_rdoq {
            let mut rates = CdfCoeffRates::new(syntax, tx, rows);
            rdoq(
                (kernels(), backend),
                &block,
                coeffs,
                &mut rates,
                lambda_q8,
                dst,
                dequant,
            )
            .map(|(eob, coded)| {
                self.coded = coded.map(|(rate, error)| (rates.with_dc_sign(rate, dst[0]), error));
                eob
            })
        } else if use_fsc_rdoq {
            let mut rates = CdfCoeffRates::new(syntax, tx, rows);
            let costs = rates.fsc()?;
            rdoq_fsc(
                (kernels(), backend),
                &block,
                coeffs,
                &costs,
                |coded| rates.eob(&block, coded),
                lambda_q8,
                (dst, dequant),
            )
            .map(|(nonzero, coded)| {
                self.coded = coded;
                nonzero
            })
        } else {
            let quantizer = block.quantizer(rounding_q8).map_err(kernel)?;
            kernels().quantize_levels(backend, &quantizer, coeffs, dst)
        }
        .map_err(kernel)?;
        if span >= ParityHiding::MIN_AC as usize && parity.is_some() {
            self.coded = None;
            let mut rate_owner =
                (!self.candidate && !self.trial).then(|| CdfCoeffRates::new(syntax, tx, rows));
            hide(
                parity,
                (&block, coeffs, lambda_q8),
                rate_owner.as_mut().map(|rates| {
                    let info = if use_rdoq {
                        QuantizedSpan::End(span)
                    } else {
                        QuantizedSpan::Nonzero(backend, span)
                    };
                    (rates, info)
                }),
                (dst, dequant),
            )?;
        }
        if span == 0 {
            out.clear();
            return Ok(Some(0));
        }
        core::mem::swap(out, levels);
        out.truncate(len);
        let dc_only = span == 1 && out[0] != 0;
        Ok((use_rdoq || dc_only).then_some(span))
    }

    #[inline]
    pub(crate) fn coeff_lambda_q8(
        &self,
        tx: &TransformBlock,
    ) -> core::result::Result<u64, TileWriterError> {
        let (log2_w, log2_h) = tx_log2(tx.tx_size)?;
        let dq = Quantizer::dq_denom_without_tcq(log2_w, log2_h);
        Ok(self.lambda.plane_coefficient_q8(
            tx.plane,
            dq,
            self.preset.chroma_lambda_pct,
            self.subsampling,
        ))
    }

    /// The RDOQ view of `tx`.
    #[inline]
    pub(crate) fn rdoq_block<'a>(
        &self,
        tx: &TransformBlock,
        params: &'a DequantBlockParams,
        forward: &ForwardTransform2d,
        user_4x4: &'a mut [u8; 16],
    ) -> core::result::Result<RdoqBlock<'a>, TileWriterError> {
        Ok(RdoqBlock {
            dc_q2: params.dc_quant,
            ac_q2: params.ac_quant,
            dq_denom: params.dq_denom,
            bit_depth: self.bit_depth,
            log2_width: forward.coeff_width().ilog2(),
            log2_height: forward.coeff_height().ilog2(),
            plane: tx.plane,
            tx_type: tx.tx_type,
            qm: user_qm::resolve_block_weights(params, user_4x4)?,
        })
    }

    /// The primary coefficients of the started `block` in the type of `tx`.
    pub(crate) fn primary<'b>(
        &self,
        syntax: &IntraTileSyntax,
        tx: &TransformBlock,
        block: &'b mut PrimaryBlock,
    ) -> core::result::Result<PrimaryCoeffs<'b>, TileWriterError> {
        let use_tcq = syntax.uses_tcq(tx);
        let kind = Some((tx.tx_type, use_tcq));
        if block.kind != kind {
            let kept = block.kind.take().is_some_and(|(t, _)| t == tx.tx_type);
            let residual = (!kept).then_some(&*block.residual);
            let (coeffs, made) = (&mut block.coeffs, &mut block.transform);
            self.forward_residual(tx, syntax, use_tcq, residual, coeffs, made)?;
            block.kind = kind;
        }
        let (params, forward) = (block.transform)
            .as_ref()
            .ok_or(TileWriterError::Shape("no primary coefficients"))?;
        let len = forward.coeff_width() * forward.coeff_height();
        Ok((params, forward, &block.coeffs[..len]))
    }

    /// The coefficients of `tx` over its prediction in the samples of `syntax`.
    pub(crate) fn forward<'t>(
        &self,
        tx: &TransformBlock,
        syntax: &mut IntraTileSyntax,
        use_tcq: bool,
        [residual, coeffs]: [&mut Vec<i32>; 2],
        made: &'t mut BlockTransform,
    ) -> core::result::Result<&'t (DequantBlockParams, ForwardTransform2d), TileWriterError> {
        syntax.samples.block_residual(tx, residual)?;
        self.forward_residual(tx, syntax, use_tcq, Some(residual), coeffs, made)
    }

    /// The coefficients of `residual` in the type of `tx`, with their quantizer and
    /// transform in `made`. Without `residual` the `coeffs` of that type stay: only the
    /// quantizer reads `use_tcq`.
    pub(crate) fn forward_residual<'t>(
        &self,
        tx: &TransformBlock,
        syntax: &IntraTileSyntax,
        use_tcq: bool,
        residual: Option<&[i32]>,
        coeffs: &mut Vec<i32>,
        made: &'t mut BlockTransform,
    ) -> core::result::Result<&'t (DequantBlockParams, ForwardTransform2d), TileWriterError> {
        let (log2_w, log2_h) = tx_log2(tx.tx_size)?;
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
        let made = &*made.insert((params, forward));
        let Some(residual) = residual else {
            return Ok(made);
        };
        let len = forward.coeff_width() * forward.coeff_height();
        let res_in = &residual[..(1usize << log2_w) * (1usize << log2_h)];
        if coeffs.len() < len {
            coeffs.resize(len, 0);
        }
        let coeffs_out = &mut coeffs[..len];
        if self.lossless {
            if tx.tx_type == TxType::Idtx {
                coeffs_out.copy_from_slice(res_in);
            } else {
                let block = <&[i32; 16]>::try_from(res_in)
                    .map_err(|_| TileWriterError::Shape("a lossless block that is not 4x4"))?;
                coeffs_out.copy_from_slice(&crate::kernels::forward_lossless_4x4(
                    syntax.samples.backend(),
                    block,
                    syntax.dpcm(tx),
                ));
            }
            return Ok(made);
        }
        kernels()
            .forward_transform_2d(syntax.samples.backend(), &made.1, res_in, coeffs_out)
            .map_err(kernel)?;
        Ok(made)
    }
}

pub(crate) fn hide<R: CoeffRates>(
    parity: Option<ParityHiding>,
    (block, coeffs, lambda_q8): (&RdoqBlock<'_>, &[i32], u64),
    rates: Option<(&mut R, QuantizedSpan)>,
    (levels, dequant): (&mut [i32], &mut [i32]),
) -> core::result::Result<i128, TileWriterError> {
    let Some(parity) = parity else {
        return Ok(0);
    };
    hide_parity(
        |l| parity.holds(l).map_err(TileWriterError::from),
        block,
        coeffs,
        rates,
        lambda_q8,
        (levels, dequant),
    )
}

type RotatedPair = (Vec<i32>, Vec<i32>, u8);

/// The quantizer, the transform and the coefficients of [`PrimaryBlock`].
pub(crate) type PrimaryCoeffs<'a> = (&'a DequantBlockParams, &'a ForwardTransform2d, &'a [i32]);

/// The quantizer and the transform of a block, which stay where they are made.
pub(crate) type BlockTransform = Option<(DequantBlockParams, ForwardTransform2d)>;

/// The residual of one transform block, and its primary coefficients in the
/// type coded last: the secondary transforms of that type share them.
#[derive(Default)]
pub(crate) struct PrimaryBlock {
    pub(crate) residual: Vec<i32>,
    /// Every type of the block quantizes to zero without TCQ.
    pub(crate) empty: bool,
    pub(crate) coeffs: Vec<i32>,
    /// The type of `coeffs` and its use of TCQ.
    pub(crate) kind: Option<(TxType, bool)>,
    pub(crate) transform: BlockTransform,
}

pub(crate) fn plane_id(plane: usize) -> core::result::Result<PlaneId, TileWriterError> {
    [PlaneId::Y, PlaneId::U, PlaneId::V]
        .get(plane)
        .copied()
        .ok_or(TileWriterError::Unsupported("plane index"))
}

pub(crate) fn kernel(error: crate::kernels::KernelError) -> TileWriterError {
    TileWriterError::Kernel(error)
}

#[cfg(test)]
#[path = "intra_frame_tests.rs"]
mod tests;
