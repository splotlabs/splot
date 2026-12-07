// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! State-aware AV2 frame-header parsing (§ 5.18.2 `frame_header_info()`, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18-2`).

use crate::bitio::BitReader;
use crate::error::{Error, Result};
use crate::headers::frame::config::{
    IntrabcParams, parse_intrabc_params_with_reader, parse_screen_content_params_with_reader,
};
use crate::headers::frame::filtering::{
    CdefParams, DeblockingFilterParams, GdfGeometry, GdfParams, parse_cdef_params_with_reader,
    parse_deblocking_filter_params_with_reader, parse_gdf_params_with_reader,
};
use crate::headers::frame::quant::{
    DeltaQParams, LosslessInfo, QuantizationParams, SetupQmParams,
    parse_delta_q_params_with_reader, parse_lossless_info_with_reader,
    parse_quantization_params_with_reader, parse_setup_qm_params_with_reader,
};
use crate::headers::frame::restoration::{
    CcsoParams, LrGeometry, LrParams, parse_ccso_params_with_reader, parse_lr_params_with_reader,
};
use crate::headers::frame::segmentation::{
    SegmentationParams, parse_segmentation_params_with_reader,
};
use crate::headers::frame::size::{FrameSize, ceil_log2, parse_frame_size_with_reader};
use crate::headers::frame::tail::{
    FilmGrainConfig, FrameHeaderTail, FrameTailInput, parse_film_grain_config_with_reader,
    parse_intra_tail_with_reader as parse_intra_tail_grammar,
};
use crate::headers::frame::tiling::{TileInfo, parse_tile_info_with_reader};
use crate::headers::sequence::{SequenceHeader, SequenceHeaderId};
use crate::hls::{MfhId, MultiFrameHeaderRecord};
use crate::syntax::{SyntaxObserver, SyntaxReader};
use crate::types::{EmbeddedLayerId, ObuType, TemporalLayerId};

use super::global_motion::{
    DEFAULT_WARP_PARAMS, REFS_PER_FRAME, SavedGlobalMotionOrderHints, SavedGlobalMotionParams,
};
#[cfg(test)]
use super::parse_frame_header_prefix;
use super::ref_state::ReferenceHeaderState;
use super::{FrameHeaderPrefix, RESTRICTED_ORDER_HINT, parse_frame_header_prefix_with_reader};

mod show_existing;
mod status;

pub use status::{FrameHeaderParseStatus, FrameType, SefTrailingBits};

use show_existing::parse_show_existing_frame;

fn all_frames_mask(num_ref_frames: u32) -> u32 {
    if num_ref_frames >= u32::BITS {
        u32::MAX
    } else {
        (1u32 << num_ref_frames).wrapping_sub(1)
    }
}

/// Explicit inputs for [`parse_frame_header_core`] (AV2 v1.0.0 § 5.18.2).
#[derive(Debug, Clone, Copy)]
pub struct FrameHeaderParseInput<'a> {
    /// The OBU type carrying this frame header.
    pub obu_type: ObuType,
    /// `obu_mlayer_id` from the OBU header carrying this frame header.
    pub obu_mlayer_id: EmbeddedLayerId,
    /// `obu_tlayer_id` from the OBU header carrying this frame header.
    pub obu_tlayer_id: TemporalLayerId,
    /// `FirstPictureInTU` decoder state, used to derive `startCVS`.
    pub first_picture_in_tu: bool,
    /// Active sequence header (`load_sequence_header()`), or `None` when unavailable.
    pub active_sequence: Option<&'a SequenceHeader>,
    /// Multi-frame header resolving `cur_mfh_id > 0`, when available.
    pub mfh_record: Option<&'a MultiFrameHeaderRecord>,
    /// Modeled § 7.23 reference-frame buffer state, or `None` when unmodeled.
    pub reference_state: Option<&'a ReferenceHeaderState>,
}

