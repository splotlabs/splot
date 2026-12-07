// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Parse-backed inter-frame and show-existing-frame builders (§ 5.18.2).
//!
//! [`build_inter_frame_header`] writes the canonical bits of the smallest
//! `OBU_REGULAR_TILE_GROUP` inter frame and parses them with the caller's § 7.23
//! reference state, so the parser derives the reference map (§ 7.7). The core
//! writer does not write inter headers, so the returned header keeps the exact
//! bits, and [`encode_inter_frame_obu`] copies them into the tile group.

use crate::headers::stream::{
    FrameFilmGrain, FrameTiles, check_tx_params, checked_obu_header, encoder_mfh_view,
    obu_header_in_layers, plane_quantization, resolved_frame_size, tile_framing,
    write_encoder_tile_info, write_film_grain_config, write_intra_frame_tail, write_mfh_reference,
    write_quant_and_filters,
};
use crate::headers::{EncoderHeaderError, FrameFilterParams, KeyFrameTxParams};
use splot_core::bitio::BitReader;
use splot_core::headers::atlas_segment::{
    AtlasLabelSegmentInfo, AtlasModeInfo, AtlasSegment, AtlasSegmentMode, AtlasSingleInfo,
};
use splot_core::headers::buffer_removal_timing::BufferRemovalTiming;
use splot_core::headers::content_interpretation::ContentInterpretation;
use splot_core::headers::film_grain::{
    FilmGrainModel, FilmGrainObu, FilmGrainScalingPoint, FilmGrainSlotUpdate, MAX_FILM_GRAIN,
};
use splot_core::headers::frame::RESTRICTED_ORDER_HINT;
use splot_core::headers::frame::get_ref_frames::get_relative_dist;
use splot_core::headers::frame::global_motion::{
    DEFAULT_WARP_PARAMS, REFS_PER_FRAME, base_prediction,
};
use splot_core::headers::frame::inter::{
    derive_pre_size_implicit_refs, ref_dims, tip_weight_coded,
};
use splot_core::headers::frame::inter_shared_tail::lr_reference_filters;
#[cfg(test)]
use splot_core::headers::frame::parse_core_body;
use splot_core::headers::frame::size::ceil_log2;
use splot_core::headers::frame::{
    CcsoPlaneParams, FrameHeaderCore, FrameHeaderParseStatus, FrameReferenceStateView, FrameSize,
    FrameType, IntrabcParams, TipFrameMode, TxMode, init_core_from_prefix,
    parse_core_body_in_layers, parse_frame_header_prefix,
};
use splot_core::headers::frame::{DELTAWARP, INTERINTRA};
use splot_core::headers::frame::{InterpolationFilter, QuantizationParams, TipGlobalMv};
use splot_core::headers::layer_config_record::{
    LayerConfigurationRecord, LcrEmbeddedLayer, LcrEmbeddedLayerInfo, LcrLocalInfo,
    LcrSeqProfileTierLevelInfo, LcrXlayerInfo,
};
use splot_core::headers::metadata::{
    MetadataPayload, MetadataShortObu, MetadataType, MetadataUnit,
};
use splot_core::headers::operating_point_set::{
    OperatingPointPayload, OperatingPointSet, OpsMlayerInfo, OpsMlayerSource,
    OpsSeqProfileTierLevelInfo, OpsXlayerEntry,
};
use splot_core::headers::quantizer_matrix::{NUM_CUSTOM_QMS, QuantizerMatrixObu};
use splot_core::headers::sequence::{
    ChromaFormatIdc, MAX_SEQ_NUM, SequenceHeader, SuperblockSize, Tier,
};
use splot_core::headers::tile_group::{
    RecordedFrameHeaderBits, TileGroupLayout, TileGroupStructure,
};
use splot_core::hls::MultiFrameHeader;
use splot_core::obu::ObuHeader;
use splot_core::span::ByteOffset;
use splot_core::types::{
    EmbeddedLayerId, ExtendedLayerId, GLOBAL_XLAYER_ID, ObuType, TemporalLayerId,
};
use splot_core::write::write_quantization_params;
use splot_core::write::{
    BitWriter, LrReferenceFilters, WriteError, global_motion::write_global_param, write_annexb_obu,
    write_intrabc_params, write_tile_group_payload, write_tile_group_structure_with_bru,
};

/// `PRIMARY_REF_NONE` (§ 3).
const PRIMARY_REF_NONE: u32 = 7;
/// `interpolation_filter` value `EIGHTTAP` (§ 6.17.5.1).
const EIGHTTAP: u32 = 0;
/// `REFINE_AUTO` (§ 3): each frame codes `opfl_refine_type`.
const REFINE_AUTO: u8 = 3;

/// Frame-level choices of [`build_inter_frame_header`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InterFrameParams {
    /// `base_q_idx`.
    pub base_q_idx: u32,
    /// The frame's `OrderHint`; the header codes its low `OrderHintBits` bits.
    pub order_hint: u32,
    /// `refresh_frame_flags`, one bit per reference slot.
    pub refresh_frame_flags: u32,
    /// `immediate_output_frame`; a hidden frame is shown later by a
    /// show-existing frame.
    pub show_frame: bool,
    /// Loop-filter choices, as for key frames.
    pub filters: FrameFilterParams,
    /// Transform mode and `reduced_tx_set`, as for key frames.
    pub tx: KeyFrameTxParams,
    /// The uniform tile layout, as for key frames.
    pub tiles: FrameTiles,
    /// `reference_select` (§ 5.18.8.3): blocks may code compound prediction.
    pub reference_select: bool,
    /// `skip_mode_present` (§ 5.18.8.2): blocks may code skip mode; the
    /// parser derives `SkipModeFrame`.
    pub skip_mode_present: bool,
    /// The reference slot whose saved CDFs the frame starts from (§ 5.18.2
    /// `set_primary_ref_frame_and_ctx`); `None` codes `PRIMARY_REF_NONE`.
    pub primary_slot: Option<u32>,
    /// `use_ref_frame_mvs` (§ 5.18.2): blocks take temporal candidates from
    /// the projected motion field; needs `enable_ref_frame_mvs`. A read
    /// `tmvp_sample_step_minus_1` is `0`.
    pub use_ref_frame_mvs: bool,
    /// `allow_high_precision_mv` (§ 5.18.2): eighth-pel motion vectors;
    /// off, `use_qtr_precision_mv` selects quarter-pel.
    pub high_precision_mv: bool,
    /// `is_filter_switchable` (§ 5.18.5.1): blocks code `interp_filter`;
    /// off, the frame codes `EIGHTTAP`.
    pub switchable_interp_filter: bool,
    /// `tip_global_wtd_index` of a frame coding `tip_frame_mode =
    /// TIP_FRAME_AS_REF` (§ 5.18.2); `None` codes `TIP_FRAME_DISABLED`. A
    /// frame without `enable_tip`, `use_ref_frame_mvs` or two references
    /// reads neither and is `TIP_FRAME_DISABLED`.
    pub tip_weight: Option<u8>,
    /// `TipGlobalMv` of a `TIP_FRAME_AS_OUTPUT` frame (§ 5.18.2), each
    /// component in `-15..=15`; zero codes `tip_mv_zero = 1`.
    pub tip_global_mv: TipGlobalMv,
    /// `TipInterpFilter` of a `TIP_FRAME_AS_OUTPUT` frame: `None` and
    /// `EIGHTTAP_SHARP` code `tip_sharp = 1`; `EIGHTTAP` and `EIGHTTAP_SMOOTH`
    /// code `tip_regular`.
    pub tip_filter: Option<InterpolationFilter>,
    /// `allow_df_sub_pu = apply_deblocking_filter_tip = 1` of a
    /// `TIP_FRAME_AS_OUTPUT` frame of a sequence with `enable_df_sub_pu`: the
    /// TIP frame is deblocked (§ 7.16) and codes a one-tile `tile_info()`.
    pub tip_deblocking: bool,
    /// `allow_tip_hole_fill` (§ 5.18.2) of a TIP frame of a sequence with
    /// `enable_tip_hole_fill`: the TIP motion field fills its holes (§ 7.10.3).
    pub tip_hole_fill: bool,
    /// `opfl_refine_type` (§ 5.18.3.2) of a sequence with `enable_opfl_refine
    /// = REFINE_AUTO`: `0` `REFINE_NONE`, `1` `REFINE_SWITCHABLE`, `2`
    /// `REFINE_ALL`. Other sequences code none and ignore it.
    pub opfl_refine_type: u8,
    /// `force_integer_mv` (§ 5.18.3.3) of a sequence that chooses screen
    /// content tools: whole-sample motion vectors; `high_precision_mv` must
    /// then be off.
    pub force_integer_mv: bool,
    /// The `LOCALWARP`, `DELTAWARP` and `EXTENDWARP` motion modes with
    /// `allow_warpmv_mode` (§ 5.18.2) in a sequence that lets each frame
    /// choose them; off, the frame codes them disabled.
    pub warp: bool,
    /// The `gm_params` of each list reference with a `ROTZOOM` or `AFFINE`
    /// global motion model (§ 5.18.9.1), coded with `our_ref =
    /// NumTotalRefs`; `None` codes `IDENTITY`, and all `None` codes
    /// `use_global_motion = 0`. Needs `enable_global_motion`.
    pub global_motion: [Option<[i32; 6]>; REFS_PER_FRAME],
    /// Codes the `our_ref` and `their_ref` (§ 5.18.9.1) of the fewest
    /// `global_motion_params()` bits instead of `our_ref = NumTotalRefs`.
    pub global_motion_predict: bool,
    /// `frame_explicit_ref_frame_map = 1` (§ 5.18.2) with `num_total_refs`
    /// the smaller of this and the default count, over the first references
    /// of the default map. Needs `explicit_ref_frame_map`.
    pub explicit_refs: Option<u8>,
    /// `implicit_output_frame` of a hidden frame (§ 5.18.2): the decoder
    /// outputs it by order hint. Needs `monotonic_output_order_flag = 0`.
    pub implicit_output: bool,
    /// A leading frame of an open-loop key frame (§ 7.4.4): it codes
    /// `OBU_LEADING_TILE_GROUP` or `OBU_LEADING_TIP` in place of the regular
    /// type.
    pub leading: bool,
    /// `obu_tlayer_id` of the frame's OBUs (§ 5.2.2): the § 7.7 reference map
    /// and the § 5.18.2 `OrderHint` read only the slots its layer may reference.
    pub tlayer: TemporalLayerId,
    /// `obu_mlayer_id` of the frame's OBUs (§ 5.2.2): non-zero values code the
    /// OBU header extension byte and gate references via `MLayerDependencyMap`.
    pub mlayer: EmbeddedLayerId,
    /// `obu_xlayer_id` of the frame's OBUs (§ 5.2.2, `0..=30`): non-zero values
    /// code the OBU header extension byte.
    pub xlayer: ExtendedLayerId,
    /// A `SWITCH_FRAME` (§ 5.18.2): `OBU_SWITCH`, or `OBU_RAS_FRAME`
    /// (§ 7.4.5), with `PRIMARY_REF_NONE`, an explicit reference map and
    /// `use_ref_frame_mvs = 0`.
    pub switch: Option<SwitchFrameParams>,
    /// Backward reference update parameters (§ 5.18.2); `None` codes
    /// `use_bru = 0` when the sequence enables BRU.
    pub bru: Option<BruFrameParams>,
}

/// Backward reference update parameters of an [`InterFrameParams`] (§ 5.18.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BruFrameParams {
    /// Reference list index (`bru_ref < NumTotalRefs`) updated in place.
    pub bru_ref: u32,
    /// Whole-frame inactive copy (`bru_inactive = 1`): skips the filter and
    /// quantizer tail and emits a trailing-bits-only tile group OBU.
    pub inactive: bool,
}

/// The switch-frame mode of an [`InterFrameParams`] (§ 5.18.2).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SwitchFrameParams {
    /// `OBU_SWITCH` with `restricted_prediction_switch = 0` over the default
    /// map (§ 7.7) with `refresh_frame_flags` coded in full.
    #[default]
    Switch,
    /// `OBU_SWITCH` with `restricted_prediction_switch = 1`: `refs` already
    /// holds the restricted references (§ 5.18.2).
    Restricted,
    /// `OBU_RAS_FRAME` with the one `ref_long_term_id` (§ 7.4.5): its map
    /// references the valid slots that hold the id, and every other slot is
    /// refreshed.
    Ras {
        /// The one `ref_long_term_id` carried by `OBU_RAS_FRAME`.
        long_term_id: u32,
    },
}

