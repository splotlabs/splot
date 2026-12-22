// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Frame coding: the RD partition and mode search of each superblock, with
//! intra and single-reference inter leaves, residual coding, and the temporal
//! unit of a key or inter frame.

use std::sync::{Arc, OnceLock};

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
    FrameSize, InterpolationFilter, RESTRICTED_ORDER_HINT, TipGlobalMv,
};
use splot_core::headers::sequence::{
    BitDepthIdc, CdefOnSkipTxfm, ChromaFormatIdc, LcrId, SequenceHeader, SuperblockSize,
};
use splot_core::types::ExtendedLayerId;
use splot_parallel::WorkerPool;
use splot_recon::{
    BitDepth, CCTX_MTX, DequantBlockParams, PixelFormat, PlaneId, secondary_transform_layout,
};

use crate::bru::{self, BruPrepared};
use crate::cfl_filter::cfl_ds_filter;
pub(crate) use crate::coded_state::CodedState;
use crate::coded_state::{IntraCells, intra_leaves};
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
use crate::kernels::{ForwardTransform2d, Quantizer, kernels};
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
    KeyFrameTileWriter, ResidualCoder, SuperblockDecision, TileWriterError, TransformDecision,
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
pub(crate) const DEADZONE_ROUNDING_Q8: u32 = 96;

/// Codes key frames and inter frames.
pub(crate) struct IntraFrameCoder {
    params: EncoderStreamParams,
    pub(crate) sequence: SequenceHeader,
    pub(crate) bit_depth: BitDepth,
    pub(crate) chroma: PixelFormat,
    preset: PresetParams,
    /// The preset row a screen-content sequence switches to; `None` keeps
    /// [`Self::preset`].
    screen: Option<PresetParams>,
    /// What the next frame in coding order codes against.
    pub(crate) state: CodedState,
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

pub(crate) use crate::gop::frame_tiles;

impl IntraFrameCoder {
    #[cfg(test)]
    pub(crate) fn new(config: &Config) -> Result<Self> {
        let [normal, screen] = config.validated_presets(|_, _| {})?;
        Self::from_presets(config, &normal, normal.screen_detect.then_some(&screen), 0)
    }

    /// The stream of `config` and `preset`. A single picture codes no
    #[cold]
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

    #[cold]
    #[inline(never)]
    pub(crate) fn from_presets(
        config: &Config,
        preset: &PresetParams,
        screen: Option<&PresetParams>,
        seq_header_id: u8,
    ) -> Result<Self> {
        let params = Self::stream_params(config, preset, seq_header_id)?;
        let (sequence, references) = sequence_state(&params)?;
        let xlayer = ExtendedLayerId::from_bits(config.extended_layer);
        let lcr_mode = preset
            .layer_records
            .max(u8::from(config.embedded_layers > 1));
        let pre_seq_obus = if config.atlas || lcr_mode > 0 {
            crate::content::pre_sequence_obus(config.atlas, lcr_mode, &sequence, xlayer)?
        } else {
            Vec::new()
        };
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
            frame_metadata: (config.frame_metadata.clone(), config.frame_rate),
            presentation: crate::content::PresentationClock::default(),
            multi_frame_header: config.multi_frame_header,
            sequence,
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
            slot_hash: Default::default(),
            slot0_source: None,
            cancel: crate::cancel::CancelToken::default(),
            progress: crate::progress::Progress::default(),
            trace: None,
        })
    }
}