/// A state-aware core parse of `frame_header_info()` (AV2 v1.0.0 § 5.18.2).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct FrameHeaderCore {
    /// The OBU type carrying this frame header.
    pub obu_type: ObuType,
    /// Where the parse stopped.
    pub status: FrameHeaderParseStatus,
    /// `isFirst`: always `true` (the core path is the first-header path).
    pub is_first: bool,
    /// `keyFrame` derived from `obu_type`.
    pub is_key_frame: bool,
    /// `IsRegular` derived from `obu_type`.
    pub is_regular: bool,
    /// `IsBridge` derived from `obu_type`.
    pub is_bridge: bool,
    /// `startCVS`.
    pub starts_cvs: bool,
    /// `cur_mfh_id` (inferred `0` for bridge frames).
    pub cur_mfh_id: MfhId,
    /// `seq_header_id_in_frame_header` raw value, present when `cur_mfh_id == 0`.
    pub seq_header_id_in_frame_header: Option<u32>,
    /// The directly referenced sequence header id when in range and `cur_mfh_id == 0`.
    pub referenced_sequence_header_id: Option<SequenceHeaderId>,
    /// `ShowExistingFrame`, when the single-picture/SEF branch was evaluated.
    pub show_existing_frame: Option<bool>,
    /// `FrameType`, when derived.
    pub frame_type: Option<FrameType>,
    /// `FrameIsIntra`, when derived.
    pub frame_is_intra: Option<bool>,
    /// `immediate_output_frame`, when reached.
    pub immediate_output_frame: Option<bool>,
    /// `implicit_output_frame`, when reached.
    pub implicit_output_frame: Option<bool>,
    /// `disable_cdf_update`, when reached on the intra or non-intra control path.
    pub disable_cdf_update: Option<bool>,
    /// `OrderHintLsbs` (`order_hint` / `sef_order_hint`), when read.
    pub order_hint_lsb: Option<u32>,
    /// `OrderHint`, derived from [`Self::order_hint_lsb`] and the § 7.23 reference state.
    pub order_hint: Option<u32>,
    /// `refresh_frame_flags`, when derived or read.
    pub refresh_frame_flags: Option<u32>,
    /// `FrameWidth`/`FrameHeight` from `frame_size()`, when exactly known.
    pub frame_size: Option<FrameSize>,
    /// `frame_size_override_flag` (AV2 § 5.18.4 / § 5.18.2), when the intra tail read or inferred it.
    pub frame_size_override_flag: Option<bool>,
    /// `bridge_frame_ref_idx`, when read (bridge frames).
    pub bridge_frame_ref_idx: Option<u32>,
    /// `frame_to_show_map_idx`, when read (show-existing-frame).
    pub frame_to_show_map_idx: Option<u32>,
    /// `derive_sef_order_hint`, when read on the show-existing-frame path.
    pub derive_sef_order_hint: Option<bool>,
    /// `allow_screen_content_tools`, when `screen_content_params()` was reached.
    pub allow_screen_content_tools: Option<bool>,
    /// `force_integer_mv` from `screen_content_params()` (§ 5.18.3.3), when reached.
    pub force_integer_mv: Option<bool>,
    /// `allow_intrabc`, when `intrabc_params()` was reached.
    pub allow_intrabc: Option<bool>,
    /// Full `intrabc_params()` (§ 5.18.3.4) record, when reached.
    pub intrabc: Option<IntrabcParams>,
    /// `true` if any `ref_long_term_id[i]` equals the reserved all-ones value (AV2 § 6.17.2).
    pub forbidden_ref_long_term_id: bool,
    /// `restricted_prediction_switch` (AV2 § 5.18.2), present on SWITCH and RAS frames.
    pub restricted_prediction_switch: Option<bool>,
    /// `LongTermId` for this frame (AV2 § 5.18.2).
    pub long_term_id: Option<i32>,
    /// `ref_long_term_id[0..num_key_ref_frames]` (AV2 § 5.18.2), listed by RAS and OLK frames.
    pub ref_long_term_ids: Vec<u32>,
    /// Parsed `tile_info()` (AV2 § 5.18.7.2), when reached.
    pub tile_info: Option<TileInfo>,
    /// Parsed `quantization_params()` (AV2 § 5.18.6.1), when reached.
    pub quantization_params: Option<QuantizationParams>,
    /// Parsed `segmentation_params()` (AV2 § 5.18.7.1), when reached.
    pub segmentation_params: Option<SegmentationParams>,
    /// Parsed `setup_qm_params()` (AV2 § 5.18.6.2), when reached.
    pub setup_qm_params: Option<SetupQmParams>,
    /// Parsed `delta_q_params()` (AV2 § 5.18.7.8), when reached.
    pub delta_q_params: Option<DeltaQParams>,
    /// § 5.18.2 per-segment lossless/QM derivation and `allow_tcq` / `allow_parity_hiding`, when reached.
    pub lossless_info: Option<LosslessInfo>,
    /// Parsed `deblocking_filter_params()` (AV2 § 5.18.5.2), when reached.
    pub deblocking_filter_params: Option<DeblockingFilterParams>,
    /// Parsed `gdf_params()` (AV2 § 5.18.7.9), when reached.
    pub gdf_params: Option<GdfParams>,
    /// Parsed `cdef_params()` (AV2 § 5.18.7.10), when reached.
    pub cdef_params: Option<CdefParams>,
    /// Parsed `lr_params()` (AV2 § 5.18.7.11), when reached.
    pub lr_params: Option<LrParams>,
    /// Parsed `ccso_params()` (AV2 § 5.18.7.12), when reached.
    pub ccso_params: Option<CcsoParams>,
    /// § 5.18.2 intra tail after `ccso_params()`, when the intra header parsed to completion.
    pub intra_tail: Option<FrameHeaderTail>,
    /// § 5.18.2 inter tail coding-mode arms, when the inter header parsed to completion.
    pub inter_tail: Option<crate::headers::frame::inter_shared_tail::InterTail>,
    /// Bridge / inactive-BRU early-return `film_grain_config()` (§ 5.18.10.1).
    pub bridge_film_grain: Option<FilmGrainConfig>,
    /// Show-existing-frame `film_grain_config()` (§ 5.18.10.1).
    pub sef_film_grain: Option<FilmGrainConfig>,
    /// Show-existing-frame `trailing_bits()` boundary result (AV2 § 5.2.1 / § 5.2.3).
    pub sef_trailing_bits: Option<SefTrailingBits>,
    /// Parsed non-intra control region (AV2 § 5.18.2).
    pub inter: Option<crate::headers::frame::inter::InterControl>,
    /// `true` once the parse passes the § 5.18.2 `reset_qm()` call site with its trigger met.
    pub reached_qm_reset: bool,
    /// Bits consumed by this parse (not necessarily the whole frame header).
    pub consumed_bits: u64,
}

impl FrameHeaderCore {
    /// Returns the derived `OrderHint`; partial-parser callers that omit the required reference state receive `None`, never the coded LSB as a semantic substitute.
    #[must_use]
    pub const fn display_order_hint(&self) -> Option<u32> {
        self.order_hint
    }