impl InterFrameParams {
    /// The tile-group OBU type of the frame (§ 5.2.1).
    const fn tile_group_type(&self) -> ObuType {
        match self.switch {
            Some(SwitchFrameParams::Ras { .. }) => ObuType::RasFrame,
            Some(SwitchFrameParams::Switch | SwitchFrameParams::Restricted) => ObuType::Switch,
            None if self.leading => ObuType::LeadingTileGroup,
            None => ObuType::RegularTileGroup,
        }
    }
}

/// `our_ref`, `their_ref` with its `ns` range, and the `PrevGmParams` of each
/// reference (§ 5.18.9.1) of one `global_motion_params()` coding.
struct GmBase {
    our_ref: u32,
    their_ref: Option<(u32, u32)>,
    predictions: splot_core::tile::InlineVec<Option<[i32; 6]>, REFS_PER_FRAME>,
}

/// A parsed frame header and the exact bits it was parsed from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncodedFrameHeader {
    /// The header the decoder derives.
    pub core: FrameHeaderCore,
    /// `NumFrameHeaderBits` bits of `frame_header_info()`.
    pub bits: RecordedFrameHeaderBits,
    /// `obu_tlayer_id` of the OBUs that carry the header (§ 5.2.2).
    pub tlayer: TemporalLayerId,
    /// `obu_mlayer_id` of the OBUs that carry the header (§ 5.2.2).
    pub mlayer: EmbeddedLayerId,
    /// `obu_xlayer_id` of the OBUs that carry the header (§ 5.2.2).
    pub xlayer: ExtendedLayerId,
}

/// Builds an `OBU_REGULAR_TILE_GROUP` inter frame header for `seq` and the § 7.23
/// reference state `refs`.
///
/// The frame has the maximum frame size, the § 7.7 implicit reference map,
/// `primary_ref_frame` at the first position of `params.primary_slot` in that
/// map with `disable_cross_frame_cdf_init = 0` (else `PRIMARY_REF_NONE` with
/// `disable_cross_frame_cdf_init = 1`, also when the map does not hold the
/// slot or holds it only as a restricted reference),
/// `use_ref_frame_mvs` of `params`,
/// quarter-pel or, with `high_precision_mv`, eighth-pel motion vectors, the
/// frame-level `EIGHTTAP` filter or, with `switchable_interp_filter`,
/// `SWITCHABLE`,
/// `reference_select` and `skip_mode_present` of `params`, and the key-frame tail
/// (`TX_MODE_LARGEST`, `reduced_tx_set = 2`) with the filters of `params`.
///
/// # Errors
/// Returns [`EncoderHeaderError`] for a zero or too-wide `base_q_idx`, a
/// single-picture view, `filters` the sequence cannot carry, bits that do not
/// parse to a complete inter header with `refs`, `refs` without a valid slot,
/// or a switch frame it cannot code (a leading frame, or a RAS frame without
/// its long-term reference).
pub fn build_inter_frame_header(
    seq: &SequenceHeader,
    refs: &FrameReferenceStateView<'_>,
    params: &InterFrameParams,
) -> Result<EncodedFrameHeader, EncoderHeaderError> {
    if let Some(switch) = params.switch {
        return build_switch_frame_header(seq, refs, params, switch);
    }
    let plain = InterFrameParams {
        use_ref_frame_mvs: false,
        bru: None,
        global_motion: [None; REFS_PER_FRAME],
        tx: KeyFrameTxParams {
            choose_primary_ref_frame: params.tx.choose_primary_ref_frame
                && params.tx.segmentation.is_none(),
            segmentation: params.tx.segmentation.map(|mut seg| {
                seg.temporal_update = false;
                seg
            }),
            ..params.tx
        },
        filters: FrameFilterParams {
            lr_luma_unit_size: params
                .filters
                .lr_luma_unit_size
                .filter(|_| seq.filter.is_some_and(|f| !f.lr_pc_wiener_disabled)), // bankless: PC-Wiener
            lr_luma_wiener_ns: None,
            lr_chroma_wiener_ns: [None; 2],
            ccso: params.filters.ccso.map(|plane| CcsoPlaneParams {
                reuse_ccso: false,
                sb_reuse_ccso: false,
                ccso_ref_idx: None,
                ..plane
            }),
            ..params.filters
        },
        ..*params
    };
    let header = parse_inter_frame_header(
        seq,
        refs,
        &InterFrameParams {
            explicit_refs: None,
            ..plain
        },
        (None, 0),
        &[],
    )?;
    let inter = header
        .core
        .inter
        .as_ref()
        .ok_or(EncoderHeaderError::Incomplete)?;
    let mut num_total_refs = inter.num_total_refs.unwrap_or(0);
    if let Some(limit) = params.explicit_refs {
        if !seq_inter(seq)?.explicit_ref_frame_map || limit == 0 {
            return Err(unsupported(
                "an explicit reference map the sequence does not allow",
            ));
        }
        num_total_refs = num_total_refs.min(u32::from(limit));
    }
    let ref_frame_idx =
        &inter.ref_frame_idx[..inter.ref_frame_idx.len().min(num_total_refs as usize)];
    if let Some(bru) = params.bru {
        let Some(&slot) = ref_frame_idx.get(bru.bru_ref as usize) else {
            return Err(unsupported("bru_ref out of range"));
        };
        if slot >= 32 || (params.refresh_frame_flags >> slot) & 1 == 0 {
            return Err(unsupported(
                "bru_ref slot not refreshed by refresh_frame_flags",
            ));
        }
    }
    let position = params.primary_slot.and_then(|slot| {
        let position = ref_frame_idx
            .iter()
            .zip(inter.order_hints.iter())
            .position(|(&index, &hint)| index == slot && hint != RESTRICTED_ORDER_HINT)?;
        u32::try_from(position).ok()
    });
    if position.is_none()
        && params.explicit_refs.is_none()
        && params.bru.is_none()
        && !params.use_ref_frame_mvs
        && params.filters == plain.filters
        && params.global_motion == plain.global_motion
        && params.tx.segmentation == plain.tx.segmentation
        && params.tx.choose_primary_ref_frame == plain.tx.choose_primary_ref_frame
    {
        return Ok(header);
    }
    parse_inter_frame_header(seq, refs, params, (position, num_total_refs), ref_frame_idx)
}

/// The switch frame `params` of `switch`: `PRIMARY_REF_NONE`, no
/// `use_ref_frame_mvs`, no TIP, and the explicit map of § 5.18.2.
///
/// # Errors
/// Returns [`EncoderHeaderError`] for a leading switch frame, a RAS frame in a
/// sequence without long-term ids, an id that is not in a valid slot, or
/// `refresh_frame_flags` other than the ones a RAS frame derives.
#[cold]
#[inline(never)]
fn build_switch_frame_header(
    seq: &SequenceHeader,
    refs: &FrameReferenceStateView<'_>,
    params: &InterFrameParams,
    switch: SwitchFrameParams,
) -> Result<EncodedFrameHeader, EncoderHeaderError> {
    if params.leading {
        return Err(unsupported("a leading switch frame"));
    }
    if params.bru.is_some() {
        return Err(unsupported("use_bru on a switch frame"));
    }
    let (frame_size, _) = resolved_frame_size(seq, params.tx.frame_size)?;
    let ras_map: Vec<u32>;
    let implicit_map;
    let map = if let SwitchFrameParams::Ras { long_term_id: id } = switch {
        let bits = u32::from(seq_inter(seq)?.long_term_frame_id_bits);
        if bits == 0 || id >= (1 << bits) - 1 {
            return Err(unsupported("ref_long_term_id"));
        }
        let (valid, ids) = (refs.ref_valid.unwrap_or(&[]), refs.ref_long_term_id);
        ras_map = (0..u32::from(seq_inter(seq)?.num_ref_frames))
            .filter(|&slot| {
                valid.get(slot as usize) == Some(&true)
                    && ids.and_then(|ids| ids.get(slot as usize)) == Some(&Some(id))
                    && ref_dims(refs, slot).is_some_and(|(w, h)| ref_scale_valid(frame_size, w, h))
            })
            .collect();
        ras_map.as_slice()
    } else {
        let default = build_inter_frame_header(
            seq,
            refs,
            &InterFrameParams {
                switch: None,
                explicit_refs: None,
                ..*params
            },
        )?;
        let inter = default.core.inter.ok_or(EncoderHeaderError::Incomplete)?;
        let count = inter.num_total_refs.unwrap_or(0) as usize;
        implicit_map = inter.ref_frame_idx;
        &implicit_map[..count.min(implicit_map.len())]
    };
    if map.is_empty() || map.len() > REFS_PER_FRAME {
        return Err(unsupported("a switch frame reference map"));
    }
    let params = InterFrameParams {
        primary_slot: None,
        use_ref_frame_mvs: false,
        tip_weight: None,
        explicit_refs: None,
        skip_mode_present: false,
        global_motion_predict: false,
        ..*params
    };
    let header = parse_inter_frame_header(seq, refs, &params, (None, map.len() as u32), map)?;
    if header.core.refresh_frame_flags != Some(params.refresh_frame_flags) {
        return Err(unsupported("refresh_frame_flags of a RAS frame"));
    }
    Ok(header)
}

/// Parses the bits of `params` with `primary_ref_frame` over a map of
/// `num_total_refs` references.
fn parse_inter_frame_header(
    seq: &SequenceHeader,
    refs: &FrameReferenceStateView<'_>,
    params: &InterFrameParams,
    map: (Option<u32>, u32),
    ref_frame_idx: &[u32],
) -> Result<EncodedFrameHeader, EncoderHeaderError> {
    let lr_count = if params.switch.is_some() { 0 } else { map.1 };
    let (counts, entries) = lr_reference_filters(refs, ref_frame_idx, lr_count);
    let lr_refs = LrReferenceFilters {
        num_ref_frames: lr_count,
        counts,
        taps: [&entries[0], &entries[1], &entries[2]],
    };
    let weight_coded = tip_weight_coded(
        seq,
        refs,
        (ref_frame_idx, params.order_hint),
        false,
        u32::from(params.opfl_refine_type),
    )
    .unwrap_or(true);
    let gm = cheapest_gm_base(seq, refs, params, map.1, ref_frame_idx)?;
    let explicit =
        (params.explicit_refs.is_some() || params.switch.is_some()).then_some(ref_frame_idx);
    let coded_map = if params.switch.is_some() {
        None
    } else if params.tx.choose_primary_ref_frame {
        match splot_core::headers::frame::chosen_primary_is_none(refs, ref_frame_idx) {
            Some(false) => Some(false),
            None if params.tx.segmentation.is_some() => return Err(EncoderHeaderError::Incomplete),
            Some(true) | None => None,
        }
    } else {
        map.0.map(|_| false)
    };
    let (bytes, bit_len) = inter_frame_header_bits(
        seq,
        refs,
        params,
        map,
        (lr_refs, &gm),
        (weight_coded, explicit, coded_map),
    )?;
    parse_encoded_header(seq, refs, params, params.tile_group_type(), bytes, |core| {
        core.status == FrameHeaderParseStatus::InterHeaderComplete
            && core.consumed_bits == bit_len
            && core
                .inter
                .as_ref()
                .is_some_and(|inter| !inter.ref_frame_idx.is_empty())
    })
}