impl FrameCoder for IntraFrameCoder {
    /// The DAG has the frames in reverse order, so that with few threads the
    /// frames that others wait for start first.
    fn encode_wave(&self, wave: &[(&SourceFrame, GopFrame, u16)]) -> Result<Vec<CodedFrame>> {
        let refreshes = |index: usize| wave[index].1.refresh_frame_flags != 0;
        let parents: Vec<Option<usize>> = (0..wave.len())
            .scan(None, |last, index| {
                let parent = *last;
                if refreshes(index) {
                    *last = Some(index);
                }
                Some(parent)
            })
            .collect();
        let coded: Vec<OnceLock<CodedFrame>> = wave.iter().map(|_| OnceLock::new()).collect();
        let missing = || Error::Unsupported {
            what: "a frame coded before its references",
        };
        let code = |index: usize| -> Result<()> {
            let (source, plan, qp) = &wave[index];
            let state = match parents[index] {
                None => &self.state,
                Some(parent) => {
                    let next = coded[parent].get().and_then(|frame| frame.next.as_ref());
                    &next.ok_or_else(missing)?.0
                }
            };
            let quant = self.superblock_quant(plan, source, *qp);
            let mut frame = self.code_frame(state, source, plan, *qp, &quant)?;
            if plan.show_frame || plan.implicit_output {
                let hash = self.frame_hash_obu(&frame.recon, (plan.mlayer, plan.tlayer))?;
                frame.temporal_unit.extend(hash);
            }
            if parents[index + 1..].contains(&Some(index)) {
                frame.next = Some(state.after(&mut frame)?);
            }
            let _ = coded[index].set(frame);
            Ok(())
        };
        if let Some(pool) = &self.pool {
            let index = |node: usize| wave.len() - 1 - node;
            let waits: Vec<usize> = (0..wave.len())
                .map(|node| usize::from(parents[index(node)].is_some()))
                .collect();
            let parents = &parents;
            pool.run_dag(
                &waits,
                |node| (0..node).filter(move |&next| parents[index(next)] == Some(index(node))),
                |node| WorkerPool::urgent(refreshes(index(node)), || code(index(node))),
                || Ok(()),
                missing,
            )?;
        } else {
            (0..wave.len()).try_for_each(code)?;
        }
        coded
            .into_iter()
            .map(|frame| frame.into_inner().ok_or_else(missing))
            .collect()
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
                .state
                .references
                .update_tip_output(&core)
                .map_err(coding("TIP output update"));
        }
        if let Some(inactive) = frame.bru_inactive.take() {
            let hash = self.frame_hash_obu(&frame.recon, inactive.2)?;
            return bru::commit_bru_inactive(self, inactive, &hash);
        }
        let (core, layers) = match frame.next.take() {
            Some((state, stored)) => {
                self.state = state;
                stored
            }
            None => self.state.store(frame)?,
        };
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
        for (slot, slot_hash) in self.slot_hash.iter_mut().enumerate() {
            if refreshed >> slot & 1 == 1 {
                slot_hash.clone_from(&hash);
            }
        }
        if frame.frame_type == FrameType::Key {
            self.key_frames = self.key_frames.wrapping_add(1);
            self.presentation.key(frame.display_index);
            self.grain.commit_key(frame.film_grain_model);
        }
        Ok(())
    }

    fn start_wave(&mut self, first: &GopFrame) -> Result<()> {
        if !first.leading {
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
        unit.extend(self.slot_hash.get(slot as usize).into_iter().flatten());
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
            .state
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
    let sequence = sequence_view(&params)?;
    let xlayer = ExtendedLayerId::from_bits(config.extended_layer);
    let lcr_mode = preset
        .layer_records
        .max(u8::from(config.embedded_layers > 1));
    if config.atlas || lcr_mode > 0 {
        crate::content::pre_sequence_obus(config.atlas, lcr_mode, &sequence, xlayer)?;
    }
    frame_tiles(config, preset, (&params, &sequence))?;
    crate::content::content_obus(config, xlayer, 0)?;
    Ok(())
}

pub(crate) fn sequence_view(params: &EncoderStreamParams) -> Result<SequenceHeader> {
    let sequence = build_encoder_sequence_header(params).map_err(coding("sequence header"))?;
    if !sequence.is_core_ready() {
        return Err(Error::Unsupported {
            what: "an incomplete sequence header",
        });
    }
    Ok(sequence)
}

/// The sequence header of the stream and empty references.
fn sequence_state(params: &EncoderStreamParams) -> Result<(SequenceHeader, EncoderReferences)> {
    let sequence = sequence_view(params)?;
    let references = EncoderReferences::new(&sequence).map_err(coding("reference buffer"))?;
    Ok((sequence, references))
}

impl IntraFrameCoder {
    pub(crate) fn set_sequence_start(&mut self, next_frame: u64, display_index: u64) {
        self.decoded_frames = next_frame;
        self.random_access = next_frame;
        self.presentation = crate::content::PresentationClock::at(display_index);
    }

    /// Rebuilds the sequence with `tools`; call it before the first frame.
    #[cold]
    #[inline(never)]
    fn set_tools(&mut self, tools: EncoderToolFlags) -> Result<()> {
        if tools != self.params.tools {
            self.params.tools = tools;
            let (sequence, references) = sequence_state(&self.params)?;
            (self.sequence, self.state) = (sequence, CodedState::new(references));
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
    fn superblock_quant(&self, plan: &GopFrame, src: &SourceFrame, qindex: u16) -> Vec<(i16, i16)> {
        let resized =
            crate::resize::frame_size_override(src, (self.params.width, self.params.height))
                .is_some();
        let costs = (!resized)
            .then(|| self.importance.frames.get(&plan.display_index))
            .flatten();
        if costs.is_none() && self.preset.ssim_aq == 0 {
            return Vec::new();
        }
        let grid = self.superblock_grid(plan, src);
        let imp = (self.importance.strength, self.importance.centred);
        let mut quant = costs.map_or_else(
            || vec![(0, 0); grid.0 * grid.1],
            |costs| tpl::superblock_quant(costs, self.importance.grid, grid, imp),
        );
        if self.preset.ssim_aq > 0 {
            let size = src.plane_sizes()[0];
            let boost = tpl::variance_boost_lambda_log2(
                &src.planes()[0],
                (size.width(), size.height()),
                self.bit_depth,
                grid,
                self.preset.ssim_aq,
                qindex,
            );
            for (sb_quant, lambda_log2) in quant.iter_mut().zip(boost) {
                *sb_quant = tpl::quant_of(i32::from(sb_quant.1) + lambda_log2);
            }
        }
        if tpl::snap_delta_q_grid(&mut quant, self.preset.delta_q_res) {
            quant
        } else {
            Vec::new()
        }
    }

    /// The `(columns, rows, luma side)` of the superblocks of `plan` at `source`'s size.
    pub(crate) fn superblock_grid(
        &self,
        plan: &GopFrame,
        source: &SourceFrame,
    ) -> (usize, usize, usize) {
        let sb = match self
            .sequence
            .frame_sb_size(plan.frame_type == FrameType::Key)
        {
            SuperblockSize::Block64x64 => 64,
            SuperblockSize::Block128x128 => 128,
            SuperblockSize::Block256x256 => 256,
        };
        let size = source.plane_sizes()[0];
        (size.width().div_ceil(sb), size.height().div_ceil(sb), sb)
    }

    #[cfg(test)]
    fn tip_weight(&self, source: &SourceFrame, core: &FrameHeaderCore) -> Result<u8> {
        crate::tip_frame::tip_weight((self, &self.state), source, core)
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
        state: &CodedState,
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
                &self.global_models,
                max_size,
            );
        }
        tools.2.6 &= self.warp_gate.allows(plan.layer);
        tools.0.delta_q_res = (!sb_quant.is_empty()).then_some(self.preset.delta_q_res);
        let segments = if self.preset.segmentation > 0 {
            crate::segmentation::configure_frame(
                &self.preset,
                &self.sequence,
                &state.references,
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
                    tip.weight = crate::tip_frame::tip_weight((self, state), source, &probe)?;
                }
                if self.preset.tip_hole_fill_choose {
                    tip.hole_fill = crate::tip_frame::choose_tip_hole_fill(
                        (self, state),
                        source,
                        plan,
                        qindex,
                        &tools,
                        &probe,
                        tip.weight,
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
                    (self.chroma, self.bit_depth, qindex),
                    (&self.preset, context, &self.cancel),
                )?;
            }
        }
        let (bru_params, bru_modes) = if self.params.tools.bru {
            match bru::prepare_bru_frame(
                (self, state),
                source,
                plan,
                qindex,
                &mut tools,
                &key_obus,
            )? {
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
        let mut writers = (0..tile_count(&core))
            .map(|tile| {
                KeyFrameTileWriter::with_start(
                    &self.sequence,
                    &core,
                    &state.references,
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
        let lambda = lambda.with_scale_pct(u16::from(self.preset.lambda_pct));
        let open_loop = match &core.inter {
            Some(inter) if tools.0.frame_size.is_none() && !self.open_loop.is_empty() => {
                crate::resize::collect_unscaled_open_loop(
                    plan,
                    inter,
                    state.references.header_view(),
                    &self.open_loop,
                    max_size,
                )
            }
            _ => Vec::new(),
        };
        let motion = MotionSearch::new_cached(
            first.syntax(),
            &padded,
            (&self.preset, context),
            lambda,
            open_loop,
            Some(&state.references),
        )
        .map_err(coding("motion search"))?;
        let fast_md_level = self.preset.fast_md.at(context);
        let inter_ibc = core
            .inter
            .as_ref()
            .is_some_and(|i| i.allow_intrabc == Some(true));
        let want_bv = core.allow_intrabc == Some(true)
            || (inter_ibc
                && (fast_md_level < 2 || (context.frame != FrameKind::Leaf && qindex < 160)));
        let bv_search = want_bv.then(|| {
            let (l, s, w, h) = padded.luma();
            BvSearch::new(l, s, (w, h))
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
        let single_pass = fast_md_level >= 2
            && self.preset.fast_partition.at(context) >= 3
            && bru_modes.is_none();
        let may_replay =
            crate::loop_filter::may_need_tile_replay(&self.sequence, &self.preset, context, qindex);
        let mut ref_facts = None;
        let frame_row_refs = (fast_md_level > 0)
            .then(|| state.references.hold_row_references(&core, &mut ref_facts))
            .flatten();
        let frame_row_refs = frame_row_refs.as_ref();
        let open_loop_slice = motion.map_or(&[][..], MotionSearch::open_loop);
        let fast_inputs = crate::fast_md::FastMdInputs {
            preset,
            context,
            motion,
            open_loop: open_loop_slice,
            reference_intra: reference_intra.as_deref(),
            row_refs: frame_row_refs,
            level: fast_md_level,
        };
        let wavefront = self.preset.wavefront
            && !single_pass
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
            let (lambda, target, block_qindex) = crate::fast_md::resolve_superblock_quant(
                writer.syntax_mut(),
                coder,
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
            let tree = writer
                .search_superblock(|syntax, root| {
                    if fast_md_level > 0 {
                        crate::fast_md::search_superblock(syntax, coder, lambda, &fast_inputs, root)
                    } else {
                        two_pass_partition(
                            syntax,
                            coder,
                            (preset, lambda),
                            (motion, open_loop_slice),
                            (root, reference_intra.as_deref()),
                        )
                    }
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
            coder.fast_zero_cache.configure(
                fast_md_level >= 2,
                context.frame == crate::preset::FrameKind::Leaf,
            );
            coder
        };
        let writers = writers.into_iter().enumerate().collect();
        let tiles = map_tiles(self.pool.as_ref(), writers, |(tile, mut writer)| {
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
            if wavefront && writer.superblock_grid().0 > 1 {
                let row_writer = || {
                    KeyFrameTileWriter::with_start(
                        &self.sequence,
                        &core,
                        &state.references,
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
            let mut decisions = if may_replay {
                FrameDecisions::default()
            } else {
                FrameDecisions::without_replay()
            };
            while writer.next_superblock_root().is_some() {
                let decided = search(&mut writer, &mut coder)?;
                decisions
                    .write_superblock_with_refs(&mut writer, decided, &mut coder, frame_row_refs)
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
            (source, &state.references, self.pool.as_ref()),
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
            &self.sequence,
            &state.references,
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
            next: None,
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
                        state,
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
    fn tip_output_frame(
        &self,
        state: &CodedState,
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
        let lambda = lambda.with_scale_pct(u16::from(self.preset.lambda_pct));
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
                &self.sequence,
                &state.references,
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
            let (core, frame) = state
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
                        next: None,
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
                next: None,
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
        Some(pool) => pool.try_map(items, f),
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
    pub(crate) qindex: u32,
    /// The frame is coded lossless (`base_q_idx = 0`, § 5.18.6.1).
    lossless: bool,
    pub(crate) bit_depth: BitDepth,
    preset: &'a PresetParams,
    pub(crate) lambda: Lambda,
    /// A deadzone candidate trial, used when `full_trials` is 0 or to rank
    /// (MDS1): quantize with the deadzone and code `DCT_DCT`.
    pub(crate) candidate: bool,
    /// A mode trial of the search: a block that hides the other parity moves
    /// its scan index 0 level instead of pricing every move.
    pub(crate) trial: bool,
    /// Price TCQ blocks as plain levels ([`IntraTileSyntax::set_scalar_trial`]).
    pub(crate) scalar: bool,
    pub(crate) fast_zero_cache: crate::fast_md::FastZeroCache,
    /// Residual, coefficient, and dequantized buffers reused across blocks.
    pub(crate) scratch: [Vec<i32>; 3],
    /// Reused level buffer so zero-EOB blocks allocate nothing.
    levels_buf: Vec<i32>,
    /// The U and V coefficients of a CCTX trial.
    pub(crate) pair: [Vec<i32>; 2],
    /// The row costs and the trellis buffers reused across blocks.
    rates: (RowCaches, TcqScratch),
    /// The memo of the current superblock, in a coder that searches trees.
    pub(crate) types: Option<tx_choice::TypeMemo>,
    /// The reconstruction buffers of the transform-type and CCTX costs.
    pub(crate) recon: tx_choice::ReconScratch,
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
    pub(crate) fn set_quantizer(&mut self, qindex: u32, lambda: Lambda) {
        self.qindex = qindex;
        self.lambda = lambda;
        self.fast_zero_cache.set_lambda(
            lambda,
            self.preset.chroma_lambda_pct,
            self.source.subsampling(),
        );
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
            fast_zero_cache: crate::fast_md::FastZeroCache::for_frame(
                preset,
                lambda,
                source.subsampling(),
            ),
            scratch: [vec![0; 2048], vec![0; 2048], vec![0; 2048]],
            levels_buf: vec![0; 2048],
            pair: Default::default(),
            rates: Default::default(),
            types: None,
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
    fn prefers_dct_only(&self) -> bool {
        self.fast_zero_cache
            .prefers_dct_only(self.lossless, self.preset)
    }

    fn take_last_eob(&mut self) -> Option<usize> {
        self.fast_zero_cache.take_last_eob()
    }

    fn palette_map(
        &mut self,
        leaf: &LeafBlock,
        palette: &Palette,
    ) -> core::result::Result<&[u8], TileWriterError> {
        self.palette.map(self.source, leaf, palette)
    }

    fn code_luma_into(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        prediction: &[u16],
        tx_types: &[TxType],
        out: &mut Vec<i32>,
    ) -> core::result::Result<(TxType, Ist, u8), TileWriterError> {
        let plan =
            tx_choice::plan_luma_types(self.preset, tx_types, syntax.leaf_is_inter(), self.trial);
        if let Some(tx) = plan.direct(self.candidate, tx) {
            return self.code_into(syntax, &tx, prediction, out);
        }
        let d = self.code_luma(syntax, tx, prediction, tx_types)?;
        *out = d.levels;
        Ok((d.tx_type, d.ist, d.cctx))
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
        let plan =
            tx_choice::plan_luma_types(self.preset, tx_types, syntax.leaf_is_inter(), self.trial);
        if let Some(tx) = plan.direct(self.candidate, tx) {
            return self.code(syntax, &tx, prediction);
        }
        let key = self.type_key(syntax, (tx, prediction), &plan);
        if let Some(known) = self.code_known_type(syntax, (tx, prediction), (key, &plan))? {
            return Ok(known);
        }
        let scalar = self.scalar;
        self.scalar |= plan.scalar_types;
        let mut dct_cached: Option<(TransformDecision, Option<usize>)> = None;
        if plan.can_eob_skip() {
            let dct_tx = TransformBlock {
                tx_type: TxType::DctDct,
                ..*tx
            };
            #[cfg(test)]
            tx_choice::record_tx_evals(1);
            let decision = self.code(syntax, &dct_tx, prediction)?;
            let dct_eob = self.fast_zero_cache.take_last_eob();
            if tx_choice::tx_eob_skip_accepts(plan.eob_skip, eob(&dct_tx, &decision.levels)?) {
                #[cfg(test)]
                tx_choice::record_eob_skip();
                self.scalar = scalar;
                if plan.scalar_types {
                    return self.code(syntax, &dct_tx, prediction);
                }
                self.fast_zero_cache.set_last_eob(dct_eob);
                return Ok(decision);
            }
            dct_cached = Some((decision, dct_eob));
        }
        let mut best: Option<(u128, TransformDecision, Option<usize>)> = None;
        let ranked;
        let order = if plan.keep < plan.offered.len() {
            ranked = self.model_order(syntax, tx, prediction, plan.offered, plan.keep)?;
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
                && let Some(cached) = dct_cached.take()
            {
                cached
            } else {
                #[cfg(test)]
                tx_choice::record_tx_evals(1);
                let d = self.code(syntax, &tx, prediction)?;
                (d, self.fast_zero_cache.take_last_eob())
            };
            let ist = plan.ist_sets > 0
                && eob(&tx, &decision.levels)? > 1
                && syntax.ist_coded(&tx, plan.ist_probe)?;
            if plan.offered.len() == 1 && !ist {
                self.scalar = scalar;
                if plan.scalar_types {
                    return self.code(syntax, &tx, prediction);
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
                let cost = coder.luma_cost(syntax, &coded, prediction, &decision.levels)?;
                #[cfg(test)]
                exact.extend(cost.map(|cost| (tx_type, cost)));
                if let Some(cost) = cost
                    && best
                        .as_ref()
                        .is_none_or(|(best_cost, ..)| cost < *best_cost)
                {
                    best = Some((cost, decision, cand_eob));
                }
                Ok::<_, TileWriterError>(())
            };
            consider(self, syntax, decision, cand_eob)?;
            if ist && plan.ist_rd {
                for &ist in &*tx_choice::ist_kernels(syntax, &tx, plan.ist_sets)? {
                    let d = self.code(syntax, &TransformBlock { ist, ..tx }, prediction)?;
                    let cand_eob = self.fast_zero_cache.take_last_eob();
                    consider(self, syntax, d, cand_eob)?;
                }
            } else if ist {
                let ist = self.ist_choice(syntax, &tx, prediction, plan.ist_sets)?;
                if ist != Ist::OFF {
                    let d = self.code(syntax, &TransformBlock { ist, ..tx }, prediction)?;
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
        self.remember_type(key, &chosen);
        #[cfg(test)]
        if !self.trial && plan.ist_rd && decision.ist != Ist::OFF {
            let plain = TransformBlock {
                tx_type: decision.tx_type,
                ..*tx
            };
            if self.ist_choice(syntax, &plain, prediction, plan.ist_sets)? != decision.ist {
                IST_RD_OTHER.set(IST_RD_OTHER.get() + 1);
            }
        }
        #[cfg(test)]
        if plan.keep == plan.offered.len() && plan.offered.len() > 1 {
            let ranked = self.model_ranking(syntax, tx, prediction, plan.offered)?;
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
            if let (Some(all), Some(two)) = (best_of(plan.offered.len()), best_of(2)) {
                MODEL_RANKS.with_borrow_mut(|ranks| {
                    ranks.push((rank.unwrap_or(plan.offered.len()), all, two));
                });
            }
        }
        if plan.scalar_types {
            return self.code(syntax, &chosen, prediction);
        }
        self.fast_zero_cache.set_last_eob(winner_eob);
        Ok(decision)
    }

    fn code(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        prediction: &[u16],
    ) -> core::result::Result<TransformDecision, TileWriterError> {
        TransformDecision::from_into(|levels| self.code_into(syntax, tx, prediction, levels))
    }

    fn code_workspace_into(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        out: &mut Vec<i32>,
    ) -> Option<core::result::Result<(TxType, Ist, u8), TileWriterError>> {
        syntax.workspace_strided(tx)?;
        Some(self.code_with_pred(syntax, tx, None, out))
    }

    fn code_into(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        prediction: &[u16],
        out: &mut Vec<i32>,
    ) -> core::result::Result<(TxType, Ist, u8), TileWriterError> {
        self.code_with_pred(syntax, tx, Some(prediction), out)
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
        u_coeffs.truncate(u_forward.coeff_width() * u_forward.coeff_height());
        v_coeffs.truncate(v_forward.coeff_width() * v_forward.coeff_height());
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
            let (mut u_levels, mut v_levels) = (Vec::new(), Vec::new());
            self.levels_into(
                syntax,
                &coded,
                (&u_params, &u_forward),
                u_coeffs,
                dequant,
                &mut u_levels,
            )?;
            self.levels_into(
                syntax,
                v,
                (&v_params, &v_forward),
                v_coeffs,
                dequant,
                &mut v_levels,
            )?;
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

    /// Writes the levels of the forward coefficients `coeffs` of `tx` into `out`.
    fn levels_into(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        blocks: (&DequantBlockParams, &ForwardTransform2d),
        coeffs: &[i32],
        dequant: &mut Vec<i32>,
        out: &mut Vec<i32>,
    ) -> core::result::Result<(), TileWriterError> {
        if !self.lossless {
            return self.quantize_into(syntax, tx, blocks, coeffs, dequant, out);
        }
        dequant.clear();
        dequant.extend(coeffs.iter().map(|&c| c * 8));
        out.clear();
        out.extend_from_slice(coeffs);
        Ok(())
    }

    /// Writes the quantized levels of `coeffs` into `out`.
    fn quantize_into(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        (params, forward): (&DequantBlockParams, &ForwardTransform2d),
        coeffs: &[i32],
        dequant: &mut Vec<i32>,
        out: &mut Vec<i32>,
    ) -> core::result::Result<(), TileWriterError> {
        let len = coeffs.len();
        if dequant.len() < len {
            dequant.resize(len, 0);
        }
        let dequant = &mut dequant[..len];
        let use_tcq = syntax.uses_tcq(tx);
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
        let rounding_q8 = self
            .fast_zero_cache
            .rounding_q8(syntax.leaf_is_inter(), self.qindex);
        let mut levels = core::mem::take(&mut self.levels_buf);
        if levels.len() < len {
            levels.resize(len, 0);
        }
        let levels_slice = &mut levels[..len];
        if parity.is_none() && !use_tcq && !use_rdoq {
            let quantizer = block.quantizer(rounding_q8).map_err(kernel)?;
            let nz = kernels()
                .quantize_levels(&quantizer, coeffs, levels_slice)
                .map_err(kernel)?;
            out.clear();
            if nz > 0 {
                core::mem::swap(out, &mut levels);
                out.truncate(len);
            }
            self.levels_buf = levels;
            return Ok(());
        }
        let mut fast_zero = false;
        let lambda_q8 = self.coeff_lambda_q8(tx)?;
        let (rows, trellis) = &mut self.rates;
        if use_tcq {
            let mut rates = CdfCoeffRates::new(syntax, tx, rows);
            levels_slice.fill(0);
            tcq(
                kernels(),
                &block,
                coeffs,
                (&mut rates, trellis),
                lambda_q8 * TCQ_LAMBDA_PERCENT / 100,
                levels_slice,
            )
            .map_err(kernel)?;
        } else if use_rdoq {
            let mut rates = CdfCoeffRates::new(syntax, tx, rows);
            levels_slice.fill(0);
            rdoq(
                kernels(),
                &block,
                coeffs,
                &mut rates,
                lambda_q8,
                levels_slice,
                dequant,
            )
            .map_err(kernel)?;
        } else {
            let quantizer = block.quantizer(rounding_q8).map_err(kernel)?;
            fast_zero = kernels()
                .quantize(&quantizer, coeffs, levels_slice, dequant)
                .map_err(kernel)?
                == 0;
        }
        if parity.is_some() {
            let mut rate_owner =
                (!self.candidate && !self.trial).then(|| CdfCoeffRates::new(syntax, tx, rows));
            hide(
                parity,
                (&block, coeffs, lambda_q8),
                rate_owner.as_mut(),
                (levels_slice, dequant),
            )?;
            fast_zero = false;
        }
        out.clear();
        if !fast_zero
            && ((!use_tcq && !use_rdoq && parity.is_none()) || levels_slice.iter().any(|&v| v != 0))
        {
            out.extend_from_slice(levels_slice);
        }
        self.levels_buf = levels;
        Ok(())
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
            self.source.subsampling(),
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

    fn code_with_pred(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        prediction: Option<&[u16]>,
        out: &mut Vec<i32>,
    ) -> core::result::Result<(TxType, Ist, u8), TileWriterError> {
        self.fast_zero_cache.clear_last_eob();
        if self.fast_zero_cache.skip_tx_block(
            syntax,
            self.source,
            prediction,
            tx,
            (self.qindex, self.bit_depth),
        )? {
            out.clear();
            return Ok((tx.tx_type, tx.ist, 0));
        }
        let fallback_stride = if prediction.is_some() {
            1usize << tx_log2(tx.tx_size)?.0
        } else {
            0
        };
        let mut scratch = core::mem::take(&mut self.scratch);
        let [residual, coeffs, dequant] = &mut scratch;
        syntax.set_scalar_trial(self.candidate || self.trial || self.scalar);
        let tcq_on = syntax.uses_tcq(tx);
        let fwd = match prediction {
            Some(p) => Some((p, fallback_stride)),
            None => syntax.workspace_strided(tx),
        }
        .ok_or(TileWriterError::Shape("clipped workspace"))
        .and_then(|pred| {
            let size = self.source_residual_strided(tx, pred, residual)?;
            self.forward_residual(tx, syntax, tcq_on, size, residual, (coeffs, Some(dequant)))
        });
        let res = fwd.and_then(|(params, forward)| {
            let len = forward.coeff_width() * forward.coeff_height();
            if let Some(secondary) = syntax.secondary_transform(tx)? {
                kernels()
                    .forward_ist(&secondary_transform_layout(&secondary)?, &mut coeffs[..len])
                    .map_err(kernel)?;
            }
            self.levels_into(
                syntax,
                tx,
                (&params, &forward),
                &coeffs[..len],
                dequant,
                out,
            )?;
            self.fast_zero_cache.drop_sparse_inter(
                syntax,
                tx,
                &coeffs[..len],
                out,
                (
                    self.lossless,
                    tcq_on,
                    params.dc_quant,
                    params.ac_quant,
                    params.dq_denom,
                ),
            );
            Ok(())
        });
        self.scratch = scratch;
        res?;
        Ok((tx.tx_type, tx.ist, 0))
    }

    pub(crate) fn forward(
        &self,
        tx: &TransformBlock,
        syntax: &IntraTileSyntax,
        use_tcq: bool,
        prediction: &[u16],
        residual: &mut Vec<i32>,
        coeffs: &mut Vec<i32>,
    ) -> core::result::Result<(DequantBlockParams, ForwardTransform2d), TileWriterError> {
        let size = self.source_residual(tx, prediction, residual)?;
        self.forward_residual(tx, syntax, use_tcq, size, residual, (coeffs, None))
    }

    pub(crate) fn forward_residual(
        &self,
        tx: &TransformBlock,
        syntax: &IntraTileSyntax,
        use_tcq: bool,
        (log2_w, log2_h): (u32, u32),
        residual: &[i32],
        (coeffs, dct_scratch): (&mut Vec<i32>, Option<&mut Vec<i32>>),
    ) -> core::result::Result<(DequantBlockParams, ForwardTransform2d), TileWriterError> {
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
                    block,
                    syntax.dpcm(tx),
                ));
            }
            return Ok((params, forward));
        }
        if self.fast_zero_cache.is_enabled() && forward.is_dct_dct() {
            forward
                .forward_fast_dct_in(res_in, coeffs_out, dct_scratch)
                .map_err(kernel)?;
        } else {
            kernels()
                .forward_transform_2d(&forward, res_in, coeffs_out)
                .map_err(kernel)?;
        }
        Ok((params, forward))
    }
}

pub(crate) fn hide<R: CoeffRates>(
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

type RotatedPair = (Vec<i32>, Vec<i32>, u8);

fn plane_id(plane: usize) -> core::result::Result<PlaneId, TileWriterError> {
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