    /// Returns the § 7.23 `RefNumTotalRefs`, `SavedOrderHints` and `SavedGmParams` values that this frame stores into each refreshed slot. Unparsed parts take the identity values that `global_motion_params()` (§ 5.18.9.1) sets before its early returns.
    #[must_use]
    pub fn saved_global_motion_state(
        &self,
    ) -> (u32, SavedGlobalMotionOrderHints, SavedGlobalMotionParams) {
        let mut order_hints = [0; REFS_PER_FRAME];
        let mut params = [DEFAULT_WARP_PARAMS; REFS_PER_FRAME];
        let num_total_refs = self.inter.as_ref().map_or(0, |inter| {
            for (target, &hint) in order_hints.iter_mut().zip(&inter.order_hints) {
                *target = hint;
            }
            inter.num_total_refs.unwrap_or(0)
        });
        if let Some(tail) = self.inter_tail.as_ref() {
            for (target, model) in params.iter_mut().zip(tail.global_motion.references) {
                *target = model.gm_params;
            }
        }
        (num_total_refs, order_hints, params)
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct FrameLayerIds {
    pub(super) mlayer: EmbeddedLayerId,
    pub(super) tlayer: TemporalLayerId,
}

impl FrameLayerIds {
    const BASE: Self = Self {
        mlayer: EmbeddedLayerId::BASE,
        tlayer: TemporalLayerId::BASE,
    };
}

/// Derives `OrderHint` per AV2 v1.0.0 § 5.18.2 `get_disp_order_hint()`.
fn get_disp_order_hint(
    obu_type: ObuType,
    frame_type: Option<FrameType>,
    restricted_prediction_switch: Option<bool>,
    order_hint_lsbs: u32,
    seq: &SequenceHeader,
    reference_state: Option<&ReferenceHeaderState>,
    layer_ids: FrameLayerIds,
) -> Option<u32> {
    let order_hint_bits = u32::from(seq.inter.as_ref()?.order_hint_bits);
    let restricted_switch =
        frame_type == Some(FrameType::Switch) && restricted_prediction_switch == Some(true);
    if obu_type == ObuType::ClosedLoopKey || restricted_switch || order_hint_bits == 0 {
        return Some(order_hint_lsbs);
    }
    let state = reference_state.filter(|s| !s.has_unknown_active_slots())?;
    let mut max_disp = 0u32;
    for slot in &state.slots[..state.active_len()] {
        let Some(facts) = slot.facts() else {
            continue;
        };
        if !seq.general.mlayer_dependency_map.depends_on(
            layer_ids.mlayer,
            EmbeddedLayerId::from_bits(facts.mlayer_id),
        ) || !seq.general.tlayer_dependency_map.depends_on(
            layer_ids.mlayer,
            layer_ids.tlayer,
            TemporalLayerId::from_bits(facts.tlayer_id),
        ) {
            continue;
        }
        if (facts.implicit_output_frame || facts.immediate_output_frame)
            && facts.order_hint != RESTRICTED_ORDER_HINT
        {
            max_disp = max_disp.max(facts.order_hint);
        }
    }
    let half_window = 1u32.checked_shl(order_hint_bits - 1)?;
    let threshold = half_window.checked_add(order_hint_lsbs)?;
    if max_disp < threshold {
        return Some(order_hint_lsbs);
    }
    let wraps = (max_disp - threshold) >> order_hint_bits;
    order_hint_lsbs.checked_add((wraps + 1).checked_shl(order_hint_bits)?)
}

const FRAME_HEADER_INFO_FEATURE: &str = "AV2-5.18.2-FRAME-HEADER-INFO";

#[expect(clippy::unnecessary_wraps)]
fn stop_unsupported(core: &mut FrameHeaderCore, feature_id: &'static str) -> Result<()> {
    core.status = FrameHeaderParseStatus::UnsupportedUntilFeature { feature_id };
    Ok(())
}

/// Parses the frame-header core (AV2 v1.0.0 § 5.18.2).
///
/// # Errors
/// Returns [`Error::UnexpectedEof`] or a typed descriptor error if the payload ends or is malformed before a modeled field can be read.
pub fn parse_frame_header_core(
    reader: &mut BitReader<'_>,
    input: &FrameHeaderParseInput<'_>,
) -> Result<FrameHeaderCore> {
    SyntaxReader::with_noop(reader, |sr| parse_frame_header_core_with_reader(sr, input))
}

/// Parses `frame_header_info()` (AV2 v1.0.0 § 5.18.2) while reporting syntax fields and bit spans to `observer`.
///
/// # Errors
/// Returns [`Error::UnexpectedEof`] or a typed descriptor error if the payload ends or is malformed before a modeled field can be read.
pub fn parse_frame_header_core_observed(
    reader: &mut BitReader<'_>,
    input: &FrameHeaderParseInput<'_>,
    observer: &mut dyn SyntaxObserver,
) -> Result<FrameHeaderCore> {
    let mut observer = observer;
    let mut sr = SyntaxReader::new(reader, &mut observer);
    parse_frame_header_core_with_reader(&mut sr, input)
}

pub(crate) fn parse_frame_header_core_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    input: &FrameHeaderParseInput<'_>,
) -> Result<FrameHeaderCore> {
    sr.in_struct("frame_header_info", Some("5.18.2"), |sr| {
        let start_bits = sr.consumed_bits();
        let prefix = parse_frame_header_prefix_with_reader(
            sr,
            input.obu_type,
            Some(input.first_picture_in_tu),
        )?;
        let mut core = init_core_from_prefix(&prefix, input.obu_type, input.first_picture_in_tu);
        if let Some(seq) = input.active_sequence.filter(|seq| seq.is_core_ready()) {
            let mfh = if core.cur_mfh_id.is_zero() {
                None
            } else {
                input.mfh_record
            };
            parse_core_body_with_reader(
                sr,
                &mut core,
                seq,
                mfh,
                input.reference_state,
                FrameLayerIds {
                    mlayer: input.obu_mlayer_id,
                    tlayer: input.obu_tlayer_id,
                },
            )?;
        }
        core.consumed_bits = sr.consumed_bits().saturating_sub(start_bits);
        Ok(core)
    })
}

/// Builds the initial core result from the activation prefix, with all post-prefix fields unset and the conservative [`FrameHeaderParseStatus::ActivationFieldsOnly`] status.
pub fn init_core_from_prefix(
    prefix: &FrameHeaderPrefix,
    obu_type: ObuType,
    first_picture_in_tu: bool,
) -> FrameHeaderCore {
    FrameHeaderCore {
        obu_type,
        status: FrameHeaderParseStatus::ActivationFieldsOnly,
        is_first: prefix.is_first,
        is_key_frame: prefix.is_key_frame,
        is_regular: prefix.is_regular,
        is_bridge: prefix.is_bridge,
        starts_cvs: obu_type == ObuType::ClosedLoopKey && first_picture_in_tu,
        cur_mfh_id: prefix.cur_mfh_id,
        seq_header_id_in_frame_header: prefix.seq_header_id_in_frame_header,
        referenced_sequence_header_id: prefix.referenced_sequence_header_id,
        show_existing_frame: None,
        frame_type: None,
        frame_is_intra: None,
        immediate_output_frame: None,
        implicit_output_frame: None,
        disable_cdf_update: None,
        order_hint_lsb: None,
        order_hint: None,
        refresh_frame_flags: None,
        frame_size: None,
        frame_size_override_flag: None,
        bridge_frame_ref_idx: None,
        frame_to_show_map_idx: None,
        derive_sef_order_hint: None,
        allow_screen_content_tools: None,
        force_integer_mv: None,
        allow_intrabc: None,
        intrabc: None,
        forbidden_ref_long_term_id: false,
        restricted_prediction_switch: None,
        long_term_id: None,
        ref_long_term_ids: Vec::new(),
        tile_info: None,
        quantization_params: None,
        segmentation_params: None,
        setup_qm_params: None,
        delta_q_params: None,
        lossless_info: None,
        deblocking_filter_params: None,
        gdf_params: None,
        cdef_params: None,
        lr_params: None,
        ccso_params: None,
        intra_tail: None,
        inter_tail: None,
        bridge_film_grain: None,
        sef_film_grain: None,
        sef_trailing_bits: None,
        inter: None,
        reached_qm_reset: false,
        consumed_bits: 0,
    }
}

/// Parses `frame_header_info()` beyond the activation prefix (AV2 § 5.18.2).
#[doc(hidden)]
pub fn parse_core_body(
    reader: &mut BitReader<'_>,
    core: &mut FrameHeaderCore,
    seq: &SequenceHeader,
    mfh: Option<&MultiFrameHeaderRecord>,
    reference_state: Option<&ReferenceHeaderState>,
) -> Result<()> {
    SyntaxReader::with_noop(reader, |sr| {
        parse_core_body_with_reader(sr, core, seq, mfh, reference_state, FrameLayerIds::BASE)
    })
}

/// [`parse_core_body`] of a frame whose OBU codes `obu_mlayer_id` and `obu_tlayer_id`.
#[doc(hidden)]
pub fn parse_core_body_in_layers(
    reader: &mut BitReader<'_>,
    core: &mut FrameHeaderCore,
    seq: &SequenceHeader,
    mfh: Option<&MultiFrameHeaderRecord>,
    reference_state: Option<&ReferenceHeaderState>,
    mlayer: EmbeddedLayerId,
    tlayer: TemporalLayerId,
) -> Result<()> {
    SyntaxReader::with_noop(reader, |sr| {
        parse_core_body_with_reader(
            sr,
            core,
            seq,
            mfh,
            reference_state,
            FrameLayerIds { mlayer, tlayer },
        )
    })
}

pub(super) fn parse_core_body_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    core: &mut FrameHeaderCore,
    seq: &SequenceHeader,
    mfh: Option<&MultiFrameHeaderRecord>,
    reference_state: Option<&ReferenceHeaderState>,
    layer_ids: FrameLayerIds,
) -> Result<()> {
    let Some(inter) = seq.inter.as_ref() else {
        return Ok(());
    };
    let num_ref_frames = u32::from(inter.num_ref_frames);
    let long_term_frame_id_bits = u32::from(inter.long_term_frame_id_bits);
    let obu_type = core.obu_type;
    let bridge_frame_ref_idx = if core.is_bridge {
        let idx = sr.read_bits("bridge_frame_ref_idx", ceil_log2(num_ref_frames))?;
        core.bridge_frame_ref_idx = Some(idx);
        if let Some(facts) = usize::try_from(idx)
            .ok()
            .and_then(|index| reference_state.and_then(|s| s.slot_facts_or_default(index)))
        {
            core.order_hint_lsb = Some(facts.order_hint_lsb);
            core.order_hint = Some(facts.order_hint);
        }
        Some(idx)
    } else {
        None
    };
    if seq.general.single_picture_header_flag {
        core.show_existing_frame = Some(false);
        core.frame_type = Some(FrameType::Key);
        core.frame_is_intra = Some(true);
        core.immediate_output_frame = Some(true);
        core.implicit_output_frame = Some(false);
        if let Some(bridge_frame_ref_idx) = bridge_frame_ref_idx {
            return parse_single_picture_bridge_tail(
                sr,
                core,
                seq,
                bridge_frame_ref_idx,
                reference_state,
            );
        }
        return parse_intra_tail(sr, core, seq, mfh, true, reference_state, layer_ids);
    }
    if let Some(bridge_frame_ref_idx) = bridge_frame_ref_idx {
        core.show_existing_frame = Some(false);
        core.frame_type = Some(FrameType::Inter);
        core.frame_is_intra = Some(false);
        core.immediate_output_frame = Some(false);
        core.implicit_output_frame = Some(false);
        return parse_bridge_inter_path(
            sr,
            core,
            seq,
            bridge_frame_ref_idx,
            reference_state,
            layer_ids,
        );
    }
    let show_existing_frame = obu_type.is_sef();
    core.show_existing_frame = Some(show_existing_frame);
    if show_existing_frame {
        return parse_show_existing_frame(sr, core, seq, reference_state, layer_ids);
    }
    let frame_type = if obu_type == ObuType::Switch || obu_type == ObuType::RasFrame {
        core.restricted_prediction_switch = Some(sr.read_flag("restricted_prediction_switch")?);
        FrameType::Switch
    } else if obu_type.is_tip_frame() {
        FrameType::Inter
    } else if obu_type == ObuType::ClosedLoopKey || obu_type == ObuType::OpenLoopKey {
        FrameType::Key
    } else {
        let frame_is_inter = sr.read_flag("frame_is_inter")?;
        if frame_is_inter {
            FrameType::Inter
        } else {
            FrameType::IntraOnly
        }
    };
    let frame_is_intra = matches!(frame_type, FrameType::Key | FrameType::IntraOnly);
    core.frame_type = Some(frame_type);
    core.frame_is_intra = Some(frame_is_intra);
    core.long_term_id = Some(-1);
    if frame_type == FrameType::Key {
        let long_term_id_plus_1 = sr.read_bits("long_term_id_plus_1", long_term_frame_id_bits)?;
        core.long_term_id = Some(i32::try_from(long_term_id_plus_1).unwrap_or(i32::MAX) - 1);
    }
    if (obu_type == ObuType::RasFrame || obu_type == ObuType::OpenLoopKey)
        && long_term_frame_id_bits != 0
    {
        let reserved_long_term_id = (1u32 << long_term_frame_id_bits).wrapping_sub(1);
        let num_key_ref_frames = sr.read_bits("num_key_ref_frames", 3)?;
        let mut ref_long_term_ids = Vec::with_capacity(num_key_ref_frames as usize);
        for i in 0..num_key_ref_frames {
            let ref_long_term_id = sr.in_loop_item("i", i as usize, |sr| {
                sr.read_bits("ref_long_term_id", long_term_frame_id_bits)
            })?;
            if ref_long_term_id == reserved_long_term_id {
                core.forbidden_ref_long_term_id = true;
            }
            ref_long_term_ids.push(ref_long_term_id);
        }
        core.ref_long_term_ids = ref_long_term_ids;
    }
    core.reached_qm_reset = obu_type == ObuType::RasFrame
        || (obu_type == ObuType::Switch && core.restricted_prediction_switch == Some(true));
    let mut restricted_ref_state = None;
    let reference_state = if frame_type == FrameType::Switch
        && core.restricted_prediction_switch == Some(true)
        && let Some(state) = reference_state
    {
        let mut copy = state.clone();
        copy.restrict_for_switch(
            layer_ids.mlayer,
            seq.general.mlayer_dependency_map.presence_map(),
        );
        Some(&*restricted_ref_state.insert(copy))
    } else {
        reference_state
    };
    let immediate_output_frame = sr.read_flag_or(
        obu_type != ObuType::OpenLoopKey,
        "immediate_output_frame",
        "obu_type == OBU_OPEN_LOOP_KEY",
        false,
    )?;
    core.immediate_output_frame = Some(immediate_output_frame);
    let implicit_output_frame = sr.read_flag_or(
        !(immediate_output_frame || seq.general.monotonic_output_order_flag),
        "implicit_output_frame",
        "immediate_output_frame || monotonic_output_order_flag",
        false,
    )?;
    core.implicit_output_frame = Some(implicit_output_frame);
    if frame_is_intra {
        return parse_intra_tail(sr, core, seq, mfh, false, reference_state, layer_ids);
    }
    parse_inter_path(sr, core, seq, mfh, frame_type, reference_state, layer_ids)
}