pub(super) fn parse_encoded_header_in_layers(
    seq: &SequenceHeader,
    refs: &FrameReferenceStateView<'_>,
    layers: ObuLayerScope,
    multi_frame_header: bool,
    obu_type: ObuType,
    bytes: Vec<u8>,
    complete: impl FnOnce(&FrameHeaderCore) -> bool,
) -> Result<EncodedFrameHeader, EncoderHeaderError> {
    if layers.xlayer.get() > 30 {
        return Err(unsupported("extended layer id outside 0..=30"));
    }
    let mut reader = BitReader::new(&bytes, ByteOffset::new(0));
    let prefix = parse_frame_header_prefix(&mut reader, obu_type, Some(true))?;
    let mut core = init_core_from_prefix(&prefix, obu_type, true);
    let mfh = encoder_mfh_view(seq, multi_frame_header);
    parse_core_body_in_layers(
        &mut reader,
        &mut core,
        seq,
        mfh.as_ref(),
        refs,
        layers.mlayer,
        layers.tlayer,
    )?;
    core.consumed_bits = reader.consumed_bits();
    if !complete(&core) {
        return Err(EncoderHeaderError::Incomplete);
    }
    let bits = RecordedFrameHeaderBits::from_parsed_prefix(bytes, core.consumed_bits);
    Ok(EncodedFrameHeader {
        core,
        bits,
        tlayer: layers.tlayer,
        mlayer: layers.mlayer,
        xlayer: layers.xlayer,
    })
}

fn parse_encoded_header(
    seq: &SequenceHeader,
    refs: &FrameReferenceStateView<'_>,
    params: &InterFrameParams,
    obu_type: ObuType,
    bytes: Vec<u8>,
    complete: impl FnOnce(&FrameHeaderCore) -> bool,
) -> Result<EncodedFrameHeader, EncoderHeaderError> {
    parse_encoded_header_in_layers(
        seq,
        refs,
        ObuLayerScope {
            xlayer: params.xlayer,
            mlayer: params.mlayer,
            tlayer: params.tlayer,
        },
        params.tx.multi_frame_header,
        obu_type,
        bytes,
        complete,
    )
}

/// AV2 § 6.17.2 reference scaling bounds: `2 * FrameWidth >= RefFrameWidth`,
/// `FrameWidth <= 16 * RefFrameWidth`, and the same for height.
pub(super) const fn ref_scale_valid(frame: FrameSize, ref_w: u32, ref_h: u32) -> bool {
    (frame.width as u64) * 2 >= ref_w as u64
        && (frame.height as u64) * 2 >= ref_h as u64
        && (frame.width as u64) <= (ref_w as u64) * 16
        && (frame.height as u64) <= (ref_h as u64) * 16
}

/// § 5.18.4.3 `frame_size_with_refs()`: emits `found_ref = 1` for the first
/// reference in `size_refs` matching `frame_size`, else `0` per reference
/// followed by explicit `frame_width_minus_1` and `frame_height_minus_1`.
#[cold]
#[inline(never)]
fn write_frame_size_with_refs(
    w: &mut BitWriter,
    seq: &SequenceHeader,
    refs: &FrameReferenceStateView<'_>,
    size_refs: &[u32],
    frame_size: FrameSize,
) -> Result<(), EncoderHeaderError> {
    let mut found = false;
    for &slot in size_refs {
        let restricted = refs
            .ref_order_hint
            .and_then(|hints| hints.get(slot as usize))
            .copied()
            == Some(RESTRICTED_ORDER_HINT);
        let matches =
            !restricted && ref_dims(refs, slot) == Some((frame_size.width, frame_size.height));
        w.write_flag(matches)?;
        if matches {
            found = true;
            break;
        }
    }
    if !found {
        w.write_bits(
            frame_size.width - 1,
            u32::from(seq.general.frame_width_bits.get()),
        )?;
        w.write_bits(
            frame_size.height - 1,
            u32::from(seq.general.frame_height_bits.get()),
        )?;
    }
    Ok(())
}