fn parse_inter_path<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    core: &mut FrameHeaderCore,
    seq: &SequenceHeader,
    mfh: Option<&MultiFrameHeaderRecord>,
    frame_type: FrameType,
    reference_state: Option<&ReferenceHeaderState>,
    layer_ids: FrameLayerIds,
) -> Result<()> {
    use crate::headers::frame::inter::{
        InterFrameContext, InterStop, parse_inter_control_into_with_reader,
    };
    use crate::headers::frame::inter_shared_tail::parse_inter_shared_tail;
    let Some(inter) = seq.inter.as_ref() else {
        return stop_unsupported(core, FRAME_HEADER_INFO_FEATURE);
    };
    let obu_type = core.obu_type;
    let mut control = crate::headers::frame::inter::InterControl::default();
    let mut tail_ran = false;
    let result = (|| -> Result<()> {
        let frame_size_override_flag = sr.read_flag_or(
            frame_type != FrameType::Switch,
            "frame_size_override_flag",
            "FrameType == SWITCH_FRAME",
            true,
        )?;
        core.frame_size_override_flag = Some(frame_size_override_flag);
        let order_hint = sr.read_bits("order_hint_lsb", u32::from(inter.order_hint_bits))?;
        core.order_hint_lsb = Some(order_hint);
        core.order_hint = get_disp_order_hint(
            core.obu_type,
            core.frame_type,
            core.restricted_prediction_switch,
            order_hint,
            seq,
            reference_state,
            layer_ids,
        );
        let ras_long_term_ref_mask = ras_long_term_ref_mask(core, seq, reference_state);
        let ctx = InterFrameContext {
            obu_type,
            obu_mlayer_id: layer_ids.mlayer,
            obu_tlayer_id: layer_ids.tlayer,
            frame_type,
            is_bridge: false,
            bridge_frame_ref_idx: None,
            default_frame_size: if core.cur_mfh_id.is_zero() {
                Some(seq.default_frame_size())
            } else {
                mfh.map(|record| {
                    let (w, h) = record.default_dims(seq);
                    FrameSize::new(w, h)
                })
            },
            order_hint: core.order_hint,
            ras_long_term_ref_mask,
        };
        parse_inter_control_into_with_reader(
            sr,
            seq,
            &ctx,
            reference_state,
            frame_size_override_flag,
            &mut control,
        )?;
        core.frame_size = control.frame_size;
        match control.stop {
            Some(InterStop::ReachedSharedTail) => {
                tail_ran = true;
                parse_inter_shared_tail(sr, core, seq, &control, frame_type, mfh, reference_state)?;
            }
            Some(InterStop::TipAsOutputReturn) => {
                tail_ran = true;
                parse_tip_output_tail(sr, core, seq, &mut control)?;
            }
            Some(InterStop::BruInactiveOrBridgeReturn) => {
                tail_ran = true;
                control.disable_cdf_update = Some(true);
                parse_bru_inactive_tail(sr, core, seq, &control, reference_state)?;
            }
            _ => {}
        }
        Ok(())
    })();
    finish_inter_control_with_tail(core, control, result, tail_ran)
}