fn inter_frame_header_bits(
    seq: &SequenceHeader,
    refs: &FrameReferenceStateView<'_>,
    params: &InterFrameParams,
    (primary_ref_frame, num_total_refs): (Option<u32>, u32),
    (lr_refs, gm): (LrReferenceFilters<'_>, &GmBase),
    (weight_coded, explicit, coded_map): (bool, Option<&[u32]>, Option<bool>),
) -> Result<(Vec<u8>, u64), EncoderHeaderError> {
    if seq.general.single_picture_header_flag {
        return Err(EncoderHeaderError::SinglePictureView);
    }
    let (frame_size, override_size) = resolved_frame_size(seq, params.tx.frame_size)?;
    let mut w = BitWriter::with_capacity(64);
    write_mfh_reference(&mut w, seq, params.tx.multi_frame_header)?;
    match params.switch {
        Some(switch) => write_switch_head(&mut w, seq, switch)?,
        None => w.write_flag(true)?, // frame_is_inter
    }
    w.write_flag(params.show_frame)?; // immediate_output_frame
    write_implicit_output(&mut w, seq, params)?;
    if params.switch.is_none() {
        w.write_flag(override_size)?; // frame_size_override_flag
    }
    let order_hint_mask = (1u32 << u32::from(seq_inter(seq)?.order_hint_bits)) - 1;
    w.write_bits(
        params.order_hint & order_hint_mask,
        u32::from(seq_inter(seq)?.order_hint_bits),
    )?;
    let choose = params.tx.choose_primary_ref_frame;
    if params.switch.is_none() {
        w.write_flag(!choose)?; // signal_primary_ref_frame
        w.write_flag(primary_ref_frame.is_none() || params.tx.disable_cross_frame_cdf_init)?;
        if !choose {
            w.write_bits(primary_ref_frame.unwrap_or(PRIMARY_REF_NONE), 3)?; // primary_ref_frame
        }
    }
    if seq_sc(seq)?.seq_force_screen_content_tools == 1 {
        return Err(unsupported("forced screen content tools"));
    }
    match params.switch {
        Some(SwitchFrameParams::Ras { .. }) => {}
        Some(SwitchFrameParams::Switch | SwitchFrameParams::Restricted) => {
            w.write_bits(
                params.refresh_frame_flags,
                u32::from(seq_inter(seq)?.num_ref_frames),
            )?;
        }
        None => write_refresh_frame_flags(&mut w, seq, params.refresh_frame_flags)?,
    }
    write_explicit_ref_map(&mut w, seq, explicit, params.switch.is_none())?;
    if params.switch.is_some() {
        w.write_bits(
            frame_size.width - 1,
            u32::from(seq.general.frame_width_bits.get()),
        )?; // frame_width_minus_1
        w.write_bits(
            frame_size.height - 1,
            u32::from(seq.general.frame_height_bits.get()),
        )?; // frame_height_minus_1
    } else if override_size {
        if let Some(slots) = explicit {
            write_frame_size_with_refs(&mut w, seq, refs, slots, frame_size)?;
        } else {
            let pre_size = derive_pre_size_implicit_refs(
                seq,
                refs,
                params.order_hint,
                params.mlayer,
                params.tlayer,
            )
            .ok_or(EncoderHeaderError::Incomplete)?;
            write_frame_size_with_refs(&mut w, seq, refs, &pre_size, frame_size)?;
        }
    }
    if params.bru.is_some() && !seq_inter(seq)?.enable_bru {
        return Err(unsupported("use_bru without enable_bru"));
    }
    let bru_inactive = if seq_inter(seq)?.enable_bru && params.switch.is_none() {
        w.write_flag(params.bru.is_some())?; // use_bru
        if let Some(bru) = params.bru {
            if !params.show_frame {
                return Err(unsupported("use_bru without immediate_output_frame"));
            }
            if bru.bru_ref >= num_total_refs {
                return Err(unsupported("bru_ref out of range"));
            }
            w.write_bits(bru.bru_ref, ceil_log2(num_total_refs))?; // bru_ref
            w.write_flag(bru.inactive)?; // bru_inactive
            bru.inactive
        } else {
            false
        }
    } else {
        false
    };
    if bru_inactive {
        if params.use_ref_frame_mvs {
            return Err(unsupported("use_ref_frame_mvs with bru_inactive"));
        }
        let output = params.show_frame || params.implicit_output;
        write_film_grain_config(&mut w, seq, output, params.tx.film_grain)?;
        let bit_len = w.bit_len();
        return Ok((w.into_bytes(), bit_len));
    }
    if params.use_ref_frame_mvs && !seq_inter(seq)?.enable_ref_frame_mvs {
        return Err(unsupported(
            "use_ref_frame_mvs without enable_ref_frame_mvs",
        ));
    }
    if seq_inter(seq)?.enable_ref_frame_mvs && params.switch.is_none() {
        w.write_flag(params.use_ref_frame_mvs)?;
    }
    if params.use_ref_frame_mvs
        && num_total_refs > 1
        && seq.frame_sb_size(false) != SuperblockSize::Block64x64
    {
        w.write_flag(false)?; // tmvp_sample_step_minus_1
    }
    let tip_gate = seq_inter(seq)?.enable_tip && params.use_ref_frame_mvs && num_total_refs >= 2;
    if tip_gate {
        w.write_flag(params.tip_weight.is_some())?; // tip_frame_mode
    }
    if seq_inter(seq)?.enable_opfl_refine == REFINE_AUTO {
        match params.opfl_refine_type {
            1 => w.write_bits(1, 1)?, // opfl_refine_type = REFINE_SWITCHABLE
            refine @ (0 | 2) => {
                w.write_bits(0, 1)?; // opfl_refine_type
                w.write_flag(refine == 2)?; // REFINE_ALL or REFINE_NONE
            }
            _ => return Err(unsupported("opfl_refine_type")),
        }
    }
    if let (true, Some(weight)) = (tip_gate, params.tip_weight) {
        if seq_inter(seq)?.enable_tip_hole_fill {
            w.write_flag(params.tip_hole_fill)?; // allow_tip_hole_fill
        }
        write_tip_weight(&mut w, weight, weight_coded)?;
    }
    let coded_integer_mv =
        seq_sc(seq)?.seq_force_screen_content_tools == 2 && seq_sc(seq)?.seq_force_integer_mv == 2;
    if params.force_integer_mv && (!coded_integer_mv || params.high_precision_mv) {
        return Err(unsupported("force_integer_mv the sequence does not select"));
    }
    if seq_sc(seq)?.seq_force_screen_content_tools == 2 {
        w.write_flag(true)?; // allow_screen_content_tools
        if seq_sc(seq)?.seq_force_integer_mv == 2 {
            w.write_flag(params.force_integer_mv)?;
        }
    }
    let tx = params.tx;
    if tx.allow_intrabc && !tx.allow_local_intrabc {
        return Err(unsupported(
            "intra block copy without the local area in an inter frame",
        ));
    }
    let intrabc = IntrabcParams {
        allow_intrabc: tx.allow_intrabc,
        allow_global_intrabc: None,
        allow_local_intrabc: None,
        change_bvp_drl: (tx.allow_intrabc && seq_inter(seq)?.allow_frame_max_bvp_drl_bits)
            .then_some(false),
        max_bvp_drl_bits_minus_1: None,
    };
    write_intrabc_params(
        &mut w,
        &intrabc,
        false,
        seq_inter(seq)?.allow_frame_max_bvp_drl_bits,
    )?;
    if !params.force_integer_mv {
        w.write_flag(!params.high_precision_mv)?; // use_qtr_precision_mv
    }
    if params.high_precision_mv {
        w.write_flag(true)?; // allow_high_precision_mv
    }
    w.write_flag(params.switchable_interp_filter)?; // is_filter_switchable
    if !params.switchable_interp_filter {
        w.write_bits(EIGHTTAP, 2)?; // interpolation_filter
    }
    let modes = seq_inter(seq)?.seq_enabled_motion_modes;
    if !seq_inter(seq)?.seq_frame_motion_modes_present_flag && modes.contains(&true) {
        return Err(unsupported("motion modes every frame enables"));
    }
    let warp = params.warp && modes[DELTAWARP];
    if params.warp && !warp {
        return Err(unsupported("warped motion the sequence does not enable"));
    }
    for (mode, _) in modes
        .iter()
        .enumerate()
        .skip(INTERINTRA)
        .filter(|&(_, &on)| on)
    {
        w.write_flag(mode == INTERINTRA || warp)?; // frame_enabled_motion_modes[mode]
    }
    w.write_flag(tx.disable_cdf_update)?;
    check_tx_params(params.base_q_idx, tx)?;
    write_quant_and_filters(
        &mut w,
        seq,
        (params.base_q_idx, params.tiles, tx, frame_size),
        &params.filters,
        (false, params.switch.is_some(), lr_refs, coded_map),
    )?;
    if params.base_q_idx > 0 {
        w.write_flag(tx.tx_mode == TxMode::Select)?; // tx_mode_select
    }
    w.write_flag(params.reference_select)?;
    if params.switch.is_none() {
        w.write_flag(params.skip_mode_present)?;
    }
    if seq_inter(seq)?.enable_bawp {
        w.write_flag(true)?; // allow_bawp
    }
    if warp {
        w.write_flag(true)?; // allow_warpmv_mode
    }
    w.write_bits(u32::from(tx.reduced_tx_set), 2)?;
    write_global_motion(&mut w, seq, params, (num_total_refs, gm))?;
    let output = params.show_frame || params.implicit_output;
    write_film_grain_config(&mut w, seq, output, tx.film_grain)?;
    let bit_len = w.bit_len();
    Ok((w.into_bytes(), bit_len))
}

/// The [`GmBase`] of the fewest `global_motion_params()` bits over the
/// references `ref_frame_idx` of the § 7.23 state `refs`: `our_ref =
/// NumTotalRefs`, and with `global_motion_predict` also each `our_ref` and
/// `their_ref` that § 6.17.9.1 allows. Ties keep the earlier base.
fn cheapest_gm_base(
    seq: &SequenceHeader,
    refs: &FrameReferenceStateView<'_>,
    params: &InterFrameParams,
    num_total_refs: u32,
    ref_frame_idx: &[u32],
) -> Result<GmBase, EncoderHeaderError> {
    let slots = &ref_frame_idx[..ref_frame_idx.len().min(num_total_refs as usize)];
    let hint = |slot: u32| refs.ref_order_hint?.get(slot as usize).copied();
    let predict =
        |base: ([i32; 6], i32)| -> splot_core::tile::InlineVec<Option<[i32; 6]>, REFS_PER_FRAME> {
            let mut out = splot_core::tile::InlineVec::empty(None);
            out.extend_within(
                slots
                    .iter()
                    .map(|&slot| base_prediction(params.order_hint, hint(slot)?, base)),
            );
            out
        };
    let default = GmBase {
        our_ref: num_total_refs,
        their_ref: None,
        predictions: predict((DEFAULT_WARP_PARAMS, 1)),
    };
    if !params.global_motion_predict || params.global_motion.iter().all(Option::is_none) {
        return Ok(default);
    }
    let mut bases = vec![default];
    for (our_ref, &slot) in (0u32..).zip(slots) {
        let Some(our_hint) = hint(slot).and_then(|h| i32::try_from(h).ok()) else {
            continue;
        };
        let index = slot as usize;
        let saved = refs.ref_num_total_refs.and_then(|counts| counts.get(index));
        let Some(&count @ 0..=7) = saved else {
            continue;
        };
        if count == 0 {
            bases.push(GmBase {
                our_ref,
                their_ref: None,
                predictions: predict((DEFAULT_WARP_PARAMS, 1)),
            });
            continue;
        }
        let saved_hints = refs
            .saved_global_motion_order_hints
            .and_then(|h| h.get(index));
        let saved_params = refs.saved_global_motion_params.and_then(|p| p.get(index));
        let (Some(saved_hints), Some(saved_params)) = (saved_hints, saved_params) else {
            continue;
        };
        for their_ref in 0..count {
            let their = their_ref as usize;
            let Ok(saved_hint) = i32::try_from(saved_hints[their]) else {
                continue;
            };
            bases.push(GmBase {
                our_ref,
                their_ref: Some((their_ref, count)),
                predictions: predict((
                    saved_params[their],
                    get_relative_dist(our_hint, saved_hint),
                )),
            });
        }
    }
    let mut best: Option<(u64, GmBase)> = None;
    for base in bases {
        let mut w = BitWriter::new();
        write_global_motion(&mut w, seq, params, (num_total_refs, &base))?;
        if best.as_ref().is_none_or(|(bits, _)| w.bit_len() < *bits) {
            best = Some((w.bit_len(), base));
        }
    }
    best.map(|(_, base)| base)
        .ok_or(EncoderHeaderError::Incomplete)
}

/// Writes `global_motion_params()` (§ 5.18.9.1) of `params` over a map of
/// `num_total_refs` references with the base `gm`, whose `predictions` are
/// `None` for a reference that reads no model.
fn write_global_motion(
    w: &mut BitWriter,
    seq: &SequenceHeader,
    params: &InterFrameParams,
    (num_total_refs, gm): (u32, &GmBase),
) -> Result<(), EncoderHeaderError> {
    let predictions = &gm.predictions;
    let used = params.global_motion.iter().any(Option::is_some);
    if !seq_inter(seq)?.enable_global_motion {
        return if used {
            Err(unsupported("global motion without enable_global_motion"))
        } else {
            Ok(())
        };
    }
    w.write_flag(used)?; // use_global_motion
    if !used {
        return Ok(());
    }
    if params.switch.is_none() {
        w.write_ns(gm.our_ref, num_total_refs + 1)?; // our_ref
    }
    if let Some((their_ref, count)) = gm.their_ref {
        w.write_ns(their_ref, count)?;
    }
    for (index, &model) in params.global_motion.iter().enumerate() {
        let Some(&Some(prev)) = predictions.get(index) else {
            if model.is_some() {
                return Err(unsupported("global motion of a reference that reads none"));
            }
            continue;
        };
        w.write_flag(model.is_some())?; // is_global
        let Some(model) = model else {
            continue;
        };
        let rotzoom = model[3].checked_neg() == Some(model[4]) && model[5] == model[2];
        w.write_flag(rotzoom)?; // is_rot_zoom
        let coded: &[usize] = if rotzoom {
            &[2, 3, 0, 1]
        } else {
            &[2, 3, 4, 5, 0, 1]
        };
        for &idx in coded {
            write_global_param(w, idx, prev[idx], model[idx])?;
        }
    }
    Ok(())
}

/// Builds the `INTRA_ONLY_FRAME` header (§ 5.18.2 `frame_is_inter = 0`) of
/// `params` in its tile-group OBU type, parsed with `refs`: its
/// `order_hint`, `show_frame` and `refresh_frame_flags`, then the key-frame
/// tail of `base_q_idx`, `tiles`, `filters` and `tx`. An intra frame codes
/// `PRIMARY_REF_NONE` and no references; the slots it does not refresh keep
/// their frames for later frames.
///
/// # Errors
/// Returns [`EncoderHeaderError`] for a single-picture view, a zero or
/// too-wide `base_q_idx`, `filters` or `tx` the sequence cannot carry, or bits
/// that do not parse to a complete intra header with `refs`.
pub fn build_intra_only_frame_header(
    seq: &SequenceHeader,
    refs: &FrameReferenceStateView<'_>,
    params: &InterFrameParams,
) -> Result<EncodedFrameHeader, EncoderHeaderError> {
    if seq.general.single_picture_header_flag {
        return Err(EncoderHeaderError::SinglePictureView);
    }
    let (frame_size, override_size) = resolved_frame_size(seq, params.tx.frame_size)?;
    let mut w = BitWriter::with_capacity(64);
    write_mfh_reference(&mut w, seq, params.tx.multi_frame_header)?;
    w.write_flag(false)?; // frame_is_inter
    w.write_flag(params.show_frame)?; // immediate_output_frame
    write_implicit_output(&mut w, seq, params)?;
    w.write_flag(override_size)?; // frame_size_override_flag
    let order_hint_mask = (1u32 << u32::from(seq_inter(seq)?.order_hint_bits)) - 1;
    w.write_bits(
        params.order_hint & order_hint_mask,
        u32::from(seq_inter(seq)?.order_hint_bits),
    )?;
    write_refresh_frame_flags(&mut w, seq, params.refresh_frame_flags)?;
    let obu_type = params.tile_group_type();
    intra_header_from_head(
        seq,
        refs,
        params,
        w,
        (obu_type, FrameType::IntraOnly),
        (frame_size, override_size),
    )
}

/// Builds the `OBU_OPEN_LOOP_KEY` header (§ 5.18.2) of the hidden key frame
/// `params`, parsed with `refs`: its `long_term_id_plus_1`, no
/// `ref_long_term_id`, `implicit_output_frame`, `order_hint` and
/// `refresh_frame_flags`, then the key-frame tail of `base_q_idx`, `tiles`,
/// `filters` and `tx`. `immediate_output_frame` is `0` (§ 5.18.2); the slots
/// that it does not refresh keep their frames for the leading frames.
///
/// # Errors
/// Returns [`EncoderHeaderError`] for a single-picture view, a shown frame, a
/// leading frame, a `long_term_id_plus_1` or `refresh_frame_flags` the
/// sequence cannot code, a zero or too-wide `base_q_idx`, `filters` or `tx`
/// the sequence cannot carry, or bits that do not parse to a complete key
/// header with `refs`.
pub fn build_open_loop_key_frame_header(
    seq: &SequenceHeader,
    refs: &FrameReferenceStateView<'_>,
    params: &InterFrameParams,
) -> Result<EncodedFrameHeader, EncoderHeaderError> {
    if seq.general.single_picture_header_flag {
        return Err(EncoderHeaderError::SinglePictureView);
    }
    if params.show_frame || params.leading {
        return Err(unsupported("a shown or leading open-loop key frame"));
    }
    let bits = u32::from(seq_inter(seq)?.long_term_frame_id_bits);
    if params.tx.long_term_id_plus_1 >> bits != 0 {
        return Err(unsupported("long_term_id_plus_1"));
    }
    let (frame_size, override_size) = resolved_frame_size(seq, params.tx.frame_size)?;
    let mut w = BitWriter::with_capacity(64);
    write_mfh_reference(&mut w, seq, params.tx.multi_frame_header)?;
    w.write_bits(params.tx.long_term_id_plus_1, bits)?;
    if bits != 0 {
        w.write_bits(0, 3)?; // num_key_ref_frames
    }
    write_implicit_output(&mut w, seq, params)?;
    w.write_flag(override_size)?; // frame_size_override_flag
    let order_hint_mask = (1u32 << u32::from(seq_inter(seq)?.order_hint_bits)) - 1;
    w.write_bits(
        params.order_hint & order_hint_mask,
        u32::from(seq_inter(seq)?.order_hint_bits),
    )?;
    let flags = params.refresh_frame_flags;
    if flags == 0 || flags >> u32::from(seq_inter(seq)?.num_ref_frames) != 0 {
        return Err(unsupported("refresh_frame_flags of an open-loop key frame"));
    }
    if seq_inter(seq)?.enable_short_refresh_frame_flags {
        if flags.count_ones() > 1 {
            return Err(unsupported(
                "short refresh_frame_flags of more than one slot",
            ));
        }
        w.write_bits(
            flags.trailing_zeros(),
            ceil_log2(u32::from(seq_inter(seq)?.num_ref_frames)),
        )?; // frame_to_refresh
    } else {
        w.write_bits(flags, u32::from(seq_inter(seq)?.num_ref_frames))?;
    }
    let kind = (ObuType::OpenLoopKey, FrameType::Key);
    intra_header_from_head(seq, refs, params, w, kind, (frame_size, override_size))
}

/// Completes the intra header whose bits up to `refresh_frame_flags` are in
/// `w` with the key-frame tail of `params`, and parses it with `refs` as a
/// frame of `obu_type` that must be `frame_type`.
fn intra_header_from_head(
    seq: &SequenceHeader,
    refs: &FrameReferenceStateView<'_>,
    params: &InterFrameParams,
    mut w: BitWriter,
    (obu_type, frame_type): (ObuType, FrameType),
    size: (FrameSize, bool),
) -> Result<EncodedFrameHeader, EncoderHeaderError> {
    let output = params.show_frame || params.implicit_output;
    let tail = (params.base_q_idx, params.tiles, output);
    write_intra_frame_tail(&mut w, seq, tail, &params.filters, params.tx, size)?;
    let bytes = w.into_bytes();
    parse_encoded_header(seq, refs, params, obu_type, bytes, |core| {
        core.status == FrameHeaderParseStatus::IntraHeaderComplete
            && core.frame_type == Some(frame_type)
    })
}

/// Serializes the tile-group OBUs of `header`, of its OBU type, that carry the
/// `tiles` of the frame in `tile_groups` tile groups (see
/// [`tile_group_ranges`]): the first codes `is_first_tile_group` and the
/// recorded header bits, each codes its § 5.19 structure and tiles.
///
/// # Errors
/// Returns [`EncoderHeaderError`] if the header has no tile info, a tile is empty
/// or too long for `TileSizeBytes`, the tile count differs from the header, or
/// the OBU does not serialize.
#[cfg(test)]
pub fn encode_inter_frame_obu(
    header: &EncodedFrameHeader,
    tiles: &[&[u8]],
    tile_groups: u32,
) -> Result<Vec<u8>, EncoderHeaderError> {
    encode_inter_frame_obu_with_bru(header, tiles, tile_groups, None)
}

/// Serializes the tile-group OBUs of `header`, supporting `use_bru == 1` frames
/// (§ 5.19):
/// - When `bru_inactive == 1`, `tiles` and `bru_tile_active` must be empty and
///   a single trailing-bits-only tile group OBU is emitted.
/// - When `use_bru == 1` and `bru_inactive == 0`, `bru_tile_active` must supply
///   one flag per tile in raster order.
/// - When `use_bru == 0`, `bru_tile_active` must be `None`.
///
/// # Errors
/// Returns [`EncoderHeaderError`] on invalid layer id, mismatched BRU flags or
/// tile counts, or OBU serialization failure.
pub fn encode_inter_frame_obu_with_bru(
    header: &EncodedFrameHeader,
    tiles: &[&[u8]],
    tile_groups: u32,
    bru_tile_active: Option<&[bool]>,
) -> Result<Vec<u8>, EncoderHeaderError> {
    let obu = checked_obu_header(
        header.core.obu_type,
        header.xlayer,
        header.mlayer,
        header.tlayer,
    )?;
    let bru_inactive = header
        .core
        .inter
        .as_ref()
        .is_some_and(|inter| inter.bru_inactive == Some(true));
    if bru_inactive {
        if !tiles.is_empty() || bru_tile_active.is_some_and(|flags| !flags.is_empty()) {
            return Err(unsupported("tiles on a bru_inactive frame"));
        }
        return encode_recorded_header_obu(header, true);
    }
    let use_bru = header
        .core
        .inter
        .as_ref()
        .is_some_and(|inter| inter.use_bru == Some(true));
    if use_bru {
        let Some(actives) = bru_tile_active else {
            return Err(unsupported("missing bru_tile_active flags for BRU frame"));
        };
        if actives.len() != tiles.len() {
            return Err(unsupported(
                "bru_tile_active length differs from tile count",
            ));
        }
    } else if bru_tile_active.is_some() {
        return Err(unsupported("bru_tile_active flags without use_bru"));
    }
    write_tile_groups_with_bru(
        &header.core,
        obu,
        (tiles, tile_groups, bru_tile_active),
        |structure, tiles, group_actives| {
            let mut payload = BitWriter::with_capacity(
                header.bits.num_frame_header_bits().div_ceil(8) as usize + 16,
            );
            payload.write_flag(true)?; // is_first_tile_group
            header.bits.write_to(&mut payload)?;
            write_group_tiles(&mut payload, &header.core, structure, tiles, group_actives)?;
            Ok(payload.into_bytes())
        },
    )
}

/// The `(tg_start, tg_end)` of each tile group when `num_tiles` tiles in
/// raster order split into `tile_groups` groups of consecutive tiles
/// (§ 5.19): the count clamps to `1..=num_tiles`, and group `g` starts at
/// tile `g * num_tiles / tile_groups`, so the group sizes differ by at most 1.
#[must_use]
pub fn tile_group_ranges(num_tiles: u32, tile_groups: u32) -> Vec<(u32, u32)> {
    let groups = tile_groups.clamp(1, num_tiles.max(1));
    (0..groups)
        .map(|g| {
            let end = (g + 1) * num_tiles / groups;
            (g * num_tiles / groups, end.saturating_sub(1))
        })
        .collect()
}

/// The tile group OBUs of type `obu_type` of the frame `core`, with its
/// `tiles` in the groups of [`tile_group_ranges`]. `first` writes the
/// payload of the first group from its structure and tiles; each later group
/// codes `is_first_tile_group = 0` and `frame_header_present_flag = 0`
/// (§ 5.19), so the frame header stays in the first group alone.
pub(super) fn write_tile_groups(
    core: &FrameHeaderCore,
    obu: ObuHeader,
    (tiles, tile_groups): (&[&[u8]], u32),
    first: impl FnOnce(&TileGroupStructure, &[&[u8]]) -> Result<Vec<u8>, EncoderHeaderError>,
) -> Result<Vec<u8>, EncoderHeaderError> {
    write_tile_groups_with_bru(core, obu, (tiles, tile_groups, None), |s, t, _| first(s, t))
}

fn write_tile_groups_with_bru(
    core: &FrameHeaderCore,
    obu: ObuHeader,
    (tiles, tile_groups, bru_tile_active): (&[&[u8]], u32, Option<&[bool]>),
    first: impl FnOnce(
        &TileGroupStructure,
        &[&[u8]],
        Option<&[bool]>,
    ) -> Result<Vec<u8>, EncoderHeaderError>,
) -> Result<Vec<u8>, EncoderHeaderError> {
    let num_tiles = tiles.len() as u32;
    let ranges = tile_group_ranges(num_tiles, tile_groups);
    let mut first = Some(first);
    let mut w = BitWriter::new();
    for &(tg_start, tg_end) in &ranges {
        let structure = TileGroupStructure {
            tile_start_and_end_present_flag: ranges.len() > 1,
            tg_start,
            tg_end,
            ..TileGroupStructure::whole_frame(num_tiles)
        };
        let range = tg_start as usize..=tg_end as usize;
        let group = tiles
            .get(range.clone())
            .ok_or(EncoderHeaderError::Incomplete)?;
        let group_actives = bru_tile_active
            .map(|actives| actives.get(range).ok_or(EncoderHeaderError::Incomplete))
            .transpose()?;
        let payload = if let Some(first) = first.take() {
            first(&structure, group, group_actives)?
        } else {
            let mut payload = BitWriter::new();
            payload.write_flag(false)?; // is_first_tile_group
            payload.write_flag(false)?; // frame_header_present_flag
            write_group_tiles(&mut payload, core, &structure, group, group_actives)?;
            payload.into_bytes()
        };
        write_annexb_obu(&mut w, &obu, &payload)?;
    }
    Ok(w.into_bytes())
}

/// Writes the § 5.19 structure of `structure` and the § 5.20.1 framing of
/// its `tiles` with the tile info of `core`.
fn write_group_tiles(
    payload: &mut BitWriter,
    core: &FrameHeaderCore,
    structure: &TileGroupStructure,
    tiles: &[&[u8]],
    bru_tile_active: Option<&[bool]>,
) -> Result<(), EncoderHeaderError> {
    let tile_info = core
        .tile_info
        .as_ref()
        .ok_or(EncoderHeaderError::Incomplete)?;
    let layout = TileGroupLayout::from(tile_info);
    write_tile_group_structure_with_bru(payload, structure, layout, bru_tile_active)?;
    write_tile_group_payload(
        payload,
        &tile_framing(core, tiles),
        tiles,
        tile_info.tile_size_bytes.unwrap_or(1),
        false,
    )?;
    Ok(())
}

/// Builds the `OBU_REGULAR_TIP` header of a `TIP_FRAME_AS_OUTPUT` frame
/// (§ 5.18.2) over the reference map `ref_frame_idx` for `seq` and the
/// § 7.23 reference state `refs`: the `order_hint`, `refresh_frame_flags`,
/// `show_frame` and `tip_weight` of `params`, `PRIMARY_REF_NONE`,
/// `use_ref_frame_mvs = 1`, the `tip_global_mv` and `tip_filter` of
/// `params`, `quantization_params()` at `base_q_idx` with
/// `enable_tip_explicit_qp`, TIP deblocking with a one-tile `tile_info()`
/// when `tip_deblocking`, and the `film_grain_config()` of
/// `params.tx.film_grain`.
///
/// # Errors
/// Returns [`EncoderHeaderError`] for a sequence without TIP output, the
/// tools the header does not write, a missing `tip_weight`, a
/// `tip_global_mv` component outside `-15..=15`, a `tip_filter` other than
/// sharp, regular or smooth, `tip_deblocking` without `enable_df_sub_pu` or
/// with tiles, a `grain_seed` in a sequence without film grain or in a frame
/// that is not shown ([`WriteError::NonCanonicalFrameHeader`]), or bits that
/// do not parse to a complete TIP output header with `refs`.
pub fn build_tip_output_frame_header(
    seq: &SequenceHeader,
    refs: &FrameReferenceStateView<'_>,
    params: &InterFrameParams,
    ref_frame_idx: &[u32],
) -> Result<EncodedFrameHeader, EncoderHeaderError> {
    let Some(inter) = seq.inter.as_ref() else {
        return Err(EncoderHeaderError::Incomplete);
    };
    let num_total_refs = ref_frame_idx.len();
    if seq.general.single_picture_header_flag {
        return Err(EncoderHeaderError::SinglePictureView);
    }
    if !inter.enable_tip_output || !inter.enable_ref_frame_mvs || num_total_refs < 2 {
        return Err(unsupported(
            "TIP output without TIP, reference MVs or two references",
        ));
    }
    let mv = params.tip_global_mv;
    if mv.row.unsigned_abs() > 15 || mv.col.unsigned_abs() > 15 {
        return Err(unsupported("TipGlobalMv outside -15..=15"));
    }
    let tip_regular = match params.tip_filter {
        None | Some(InterpolationFilter::EighttapSharp) => None,
        Some(InterpolationFilter::Eighttap) => Some(true),
        Some(InterpolationFilter::EighttapSmooth) => Some(false),
        Some(_) => return Err(unsupported("TipInterpFilter")),
    };
    if params.tip_deblocking
        && (!seq_inter(seq)?.enable_df_sub_pu || params.tiles != FrameTiles::default())
    {
        return Err(unsupported(
            "TIP deblocking without enable_df_sub_pu or in tiles",
        ));
    }
    let weight = params
        .tip_weight
        .ok_or(unsupported("tip_global_wtd_index"))?;
    let (frame_size, override_size) = resolved_frame_size(seq, params.tx.frame_size)?;
    let mut w = BitWriter::with_capacity(64);
    write_mfh_reference(&mut w, seq, params.tx.multi_frame_header)?;
    w.write_flag(params.show_frame)?; // immediate_output_frame
    write_implicit_output(&mut w, seq, params)?;
    w.write_flag(override_size)?; // frame_size_override_flag
    let order_hint_mask = (1u32 << u32::from(seq_inter(seq)?.order_hint_bits)) - 1;
    w.write_bits(
        params.order_hint & order_hint_mask,
        u32::from(seq_inter(seq)?.order_hint_bits),
    )?;
    w.write_flag(true)?; // signal_primary_ref_frame
    w.write_bits(PRIMARY_REF_NONE, 3)?; // primary_ref_frame
    write_refresh_frame_flags(&mut w, seq, params.refresh_frame_flags)?;
    write_explicit_ref_map(&mut w, seq, None, true)?;
    if override_size {
        let pre_size = derive_pre_size_implicit_refs(
            seq,
            refs,
            params.order_hint,
            params.mlayer,
            params.tlayer,
        )
        .ok_or(EncoderHeaderError::Incomplete)?;
        write_frame_size_with_refs(&mut w, seq, refs, &pre_size, frame_size)?;
    }
    w.write_flag(true)?; // use_ref_frame_mvs
    if seq.frame_sb_size(false) != SuperblockSize::Block64x64 {
        w.write_flag(false)?; // tmvp_sample_step_minus_1
    }
    if inter.enable_tip_hole_fill {
        w.write_flag(params.tip_hole_fill)?; // allow_tip_hole_fill
    }
    let weight_coded = tip_weight_coded(seq, refs, (ref_frame_idx, params.order_hint), true, 0);
    write_tip_weight(&mut w, weight, weight_coded.unwrap_or(true))?;
    w.write_flag(mv == TipGlobalMv::default())?; // tip_mv_zero
    if mv != TipGlobalMv::default() {
        w.write_bits(mv.row.unsigned_abs(), 4)?; // tip_mv_row
        w.write_bits(mv.col.unsigned_abs(), 4)?; // tip_mv_col
        for value in [mv.row, mv.col].into_iter().filter(|&value| value != 0) {
            w.write_flag(value < 0)?; // tip_mv_row_sign, tip_mv_col_sign
        }
    }
    w.write_flag(tip_regular.is_none())?; // tip_sharp
    if let Some(regular) = tip_regular {
        w.write_flag(regular)?; // tip_regular
    }
    if inter.enable_tip_explicit_qp {
        let plane = plane_quantization(seq, params.base_q_idx, params.tx);
        let equal_ac_dc_q = seq
            .transform_quant_entropy
            .as_ref()
            .ok_or(EncoderHeaderError::Incomplete)?
            .equal_ac_dc_q;
        let dc = |ac| if equal_ac_dc_q { ac } else { 0 };
        let quant = QuantizationParams {
            delta_q_y_dc: 0,
            delta_q_u_dc: dc(plane.delta_q_u_ac),
            delta_q_v_dc: dc(plane.delta_q_v_ac),
            ..plane
        };
        write_quantization_params(&mut w, &quant, seq, true)?;
    }
    if seq_inter(seq)?.enable_df_sub_pu {
        w.write_flag(params.tip_deblocking)?; // allow_df_sub_pu
        if params.tip_deblocking {
            w.write_flag(true)?; // apply_deblocking_filter_tip
            write_encoder_tile_info(&mut w, seq, &params.tiles, false, frame_size)?;
        }
    }
    let output = params.show_frame || params.implicit_output;
    write_film_grain_config(&mut w, seq, output, params.tx.film_grain)?;
    let bit_len = w.bit_len();
    w.write_trailing_bits(8 - bit_len % 8)?;
    let bytes = w.into_bytes();
    let obu_type = if params.leading {
        ObuType::LeadingTip
    } else {
        ObuType::RegularTip
    };
    parse_encoded_header(seq, refs, params, obu_type, bytes, |core| {
        core.status == FrameHeaderParseStatus::InterHeaderComplete
            && core.consumed_bits == bit_len
            && core
                .inter
                .as_ref()
                .is_some_and(|inter| inter.tip_frame_mode == Some(TipFrameMode::AsOutput))
    })
}

/// Serializes a frame-header-only OBU (`OBU_REGULAR_TIP`, `OBU_LEADING_TIP`,
/// `OBU_BRIDGE_FRAME`, or a `bru_inactive` tile group): optional
/// `is_first_tile_group = 1`, the recorded header bits, and `trailing_bits()`.
pub(super) fn encode_recorded_header_obu(
    header: &EncodedFrameHeader,
    include_first_tile_group: bool,
) -> Result<Vec<u8>, EncoderHeaderError> {
    let obu = checked_obu_header(
        header.core.obu_type,
        header.xlayer,
        header.mlayer,
        header.tlayer,
    )?;
    let mut payload =
        BitWriter::with_capacity(header.bits.num_frame_header_bits().div_ceil(8) as usize + 2);
    if include_first_tile_group {
        payload.write_flag(true)?; // is_first_tile_group
    }
    header.bits.write_to(&mut payload)?;
    payload.write_trailing_bits(8 - payload.bit_len() % 8)?;
    let bytes = payload.into_bytes();
    let mut w = BitWriter::with_capacity(bytes.len() + 7);
    write_annexb_obu(&mut w, &obu, &bytes)?;
    Ok(w.into_bytes())
}

/// Serializes the TIP OBU of `header`, of its OBU type: the recorded header
/// bits and `trailing_bits()`.
///
/// # Errors
/// Returns [`EncoderHeaderError`] if the OBU does not serialize.
pub fn encode_tip_output_frame_obu(
    header: &EncodedFrameHeader,
) -> Result<Vec<u8>, EncoderHeaderError> {
    encode_recorded_header_obu(header, false)
}

/// Layer placement `(obu_xlayer_id, obu_mlayer_id, obu_tlayer_id)` of a coded
/// OBU (§ 5.2.2, § 6.2.2).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ObuLayerScope {
    /// Extended layer id (`obu_xlayer_id`, `0..=30`).
    pub xlayer: ExtendedLayerId,
    /// Embedded layer id (`obu_mlayer_id`, `0..=7`).
    pub mlayer: EmbeddedLayerId,
    /// Temporal layer id (`obu_tlayer_id`, `0..=3`).
    pub tlayer: TemporalLayerId,
}

/// Layer and framing options for [`encode_show_existing_frame_obu_in_xlayer`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ShowExistingFrameOptions {
    /// Whether the frame references `cur_mfh_id = 1` (§ 5.18.2).
    pub multi_frame_header: bool,
    /// Whether to emit `OBU_LEADING_SEF` instead of `OBU_REGULAR_SEF`.
    pub leading: bool,
    /// Extended layer id (`obu_xlayer_id`, `0..=30`, § 5.2.2).
    pub xlayer: ExtendedLayerId,
    /// Temporal layer id (`obu_tlayer_id`, § 5.2.2).
    pub tlayer: TemporalLayerId,
}

/// Persistence, suffix flag, and layer placement of an `OBU_METADATA_SHORT`
/// (§ 5.17.2, § 6.16.3, § 7.3.3).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MetadataObuScope {
    /// `muh_persistence_idc` (§ 6.16.3): `0` global, `2` current frame.
    pub persistence_idc: u8,
    /// Extended layer id (`obu_xlayer_id`, `0..=30`, § 5.2.2).
    pub xlayer: ExtendedLayerId,
    /// Embedded layer id (`obu_mlayer_id`, `0..=7`).
    pub mlayer: EmbeddedLayerId,
    /// Temporal layer id (`obu_tlayer_id`, `0..=3`).
    pub tlayer: TemporalLayerId,
    /// Whether the OBU is a suffix metadata unit (`metadata_is_suffix`).
    pub is_suffix: bool,
}