fn ras_long_term_ref_mask(
    core: &FrameHeaderCore,
    seq: &SequenceHeader,
    reference_state: Option<&ReferenceHeaderState>,
) -> Option<u32> {
    if core.obu_type != ObuType::RasFrame {
        return None;
    }
    if core.ref_long_term_ids.is_empty() {
        return Some(0);
    }
    let state = reference_state.filter(|s| !s.has_unknown_active_slots())?;
    let mut mask = 0u32;
    let num_ref_frames = usize::from(seq.inter.as_ref()?.num_ref_frames);
    for index in 0..num_ref_frames {
        let retained = state
            .valid_facts(index)
            .and_then(|f| f.long_term_id)
            .is_some_and(|id| core.ref_long_term_ids.contains(&id));
        if retained {
            mask |= 1u32.checked_shl(index as u32).unwrap_or(0);
        }
    }
    Some(mask)
}

fn parse_tip_output_tail<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    core: &mut FrameHeaderCore,
    seq: &SequenceHeader,
    control: &mut crate::headers::frame::inter::InterControl,
) -> Result<()> {
    let Some(inter) = seq.inter.as_ref() else {
        return stop_unsupported(core, FRAME_HEADER_INFO_FEATURE);
    };
    if inter.enable_tip_explicit_qp {
        core.quantization_params = Some(parse_quantization_params_with_reader(sr, seq, true)?);
    }
    let allow_df_sub_pu = sr.read_flag_or(
        inter.enable_df_sub_pu,
        "allow_df_sub_pu",
        "!enable_df_sub_pu",
        false,
    )?;
    control.allow_df_sub_pu = Some(allow_df_sub_pu);
    let apply_deblocking_filter_tip = sr.read_flag_or(
        allow_df_sub_pu,
        "apply_deblocking_filter_tip",
        "!allow_df_sub_pu",
        false,
    )?;
    control.apply_deblocking_filter_tip = Some(apply_deblocking_filter_tip);
    if apply_deblocking_filter_tip {
        let Some(frame_size) = control.frame_size else {
            return stop_unsupported(core, FRAME_HEADER_INFO_FEATURE);
        };
        core.tile_info = match parse_tile_info_with_reader(sr, seq, frame_size, false, false, true)
        {
            Ok(tile_info) => Some(tile_info),
            Err(Error::Unimplemented { feature }) => return stop_unsupported(core, feature),
            Err(error) => return Err(error),
        };
    }
    let Some(film_grain_params_present) = seq.film_grain_params_present else {
        return stop_unsupported(core, FRAME_HEADER_INFO_FEATURE);
    };
    let film_grain = parse_film_grain_config_with_reader(
        sr,
        FrameTailInput {
            coded_lossless: false,
            film_grain_params_present,
            single_picture_header_flag: seq.general.single_picture_header_flag,
            immediate_output_frame: core.immediate_output_frame.unwrap_or(false),
            implicit_output_frame: core.implicit_output_frame.unwrap_or(false),
        },
    )?;
    control.tip_film_grain = Some(film_grain);
    core.status = FrameHeaderParseStatus::InterHeaderComplete;
    Ok(())
}