/// Serializes an `OBU_REGULAR_SEF` OBU, or an `OBU_LEADING_SEF` when
/// `leading`, on extended layer 0 that shows reference slot
/// `frame_to_show_map_idx` (§ 5.18.2) with the `film_grain_config()` of
/// `film_grain` (see [`KeyFrameTxParams::film_grain`]): with
/// `derive_sef_order_hint = 1`, or with `sef_order_hint` = the low
/// `OrderHintBits` of `order_hint` when it is given, in temporal layer
/// `tlayer`.
///
/// # Errors
/// Returns [`EncoderHeaderError`] for a slot outside the sequence's reference
/// slots, a sequence without a known `film_grain_params_present`, grain
/// parameters without film grain or with `fgm_id >= 8`, or bits that do not
/// parse to a complete show-existing frame. With `multi_frame_header` the
/// frame codes `cur_mfh_id = 1`.
#[cfg(test)]
pub fn encode_show_existing_frame_obu(
    seq: &SequenceHeader,
    frame_to_show_map_idx: u32,
    order_hint: Option<u32>,
    film_grain: Option<FrameFilmGrain>,
    (multi_frame_header, leading, tlayer): (bool, bool, TemporalLayerId),
) -> Result<Vec<u8>, EncoderHeaderError> {
    encode_show_existing_frame_obu_in_xlayer(
        seq,
        frame_to_show_map_idx,
        order_hint,
        film_grain,
        ShowExistingFrameOptions {
            multi_frame_header,
            leading,
            xlayer: ExtendedLayerId::BASE,
            tlayer,
        },
    )
}

/// Like [`encode_show_existing_frame_obu`], taking named framing and layer
/// options (`options.xlayer` in `0..=30`, § 5.2.2).
///
/// # Errors
/// Returns [`EncoderHeaderError`] if `options.xlayer` is outside `0..=30`, or
/// for any error of [`encode_show_existing_frame_obu`].
pub fn encode_show_existing_frame_obu_in_xlayer(
    seq: &SequenceHeader,
    frame_to_show_map_idx: u32,
    order_hint: Option<u32>,
    film_grain: Option<FrameFilmGrain>,
    options: ShowExistingFrameOptions,
) -> Result<Vec<u8>, EncoderHeaderError> {
    let ShowExistingFrameOptions {
        multi_frame_header,
        leading,
        xlayer,
        tlayer,
    } = options;
    if xlayer.get() > 30 {
        return Err(unsupported("extended layer id outside 0..=30"));
    }
    let obu_type = if leading {
        ObuType::LeadingSef
    } else {
        ObuType::RegularSef
    };
    if frame_to_show_map_idx >= u32::from(seq_inter(seq)?.num_ref_frames) {
        return Err(unsupported("frame_to_show_map_idx"));
    }
    if seq.general.single_picture_header_flag {
        return Err(unsupported(
            "show_existing_frame in a single-picture sequence",
        ));
    }
    seq.film_grain_params_present
        .ok_or(EncoderHeaderError::Incomplete)?;
    let mut w = BitWriter::new();
    write_mfh_reference(&mut w, seq, multi_frame_header)?;
    w.write_bits(
        frame_to_show_map_idx,
        ceil_log2(u32::from(seq_inter(seq)?.num_ref_frames)),
    )?;
    w.write_flag(order_hint.is_none())?; // derive_sef_order_hint
    if let Some(order_hint) = order_hint {
        w.write_bits(
            order_hint & ((1 << u32::from(seq_inter(seq)?.order_hint_bits)) - 1),
            u32::from(seq_inter(seq)?.order_hint_bits),
        )?; // sef_order_hint
    }
    write_film_grain_config(&mut w, seq, true, film_grain)?;
    w.write_trailing_bits(8 - w.bit_len() % 8)?;
    let payload = w.into_bytes();
    let mut obu = BitWriter::new();
    write_annexb_obu(
        &mut obu,
        &obu_header_in_layers(obu_type, xlayer, EmbeddedLayerId::BASE, tlayer),
        &payload,
    )?;
    Ok(obu.into_bytes())
}

/// Writes `tip_global_wtd_index` = `weight` where the frame codes it; a
/// frame that does not code it infers `0`.
fn write_tip_weight(w: &mut BitWriter, weight: u8, coded: bool) -> Result<(), EncoderHeaderError> {
    match (coded, weight) {
        (true, _) => Ok(w.write_bits(u32::from(weight), 3)?), // tip_global_wtd_index
        (false, 0) => Ok(()),
        (false, _) => Err(unsupported("a TIP weight the frame infers as 0")),
    }
}

/// The largest `num_*_points` of a scaling function (§ 6.17.10.2).
pub const MAX_FILM_GRAIN_POINTS: usize = 14;

/// Serializes an `OBU_FILM_GRAIN` (§ 5.14) that saves `model` in slot 0 of
/// temporal layer 0 for `chroma`; see [`encode_film_grain_slot_obu`].
///
/// # Errors
/// Returns [`EncoderHeaderError`] for a model that breaks the § 6.17.10.2
/// rules or that the OBU cannot code.
pub fn encode_film_grain_obu(
    chroma: ChromaFormatIdc,
    model: &FilmGrainModel,
    xlayer: ExtendedLayerId,
) -> Result<Vec<u8>, EncoderHeaderError> {
    encode_film_grain_slot_obu(
        chroma,
        0,
        ObuLayerScope {
            xlayer,
            ..ObuLayerScope::default()
        },
        model,
    )
}

/// Serializes an `OBU_FILM_GRAIN` (§ 5.14) that saves `model` in `slot`
/// (`0..MAX_FILM_GRAIN`) in `scope` for `chroma`. The § 6.17.10.2 conformance
/// rules of an encoder model are checked here: at most
/// [`MAX_FILM_GRAIN_POINTS`] points per scaling function with strictly
/// increasing values under 256, and 4:2:0 chroma points in both or neither of
/// Cb and Cr; the writer checks the syntax gates.
///
/// # Errors
/// Returns [`EncoderHeaderError`] for `scope.xlayer` outside `0..=30`, a
/// `slot` outside `0..MAX_FILM_GRAIN`, a model that breaks those rules, or one
/// that the OBU cannot code.
pub fn encode_film_grain_slot_obu(
    chroma: ChromaFormatIdc,
    slot: u8,
    scope: ObuLayerScope,
    model: &FilmGrainModel,
) -> Result<Vec<u8>, EncoderHeaderError> {
    let ObuLayerScope {
        xlayer,
        mlayer,
        tlayer,
    } = scope;
    if xlayer.get() > 30 {
        return Err(unsupported("extended layer id outside 0..=30"));
    }
    if usize::from(slot) >= MAX_FILM_GRAIN {
        return Err(unsupported("fgm_id"));
    }
    let conforms = |points: &[FilmGrainScalingPoint]| {
        points.len() <= MAX_FILM_GRAIN_POINTS
            && points.last().is_none_or(|point| point.value < 256)
            && points.windows(2).all(|pair| pair[0].value < pair[1].value)
    };
    if ![&model.point_y, &model.point_cb, &model.point_cr]
        .iter()
        .all(|points| conforms(points))
        || (chroma.is_monochrome()
            && (!model.point_cb.is_empty()
                || !model.point_cr.is_empty()
                || model.chroma_scaling_from_luma))
        || (chroma == ChromaFormatIdc::Yuv420
            && model.point_cb.is_empty() != model.point_cr.is_empty())
    {
        return Err(unsupported("film grain scaling points"));
    }
    let (sub_x, sub_y) = chroma.subsampling();
    let obu = FilmGrainObu {
        update_flags: 1u8 << slot,
        chroma_idc: chroma.get().into(),
        sub_x,
        sub_y,
        monochrome: chroma.is_monochrome(),
        models: vec![FilmGrainSlotUpdate {
            slot,
            model: model.clone(),
        }],
    };
    annexb_obu(
        (ObuType::FilmGrain, xlayer, mlayer, tlayer),
        &splot_core::obu::ParsedObu::FilmGrain(Box::new(obu)),
        &[],
    )
}

/// Serializes the `OBU_BUFFER_REMOVAL_TIMING` (§ 5.12) of the frame unit
/// in `(xlayer, tlayer)` with `br_ops_dependent_flag = 0` and `br_time`.
///
/// # Errors
/// Returns [`EncoderHeaderError`] for `xlayer` outside `0..=30` or a `br_time`
/// above 511, which `rg(4)` cannot code (§ 4.11.10).
pub fn encode_buffer_removal_timing_obu(
    br_time: u32,
    xlayer: ExtendedLayerId,
    tlayer: TemporalLayerId,
) -> Result<Vec<u8>, EncoderHeaderError> {
    if xlayer.get() > 30 {
        return Err(unsupported("extended layer id outside 0..=30"));
    }
    annexb_obu(
        (
            ObuType::BufferRemovalTiming,
            xlayer,
            EmbeddedLayerId::BASE,
            tlayer,
        ),
        &splot_core::obu::ParsedObu::BufferRemovalTiming(BufferRemovalTiming::ExtendedLayer {
            br_time,
        }),
        &[],
    )
}

/// Serializes an `OBU_QUANTIZATION_MATRIX` (§ 5.13, § 5.4.11) in `scope` for
/// `chroma`, enforcing the § 6.12 / § 6.17.6.2 plane-count and range rules and
/// emitting the § 5.4.11 copy, symmetry, and transpose flags when the matrices
/// permit them.
///
/// # Errors
/// Returns [`EncoderHeaderError`] if `scope.xlayer` is outside `0..=30`, `qm`
/// disagrees with `chroma` (`qm_chroma_info_present_flag != !monochrome`), has
/// a `qm_bit_map` outside `f(15)`, violates the § 5.13 / § 5.4.11 layout, or
/// contains a zero coefficient.
#[cold]
#[inline(never)]
pub fn encode_quantizer_matrix_obu(
    chroma: ChromaFormatIdc,
    scope: ObuLayerScope,
    qm: &QuantizerMatrixObu,
) -> Result<Vec<u8>, EncoderHeaderError> {
    let ObuLayerScope {
        xlayer,
        mlayer,
        tlayer,
    } = scope;
    if xlayer.get() > 30 {
        return Err(unsupported("extended layer id outside 0..=30"));
    }
    let want_chroma = !chroma.is_monochrome();
    let want_planes: u8 = if want_chroma { 3 } else { 1 };
    if qm.chroma_info_present != want_chroma || qm.num_planes != want_planes {
        return Err(WriteError::NonCanonicalQuantizationMatrix {
            what: "chroma_info_present",
        }
        .into());
    }
    if usize::from(qm.qm_bit_map) >= (1usize << NUM_CUSTOM_QMS) {
        return Err(WriteError::ValueTooWide {
            width_bits: NUM_CUSTOM_QMS as u32,
            value: u64::from(qm.qm_bit_map),
        }
        .into());
    }
    let mut payload = BitWriter::new();
    splot_core::write::write_quantizer_matrix_compact(&mut payload, qm)?;
    let nb_bits = 8 - (payload.bit_len() % 8);
    payload.write_trailing_bits(nb_bits)?;
    let mut w = BitWriter::new();
    write_annexb_obu(
        &mut w,
        &obu_header_in_layers(ObuType::QuantizationMatrix, xlayer, mlayer, tlayer),
        &payload.into_bytes(),
    )?;
    Ok(w.into_bytes())
}

/// Serializes the `OBU_CONTENT_INTERPRETATION` (§ 5.15) of `content` in
/// `xlayer`.
///
/// # Errors
/// Returns [`EncoderHeaderError`] for `xlayer` outside `0..=30` or content
/// the OBU cannot code.
pub fn encode_content_interpretation_obu(
    content: &ContentInterpretation,
    xlayer: ExtendedLayerId,
) -> Result<Vec<u8>, EncoderHeaderError> {
    if xlayer.get() > 30 {
        return Err(unsupported("extended layer id outside 0..=30"));
    }
    annexb_obu(
        (
            ObuType::ContentInterpretation,
            xlayer,
            EmbeddedLayerId::BASE,
            TemporalLayerId::BASE,
        ),
        &splot_core::obu::ParsedObu::ContentInterpretation(*content),
        &[],
    )
}

/// Serializes a local `OBU_LAYER_CONFIGURATION_RECORD` (§ 5.8.2, § 5.8.4,
/// § 5.8.8) on extended layer `xlayer` (`0..=30`) for `seq`:
/// `lcr_global_id = 0`, `lcr_local_id = seq_lcr_id`,
/// `lcr_seq_profile_tier_level_info(xlayer)` taken directly from
/// `seq.general`, no atlas id, and `lcr_xlayer_info(0, 0)` with
/// `lcr_embedded_layer_info` when `max_mlayer_id > 0` (same resolution as the
/// sequence header, `TEXTURE_LAYER`, `VIEW_UNSPECIFIED`, default dependency
/// map).
///
/// # Errors
/// Returns [`EncoderHeaderError`] if `seq` is a single-picture header, has
/// `seq_lcr_id == 0`, `xlayer` is global or outside `0..=30`, or the OBU does
/// not serialize.
#[cold]
#[inline(never)]
pub fn encode_local_lcr_obu(
    seq: &SequenceHeader,
    xlayer: ExtendedLayerId,
) -> Result<Vec<u8>, EncoderHeaderError> {
    let general = &seq.general;
    if general.single_picture_header_flag || general.seq_lcr_id.get() == 0 {
        return Err(WriteError::NonCanonicalLayerConfigRecord { what: "local_id" }.into());
    }
    if xlayer.get() > 30 {
        return Err(WriteError::NonCanonicalLayerConfigRecord {
            what: "xlayer_scope",
        }
        .into());
    }
    let max_m = general.max_mlayer_id.get();
    let embedded_layer_info = (max_m > 0).then(|| {
        let mlayer_map = u8::MAX >> (7 - max_m);
        let tlayer_map = (1u8 << (general.max_tlayer_id.get() + 1)) - 1;
        let layers = (0..=max_m)
            .map(|j| LcrEmbeddedLayer {
                mlayer_index: j,
                tlayer_map,
                atlas_segment_id: None,
                priority_order: None,
                rendering_method: None,
                layer_type: 0,
                auxiliary_type: None,
                view_type: 0,
                view_id: None,
                dependent_layer_map: (j > 0).then_some((1u32 << j) - 1),
                same_sh_max_resolution_flag: true,
                max_expected_width: None,
                max_expected_height: None,
            })
            .collect();
        LcrEmbeddedLayerInfo { mlayer_map, layers }
    });
    let record = LayerConfigurationRecord::Local(LcrLocalInfo {
        xlayer_id: xlayer.get(),
        global_id: 0,
        local_id: general.seq_lcr_id.get(),
        profile_tier_level_info_present: true,
        local_atlas_id_present: false,
        seq_ptl_info: Some(LcrSeqProfileTierLevelInfo {
            xlayer_id: xlayer.get(),
            seq_profile_idc: general.seq_profile_idc,
            max_level_idx: general.seq_level_idx.get(),
            tier_flag: matches!(general.seq_tier, Tier::High),
            max_mlayer_count: general.seq_max_mlayer_count.get(),
            reserved_2bits: 0,
        }),
        local_atlas_id: None,
        reserved_zero_3bits: 0,
        reserved_zero_5bits: 0,
        xlayer_info: LcrXlayerInfo {
            rep_info: None,
            purpose_id: None,
            color_info: None,
            embedded_layer_info,
            xlayer_atlas: None,
        },
    });
    annexb_obu(
        (
            ObuType::LayerConfigurationRecord,
            xlayer,
            EmbeddedLayerId::BASE,
            TemporalLayerId::BASE,
        ),
        &splot_core::obu::ParsedObu::LayerConfigurationRecord(Box::new(record)),
        &[],
    )
}

/// Serializes a local `OBU_OPERATING_POINT_SET` (§ 5.10, § 5.11) on extended
/// layer `xlayer` (`0..=30`) for `seq`: `ops_reset_flag = 1`, `ops_id = 0`,
/// `ops_cnt = (max_mlayer_id + 1) * (max_tlayer_id + 1)`, with PTL from
/// `seq.general` and operating points covering embedded layers `0..=m` and
/// temporal layers `0..=t`, with no intent, colour info, or decoder model.
///
/// # Errors
/// Returns [`EncoderHeaderError`] if `seq` is a single-picture header,
/// `xlayer` is global or outside `0..=30`, `seq` has more than 7 operating
/// points, or the OBU does not serialize.
#[cold]
#[inline(never)]
pub fn encode_local_ops_obu(
    seq: &SequenceHeader,
    xlayer: ExtendedLayerId,
) -> Result<Vec<u8>, EncoderHeaderError> {
    let general = &seq.general;
    if general.single_picture_header_flag {
        return Err(WriteError::NonCanonicalOperatingPointSet {
            what: "single_picture_header_flag",
        }
        .into());
    }
    if xlayer.get() > 30 {
        return Err(WriteError::NonCanonicalOperatingPointSet { what: "xlayer_id" }.into());
    }
    let max_m = general.max_mlayer_id.get();
    let max_t = general.max_tlayer_id.get();
    let ops_cnt = (max_m + 1).saturating_mul(max_t + 1);
    if ops_cnt > 7 {
        return Err(WriteError::NonCanonicalOperatingPointSet { what: "ops_cnt" }.into());
    }
    let mut payloads = Vec::with_capacity(usize::from(ops_cnt));
    for m in 0..=max_m {
        let ptl = OpsSeqProfileTierLevelInfo {
            target_xlayer_id: xlayer,
            seq_profile_idc: general.seq_profile_idc,
            level_idx: general.seq_level_idx.get(),
            tier_flag: matches!(general.seq_tier, Tier::High),
            mlayer_count: m + 1,
            reserved_2bits: 0,
        };
        let mlayer_map = u8::MAX >> (7 - m);
        let size_bytes = (26 + 4 * u32::from(m + 1)).div_ceil(8);
        for t in 0..=max_t {
            let index = payloads.len() as u8;
            let tlayer_mask = (1u8 << (t + 1)) - 1;
            payloads.push(OperatingPointPayload {
                index,
                declared_size_bytes: size_bytes,
                computed_size_bytes: size_bytes,
                op_intent: None,
                aggregate_info: None,
                color_info: None,
                decoder_model_info: None,
                initial_display_delay_minus_1: None,
                xlayer_map: None,
                xlayer_entries: vec![OpsXlayerEntry {
                    xlayer_id: xlayer,
                    ptl_info: Some(ptl.clone()),
                    mlayer: OpsMlayerSource::Explicit(OpsMlayerInfo {
                        mlayer_map,
                        tlayer_maps: (0..=m).map(|layer| (layer, tlayer_mask)).collect(),
                    }),
                }],
            });
        }
    }
    let ops = OperatingPointSet {
        xlayer_id: xlayer,
        reset_flag: true,
        ops_id: 0,
        ops_cnt,
        priority: Some(0),
        intent: Some(0),
        intent_present: false,
        ptl_present: true,
        color_info_present: false,
        mlayer_info_idc: None,
        local_reserved_2bits: Some(0),
        payloads,
    };
    annexb_obu(
        (
            ObuType::OperatingPointSet,
            xlayer,
            EmbeddedLayerId::BASE,
            TemporalLayerId::BASE,
        ),
        &splot_core::obu::ParsedObu::OperatingPointSet(Box::new(ops)),
        &[],
    )
}