/// Publishes control facts and converts EOF to `StoppedInsideInterControl`.
fn finish_inter_control_with_tail(
    core: &mut FrameHeaderCore,
    control: crate::headers::frame::inter::InterControl,
    result: Result<()>,
    tail_ran: bool,
) -> Result<()> {
    if let Some(size) = control.frame_size {
        core.frame_size = Some(size);
    }
    if let Some(flags) = control.refresh_frame_flags {
        core.refresh_frame_flags = Some(flags);
    }
    core.disable_cdf_update = control.disable_cdf_update;
    core.inter = Some(control);
    match result {
        Ok(()) => {
            if !tail_ran {
                core.status = FrameHeaderParseStatus::UnsupportedUntilFeature {
                    feature_id: FRAME_HEADER_INFO_FEATURE,
                };
            }
            Ok(())
        }
        Err(Error::UnexpectedEof { .. }) => {
            core.status = FrameHeaderParseStatus::StoppedInsideInterControl;
            Ok(())
        }
        Err(error) => Err(error),
    }
}

fn parse_bridge_inter_path<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    core: &mut FrameHeaderCore,
    seq: &SequenceHeader,
    bridge_frame_ref_idx: u32,
    reference_state: Option<&ReferenceHeaderState>,
    layer_ids: FrameLayerIds,
) -> Result<()> {
    use crate::headers::frame::inter::{
        InterFrameContext, InterStop, parse_inter_control_into_with_reader,
    };
    let ctx = InterFrameContext {
        obu_type: core.obu_type,
        obu_mlayer_id: layer_ids.mlayer,
        obu_tlayer_id: layer_ids.tlayer,
        frame_type: FrameType::Inter,
        is_bridge: true,
        bridge_frame_ref_idx: Some(bridge_frame_ref_idx),
        default_frame_size: None,
        order_hint: core.order_hint,
        ras_long_term_ref_mask: None,
    };
    let mut control = crate::headers::frame::inter::InterControl::default();
    let mut tail_ran = false;
    let result = (|| -> Result<()> {
        parse_inter_control_into_with_reader(sr, seq, &ctx, reference_state, false, &mut control)?;
        if control.stop == Some(InterStop::BruInactiveOrBridgeReturn) {
            control.disable_cdf_update = Some(true);
            tail_ran = true;
            parse_bridge_return_tail(
                sr,
                core,
                seq,
                &control,
                bridge_frame_ref_idx,
                reference_state,
            )?;
        }
        Ok(())
    })();
    finish_inter_control_with_tail(core, control, result, tail_ran)
}

fn parse_bridge_return_tail<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    core: &mut FrameHeaderCore,
    seq: &SequenceHeader,
    control: &crate::headers::frame::inter::InterControl,
    bridge_frame_ref_idx: u32,
    reference_state: Option<&ReferenceHeaderState>,
) -> Result<()> {
    let Some(frame_size) = control.frame_size else {
        return stop_unsupported(core, FRAME_HEADER_INFO_FEATURE);
    };
    let Some(facts) = usize::try_from(bridge_frame_ref_idx)
        .ok()
        .and_then(|index| reference_state.and_then(|s| s.slot_facts_or_default(index)))
    else {
        return stop_unsupported(core, FRAME_HEADER_INFO_FEATURE);
    };
    core.tile_info = Some(parse_tile_info_with_reader(
        sr, seq, frame_size, false, true, false,
    )?);
    core.quantization_params = Some(QuantizationParams::inferred_tip(
        facts.base_q_idx,
        facts.delta_q_u_ac,
        facts.delta_q_v_ac,
    ));
    let Some(film_grain_params_present) = seq.film_grain_params_present else {
        return stop_unsupported(core, FRAME_HEADER_INFO_FEATURE);
    };
    core.bridge_film_grain = Some(parse_film_grain_config_with_reader(
        sr,
        FrameTailInput {
            coded_lossless: false,
            film_grain_params_present,
            single_picture_header_flag: false,
            immediate_output_frame: false,
            implicit_output_frame: false,
        },
    )?);
    core.status = FrameHeaderParseStatus::InterHeaderComplete;
    Ok(())
}

fn parse_bru_inactive_tail<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    core: &mut FrameHeaderCore,
    seq: &SequenceHeader,
    control: &crate::headers::frame::inter::InterControl,
    reference_state: Option<&ReferenceHeaderState>,
) -> Result<()> {
    let facts = control
        .bru_ref
        .and_then(|bru_ref| usize::try_from(bru_ref).ok())
        .and_then(|bru_ref| control.ref_frame_idx.get(bru_ref).copied())
        .and_then(|slot| usize::try_from(slot).ok())
        .and_then(|index| reference_state.and_then(|s| s.slot_facts_or_default(index)));
    let (Some(facts), Some(film_grain_params_present)) = (facts, seq.film_grain_params_present)
    else {
        return stop_unsupported(core, FRAME_HEADER_INFO_FEATURE);
    };
    core.quantization_params = Some(QuantizationParams::inferred_tip(
        facts.base_q_idx,
        facts.delta_q_u_ac,
        facts.delta_q_v_ac,
    ));
    core.bridge_film_grain = Some(parse_film_grain_config_with_reader(
        sr,
        FrameTailInput {
            coded_lossless: false,
            film_grain_params_present,
            single_picture_header_flag: false,
            immediate_output_frame: core.immediate_output_frame == Some(true),
            implicit_output_frame: core.implicit_output_frame == Some(true),
        },
    )?);
    core.status = FrameHeaderParseStatus::InterHeaderComplete;
    Ok(())
}