/// Serializes a global (`obu_xlayer_id = GLOBAL_XLAYER_ID`) `SINGLE_ATLAS`
/// (`ats_atlas_segment_mode_idc = 2`, § 5.9, Table 6.11) `OBU_ATLAS_SEGMENT`
/// for `seq`: `atlas_segment_id = 0`, nominal canvas dimensions taken from
/// `seq.general.max_frame_width` and `max_frame_height`, and inferred segment
/// label id `0` (`ats_signaled_atlas_segment_ids_flag = 0`).
///
/// # Errors
/// Returns [`EncoderHeaderError`] if `seq` is a single-picture header or the
/// OBU does not serialize.
#[cold]
#[inline(never)]
pub fn encode_single_atlas_obu(seq: &SequenceHeader) -> Result<Vec<u8>, EncoderHeaderError> {
    let general = &seq.general;
    if general.single_picture_header_flag {
        return Err(WriteError::NonCanonicalAtlasSegment {
            what: "single_picture_header_flag",
        }
        .into());
    }
    let atlas = AtlasSegment {
        atlas_segment_id: 0,
        mode: AtlasSegmentMode::Single,
        num_segments: 1,
        mode_info: AtlasModeInfo::Single(AtlasSingleInfo {
            nominal_width_minus_1: general.max_frame_width.minus_1(),
            nominal_height_minus_1: general.max_frame_height.minus_1(),
        }),
        label: AtlasLabelSegmentInfo {
            signaled_atlas_segment_ids: false,
            segment_ids: vec![0],
        },
    };
    annexb_obu(
        (
            ObuType::AtlasSegment,
            GLOBAL_XLAYER_ID,
            EmbeddedLayerId::BASE,
            TemporalLayerId::BASE,
        ),
        &splot_core::obu::ParsedObu::AtlasSegment(Box::new(atlas)),
        &[],
    )
}

/// Serializes the `OBU_MULTI_FRAME_HEADER` (§ 5.7) in `xlayer` that frames
/// with [`KeyFrameTxParams::multi_frame_header`] refer to:
/// `mfh_id_minus_1 = 0` for sequence header `seq_header_id` (`0..MAX_SEQ_NUM`),
/// with no frame size, deblocking update or segmentation information.
///
/// # Errors
/// Returns [`EncoderHeaderError`] if `xlayer` is outside `0..=30`,
/// `seq_header_id` is `>= MAX_SEQ_NUM`, or the OBU does not serialize.
pub fn encode_multi_frame_header_obu(
    xlayer: ExtendedLayerId,
    seq_header_id: u8,
) -> Result<Vec<u8>, EncoderHeaderError> {
    if xlayer.get() > 30 {
        return Err(unsupported("extended layer id outside 0..=30"));
    }
    if u32::from(seq_header_id) >= MAX_SEQ_NUM {
        return Err(WriteError::NonCanonicalMultiFrameHeader {
            what: "mfh_seq_header_id",
        }
        .into());
    }
    annexb_obu(
        (
            ObuType::MultiFrameHeader,
            xlayer,
            EmbeddedLayerId::BASE,
            TemporalLayerId::BASE,
        ),
        &splot_core::obu::ParsedObu::MultiFrameHeader(Box::new(MultiFrameHeader {
            mfh_seq_header_id: u32::from(seq_header_id),
            mfh_id_minus_1: 0,
            mfh_frame_size: None,
            mfh_deblocking_filter_update: false,
            mfh_apply_deblocking_filter: [false; 4],
            mfh_seg_info_present_flag: false,
            mfh_ext_seg_flag: None,
            mfh_allow_seg_info_change: None,
            segment_info: None,
        })),
        &[],
    )
}

/// Serializes an `OBU_METADATA_SHORT` (§ 5.17.2) of `metadata_type` with
/// `muh_layer_idc = 1` (`LAYER_GLOBAL`) on layer 0 and `2` (`LAYER_CURRENT`)
/// on embedded layers above 0, using the persistence, suffix flag, and layer
/// placement in `scope` (§ 6.16.3, § 7.3.3). `passthrough` holds the bytes of
/// a T.35, ICC profile or user data payload (§ 5.17.4, § 5.17.9, § 5.17.13);
/// the unit is the payload rounded up to whole bytes.
///
/// # Errors
/// Returns [`EncoderHeaderError`] if `scope.xlayer` is outside `0..=30`,
/// `metadata_type` does not select `payload`, `passthrough` does not match
/// it, or the OBU does not serialize.
pub fn encode_metadata_obu(
    metadata_type: MetadataType,
    payload: MetadataPayload,
    passthrough: &[u8],
    scope: MetadataObuScope,
) -> Result<Vec<u8>, EncoderHeaderError> {
    let MetadataObuScope {
        persistence_idc: muh_persistence_idc,
        xlayer,
        mlayer,
        tlayer,
        is_suffix: metadata_is_suffix,
    } = scope;
    if xlayer.get() > 30 {
        return Err(unsupported("extended layer id outside 0..=30"));
    }
    let mut sized = BitWriter::new();
    splot_core::write::write_metadata_payload(&mut sized, &payload, passthrough)?;
    let obu = MetadataShortObu {
        metadata_is_suffix,
        muh_layer_idc: if mlayer.get() > 0 { 2 } else { 1 },
        muh_cancel_flag: false,
        muh_persistence_idc,
        metadata_type,
        metadata_type_leb128_bytes: 1,
        unit: Some(MetadataUnit {
            metadata_type,
            payload_size: sized.into_bytes().len(),
            payload,
        }),
    };
    annexb_obu(
        (ObuType::MetadataShort, xlayer, mlayer, tlayer),
        &splot_core::obu::ParsedObu::MetadataShort(Box::new(obu)),
        passthrough,
    )
}

/// `obu` with the payload bytes `passthrough` as an Annex B OBU of
/// `obu_type` in `(xlayer, mlayer, tlayer)`.
pub(super) fn annexb_obu(
    (obu_type, xlayer, mlayer, tlayer): (
        ObuType,
        ExtendedLayerId,
        EmbeddedLayerId,
        TemporalLayerId,
    ),
    obu: &splot_core::obu::ParsedObu,
    passthrough: &[u8],
) -> Result<Vec<u8>, EncoderHeaderError> {
    let header = obu_header_in_layers(obu_type, xlayer, mlayer, tlayer);
    let mut full = BitWriter::new();
    splot_core::write::write_complete_obu(&mut full, &header, obu, passthrough)?;
    let bytes = full.into_bytes();
    let total = u32::try_from(bytes.len()).map_err(|_| WriteError::ObuTooLarge {
        total: bytes.len() as u64,
    })?;
    let mut w = BitWriter::with_capacity(bytes.len() + 5);
    w.write_leb128(total)?;
    w.write_le(&bytes)?;
    Ok(w.into_bytes())
}

/// The § 5.18.2 `refresh_frame_flags` of an inter frame: with
/// `enable_short_refresh_frame_flags`, `has_refresh_frame_flags` and the
/// `frame_to_refresh` of at most one slot.
pub(super) fn write_refresh_frame_flags(
    w: &mut BitWriter,
    seq: &SequenceHeader,
    flags: u32,
) -> Result<(), EncoderHeaderError> {
    if !seq_inter(seq)?.enable_short_refresh_frame_flags {
        return Ok(w.write_bits(flags, u32::from(seq_inter(seq)?.num_ref_frames))?);
    }
    if flags.count_ones() > 1 || flags >> u32::from(seq_inter(seq)?.num_ref_frames) != 0 {
        return Err(unsupported(
            "short refresh_frame_flags of more than one slot",
        ));
    }
    w.write_flag(flags != 0)?; // has_refresh_frame_flags
    if flags != 0 {
        w.write_bits(
            flags.trailing_zeros(),
            ceil_log2(u32::from(seq_inter(seq)?.num_ref_frames)),
        )?; // frame_to_refresh
    }
    Ok(())
}

/// `frame_explicit_ref_frame_map` of a sequence with `explicit_ref_frame_map`
/// when `flag_coded`, then for an `explicit` map its `num_total_refs` and
/// `ref_frame_idx` (§ 5.18.2).
fn write_explicit_ref_map(
    w: &mut BitWriter,
    seq: &SequenceHeader,
    explicit: Option<&[u32]>,
    flag_coded: bool,
) -> Result<(), EncoderHeaderError> {
    if seq_inter(seq)?.explicit_ref_frame_map && flag_coded {
        w.write_flag(explicit.is_some())?; // frame_explicit_ref_frame_map
    }
    if let Some(map) = explicit {
        w.write_bits(u32::try_from(map.len()).unwrap_or(u32::MAX), 3)?; // num_total_refs
        for &index in map {
            w.write_bits(index, ceil_log2(u32::from(seq_inter(seq)?.num_ref_frames)))?; // ref_frame_idx
        }
    }
    Ok(())
}

/// `restricted_prediction_switch` of a switch frame, then for a RAS frame
/// its `num_key_ref_frames = 1` and `ref_long_term_id` (§ 5.18.2).
fn write_switch_head(
    w: &mut BitWriter,
    seq: &SequenceHeader,
    switch: SwitchFrameParams,
) -> Result<(), EncoderHeaderError> {
    match switch {
        SwitchFrameParams::Switch => w.write_flag(false)?,
        SwitchFrameParams::Restricted => w.write_flag(true)?,
        SwitchFrameParams::Ras { long_term_id } => {
            w.write_flag(false)?;
            w.write_bits(1, 3)?; // num_key_ref_frames
            w.write_bits(
                long_term_id,
                u32::from(seq_inter(seq)?.long_term_frame_id_bits),
            )?; // ref_long_term_id
        }
    }
    Ok(())
}

/// `implicit_output_frame` of a hidden frame in a sequence without monotonic
/// output order (§ 5.18.2).
fn write_implicit_output(
    w: &mut BitWriter,
    seq: &SequenceHeader,
    params: &InterFrameParams,
) -> Result<(), EncoderHeaderError> {
    if params.implicit_output && (params.show_frame || seq.general.monotonic_output_order_flag) {
        return Err(unsupported(
            "implicit output of a shown frame or in monotonic order",
        ));
    }
    if !params.show_frame && !seq.general.monotonic_output_order_flag {
        w.write_flag(params.implicit_output)?; // implicit_output_frame
    }
    Ok(())
}

fn seq_inter(
    seq: &SequenceHeader,
) -> Result<&splot_core::headers::sequence::SequenceInterConfig, EncoderHeaderError> {
    seq.inter.as_ref().ok_or(EncoderHeaderError::Incomplete)
}
fn seq_sc(
    seq: &SequenceHeader,
) -> Result<&splot_core::headers::sequence::SequenceSccConfig, EncoderHeaderError> {
    seq.screen_content
        .as_ref()
        .ok_or(EncoderHeaderError::Incomplete)
}

fn unsupported(what: &'static str) -> EncoderHeaderError {
    WriteError::NonCanonicalFrameHeader { what }.into()
}

#[cfg(test)]
#[path = "inter_stream_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "extended_layer_tests.rs"]
mod extended_layer_tests;

#[cfg(test)]
#[path = "frame_size_tests.rs"]
mod frame_size_tests;

#[cfg(test)]
#[path = "bru_tests.rs"]
mod bru_tests;

#[cfg(test)]
#[path = "seq_id_tests.rs"]
mod seq_id_tests;