fn parse_single_picture_bridge_tail<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    core: &mut FrameHeaderCore,
    seq: &SequenceHeader,
    bridge_frame_ref_idx: u32,
    reference_state: Option<&ReferenceHeaderState>,
) -> Result<()> {
    use crate::headers::frame::inter::{InterControl, InterStop, TipFrameMode};
    const PRIMARY_REF_NONE: u8 = 7;
    let (Some(inter), Some(scc)) = (seq.inter.as_ref(), seq.screen_content.as_ref()) else {
        return stop_unsupported(core, FRAME_HEADER_INFO_FEATURE);
    };
    let num_ref_frames = u32::from(inter.num_ref_frames);
    let mut control = InterControl::default();
    let mut tail_ran = false;
    let result = (|| -> Result<()> {
        let bridge_frame_overwrite_flag = sr.read_flag("bridge_frame_overwrite_flag")?;
        control.bridge_frame_overwrite_flag = Some(bridge_frame_overwrite_flag);
        let refresh_frame_flags = if !bridge_frame_overwrite_flag {
            let mask = 1u32.wrapping_shl(bridge_frame_ref_idx);
            sr.inferred_u64(
                "refresh_frame_flags",
                "!bridge_frame_overwrite_flag",
                u64::from(mask),
            );
            mask
        } else if inter.enable_short_refresh_frame_flags {
            if sr.read_flag("has_refresh_frame_flags")? {
                1u32.wrapping_shl(sr.read_bits("frame_to_refresh", ceil_log2(num_ref_frames))?)
            } else {
                sr.inferred_u64("refresh_frame_flags", "!has_refresh_frame_flags", 0);
                0
            }
        } else {
            sr.read_bits("refresh_frame_flags", num_ref_frames)?
        };
        control.refresh_frame_flags = Some(refresh_frame_flags);
        let bridge_max_width = sr
            .read_bits(
                "bridge_frame_width_minus_1",
                u32::from(seq.general.frame_width_bits.get()),
            )?
            .saturating_add(1);
        let bridge_max_height = sr
            .read_bits(
                "bridge_frame_height_minus_1",
                u32::from(seq.general.frame_height_bits.get()),
            )?
            .saturating_add(1);
        let valid_facts = usize::try_from(bridge_frame_ref_idx)
            .ok()
            .and_then(|index| reference_state.and_then(|s| s.valid_facts(index)));
        if let Some(facts) = valid_facts {
            control.frame_size = Some(FrameSize::new(
                bridge_max_width.min(facts.width),
                bridge_max_height.min(facts.height),
            ));
        }
        let scc_params = parse_screen_content_params_with_reader(
            sr,
            scc.seq_force_screen_content_tools,
            scc.seq_force_integer_mv,
        )?;
        core.allow_screen_content_tools = Some(scc_params.allow_screen_content_tools);
        core.force_integer_mv = Some(scc_params.force_integer_mv);
        control.allow_screen_content_tools = Some(scc_params.allow_screen_content_tools);
        let intrabc =
            parse_intrabc_params_with_reader(sr, true, inter.allow_frame_max_bvp_drl_bits)?;
        core.allow_intrabc = Some(intrabc.allow_intrabc);
        core.intrabc = Some(intrabc);
        control.allow_intrabc = Some(intrabc.allow_intrabc);
        control.num_total_refs = Some(0);
        control.tip_frame_mode = Some(TipFrameMode::Disabled);
        control.primary_ref_frame = Some(PRIMARY_REF_NONE);
        control.disable_cdf_update = Some(true);
        if let (Some(frame_size), Some(facts)) = (control.frame_size, valid_facts) {
            core.tile_info = Some(parse_tile_info_with_reader(
                sr, seq, frame_size, true, true, false,
            )?);
            core.quantization_params = Some(QuantizationParams::inferred_tip(
                facts.base_q_idx,
                facts.delta_q_u_ac,
                facts.delta_q_v_ac,
            ));
            if let Some(film_grain_params_present) = seq.film_grain_params_present {
                let input = FrameTailInput {
                    coded_lossless: false,
                    film_grain_params_present,
                    single_picture_header_flag: true,
                    immediate_output_frame: true,
                    implicit_output_frame: false,
                };
                core.bridge_film_grain = Some(parse_film_grain_config_with_reader(sr, input)?);
            }
        }
        control.stop = Some(InterStop::BruInactiveOrBridgeReturn);
        core.status = if control.frame_size.is_some()
            && core.tile_info.is_some()
            && core.quantization_params.is_some()
            && core.bridge_film_grain.is_some()
        {
            FrameHeaderParseStatus::InterHeaderComplete
        } else {
            FrameHeaderParseStatus::UnsupportedUntilFeature {
                feature_id: FRAME_HEADER_INFO_FEATURE,
            }
        };
        tail_ran = true;
        Ok(())
    })();
    finish_inter_control_with_tail(core, control, result, tail_ran)
}

fn parse_intra_tail<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    core: &mut FrameHeaderCore,
    seq: &SequenceHeader,
    mfh: Option<&MultiFrameHeaderRecord>,
    single_picture: bool,
    reference_state: Option<&ReferenceHeaderState>,
    layer_ids: FrameLayerIds,
) -> Result<()> {
    let (Some(inter), Some(scc)) = (seq.inter.as_ref(), seq.screen_content.as_ref()) else {
        return stop_unsupported(core, FRAME_HEADER_INFO_FEATURE);
    };
    let frame_type = core.frame_type.unwrap_or(FrameType::Key);
    let frame_size_override_flag = sr.read_flag_or(
        !single_picture,
        "frame_size_override_flag",
        "single_picture_header_flag",
        false,
    )?;
    core.frame_size_override_flag = Some(frame_size_override_flag);
    let order_hint_lsb = sr.read_bits("order_hint_lsb", u32::from(inter.order_hint_bits))?;
    core.order_hint_lsb = Some(order_hint_lsb);
    core.order_hint = get_disp_order_hint(
        core.obu_type,
        core.frame_type,
        core.restricted_prediction_switch,
        order_hint_lsb,
        seq,
        reference_state,
        layer_ids,
    );
    core.refresh_frame_flags = Some(read_refresh_frame_flags(
        sr,
        seq,
        core.obu_type,
        frame_type,
    )?);
    let default_dims = if core.cur_mfh_id.is_zero() {
        Some((
            seq.general.max_frame_width.get(),
            seq.general.max_frame_height.get(),
        ))
    } else {
        mfh.map(|record| record.default_dims(seq))
    };
    core.frame_size = parse_frame_size_with_reader(
        sr,
        frame_size_override_flag,
        u32::from(seq.general.frame_width_bits.get()),
        u32::from(seq.general.frame_height_bits.get()),
        default_dims,
    )?;
    let scc_params = parse_screen_content_params_with_reader(
        sr,
        scc.seq_force_screen_content_tools,
        scc.seq_force_integer_mv,
    )?;
    core.allow_screen_content_tools = Some(scc_params.allow_screen_content_tools);
    core.force_integer_mv = Some(scc_params.force_integer_mv);
    let intrabc = parse_intrabc_params_with_reader(sr, true, inter.allow_frame_max_bvp_drl_bits)?;
    core.allow_intrabc = Some(intrabc.allow_intrabc);
    core.intrabc = Some(intrabc);
    core.disable_cdf_update = Some(sr.read_flag("disable_cdf_update")?);
    parse_intra_structures(sr, core, seq, mfh)
}

fn parse_intra_structures<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    core: &mut FrameHeaderCore,
    seq: &SequenceHeader,
    mfh: Option<&MultiFrameHeaderRecord>,
) -> Result<()> {
    let Some(seg) = seq.segment.as_ref() else {
        return stop_unsupported(core, FRAME_HEADER_INFO_FEATURE);
    };
    let Some(frame_size) = core.frame_size else {
        return stop_unsupported(core, FRAME_HEADER_INFO_FEATURE);
    };
    core.tile_info = match parse_tile_info_with_reader(sr, seq, frame_size, true, false, false) {
        Ok(tile_info) => Some(tile_info),
        Err(Error::Unimplemented { feature }) => return stop_unsupported(core, feature),
        Err(error) => return Err(error),
    };
    let quantization = parse_quantization_params_with_reader(sr, seq, false)?;
    core.quantization_params = Some(quantization);
    if !core.cur_mfh_id.is_zero() && mfh.is_none() {
        return stop_unsupported(core, FRAME_HEADER_INFO_FEATURE);
    }
    let segmentation = parse_segmentation_params_with_reader(sr, seg, mfh)?;
    let qm = parse_setup_qm_params_with_reader(sr, seq, segmentation.segmentation_enabled)?;
    let delta_q = parse_delta_q_params_with_reader(sr, quantization.base_q_idx)?;
    core.lossless_info = Some(parse_lossless_info_with_reader(
        sr,
        seq,
        &quantization,
        &qm,
        delta_q,
        &segmentation,
        seg.max_segments,
    )?);
    let coded_lossless = core
        .lossless_info
        .as_ref()
        .is_some_and(|info| info.coded_lossless);
    core.segmentation_params = Some(segmentation);
    core.setup_qm_params = Some(qm);
    core.delta_q_params = Some(delta_q);
    match parse_filter_cluster(sr, core, seq, mfh, coded_lossless) {
        Ok(()) => Ok(()),
        Err(Error::UnexpectedEof { .. }) => {
            core.status = FrameHeaderParseStatus::StoppedInsideFilterParams;
            Ok(())
        }
        Err(error) => Err(error),
    }
}

fn parse_filter_cluster<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    core: &mut FrameHeaderCore,
    seq: &SequenceHeader,
    mfh: Option<&MultiFrameHeaderRecord>,
    coded_lossless: bool,
) -> Result<()> {
    let Some(filter) = seq.filter.as_ref() else {
        return stop_unsupported(core, FRAME_HEADER_INFO_FEATURE);
    };
    core.deblocking_filter_params = Some(parse_deblocking_filter_params_with_reader(
        sr,
        coded_lossless,
        seq.num_planes(),
        filter.df_par_bits_minus_2,
        false,
        mfh,
    )?);
    let gdf = {
        let Some(tile_info) = core.tile_info.as_ref() else {
            return stop_unsupported(core, FRAME_HEADER_INFO_FEATURE);
        };
        let geometry = GdfGeometry {
            sb_size: seq.frame_sb_size(true),
            mi_cols: tile_info.mi_col_starts.last().copied().unwrap_or(0),
            mi_rows: tile_info.mi_row_starts.last().copied().unwrap_or(0),
            tile_cols: tile_info.tile_cols,
            tile_rows: tile_info.tile_rows,
            mi_col_starts: &tile_info.mi_col_starts,
            mi_row_starts: &tile_info.mi_row_starts,
        };
        parse_gdf_params_with_reader(sr, coded_lossless, seq, geometry)?
    };
    core.gdf_params = Some(gdf);
    core.cdef_params = Some(parse_cdef_params_with_reader(sr, coded_lossless, seq)?);
    let lr_geometry = LrGeometry::new(seq.frame_sb_size(true), seq.general.chroma_format_idc);
    core.lr_params = Some(parse_lr_params_with_reader(
        sr,
        coded_lossless,
        seq.num_planes(),
        filter,
        lr_geometry,
    )?);
    core.ccso_params = Some(parse_ccso_params_with_reader(sr, coded_lossless, seq)?);
    parse_intra_tail_structures(sr, core, seq, coded_lossless)
}

fn parse_intra_tail_structures<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    core: &mut FrameHeaderCore,
    seq: &SequenceHeader,
    coded_lossless: bool,
) -> Result<()> {
    let Some(film_grain_params_present) = seq.film_grain_params_present else {
        return stop_unsupported(core, FRAME_HEADER_INFO_FEATURE);
    };
    let input = FrameTailInput {
        coded_lossless,
        film_grain_params_present,
        single_picture_header_flag: seq.general.single_picture_header_flag,
        immediate_output_frame: core.immediate_output_frame.unwrap_or(false),
        implicit_output_frame: core.implicit_output_frame.unwrap_or(false),
    };
    match parse_intra_tail_grammar(sr, input) {
        Ok(tail) => {
            core.intra_tail = Some(tail);
            core.status = FrameHeaderParseStatus::IntraHeaderComplete;
            Ok(())
        }
        Err(Error::UnexpectedEof { .. }) => {
            core.status = FrameHeaderParseStatus::StoppedInsideIntraTail;
            Ok(())
        }
        Err(error) => Err(error),
    }
}

fn read_refresh_frame_flags<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    seq: &SequenceHeader,
    obu_type: ObuType,
    frame_type: FrameType,
) -> Result<u32> {
    let inter = seq.inter.as_ref().ok_or(Error::Unimplemented {
        feature: FRAME_HEADER_INFO_FEATURE,
    })?;
    let num_ref_frames = u32::from(inter.num_ref_frames);
    if frame_type == FrameType::Key {
        if obu_type == ObuType::ClosedLoopKey && seq.general.max_mlayer_id.get() == 0 {
            let mask = all_frames_mask(num_ref_frames);
            sr.inferred_u64(
                "refresh_frame_flags",
                "obu_type == OBU_CLOSED_LOOP_KEY && max_mlayer_id == 0",
                u64::from(mask),
            );
            Ok(mask)
        } else if inter.enable_short_refresh_frame_flags {
            let frame_to_refresh = sr.read_bits("frame_to_refresh", ceil_log2(num_ref_frames))?;
            Ok(1u32.wrapping_shl(frame_to_refresh))
        } else {
            sr.read_bits("refresh_frame_flags", num_ref_frames)
        }
    } else if inter.enable_short_refresh_frame_flags {
        let has_refresh_frame_flags = sr.read_flag("has_refresh_frame_flags")?;
        if has_refresh_frame_flags {
            let frame_to_refresh = sr.read_bits("frame_to_refresh", ceil_log2(num_ref_frames))?;
            Ok(1u32.wrapping_shl(frame_to_refresh))
        } else {
            sr.inferred_u64("refresh_frame_flags", "!has_refresh_frame_flags", 0);
            Ok(0)
        }
    } else {
        sr.read_bits("refresh_frame_flags", num_ref_frames)
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod proptests;
