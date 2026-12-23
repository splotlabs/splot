// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! State-aware AV2 frame-header parsing (AV2 v1.0.0 § 5.18.2 `frame_header_info()`).

use super::config::{
    IntrabcParams, parse_intrabc_params_with_reader, parse_screen_content_params_with_reader,
};
use super::filtering::{
    CdefParams, DeblockingFilterParams, GdfGeometry, GdfParams, parse_cdef_params_with_reader,
    parse_deblocking_filter_params_with_reader, parse_gdf_params_with_reader,
};
use super::global_motion::{
    DEFAULT_WARP_PARAMS, REFS_PER_FRAME, SavedGlobalMotionOrderHints, SavedGlobalMotionParams,
};
use super::inter::{
    InterControl, InterFrameContext, InterStop, TipFrameMode, parse_inter_control_into_with_reader,
};
use super::inter_shared_tail::{InterTail, parse_inter_shared_tail};
#[cfg(test)]
use super::parse_frame_header_prefix;
use super::quant::{
    DeltaQParams, LosslessInfo, QuantizationParams, SetupQmParams,
    parse_delta_q_params_with_reader, parse_lossless_info_with_reader,
    parse_quantization_params_with_reader, parse_setup_qm_params_with_reader,
};
use super::ref_state::{RefSlotFacts, RefSlotState, ReferenceHeaderState};
use super::restoration::{
    CcsoParams, LrGeometry, LrParams, parse_ccso_params_with_reader, parse_lr_params_with_reader,
};
use super::segmentation::{SegmentationParams, parse_segmentation_params_with_reader};
use super::size::{FrameSize, ceil_log2, parse_frame_size_with_reader};
use super::tail::{
    FilmGrainConfig, FrameHeaderTail, FrameTailInput, parse_film_grain_config_with_reader,
    parse_intra_tail_with_reader as parse_intra_tail_grammar,
};
use super::tiling::{TileInfo, parse_tile_info_with_reader};
use super::{FrameHeaderPrefix, RESTRICTED_ORDER_HINT, parse_frame_header_prefix_with_reader};
use crate::bitio::BitReader;
use crate::error::{Error, Result};
use crate::headers::sequence::{
    SequenceHeader, SequenceHeaderId, SequenceSccConfig, SequenceSegmentConfig,
};
use crate::hls::{MfhId, MultiFrameHeaderRecord};
use crate::obu::ObuHeader;
use crate::syntax::{SyntaxObserver, SyntaxReader};
use crate::tile::mi_width_log2;
use crate::types::{EmbeddedLayerId, ObuType, TemporalLayerId};
mod show_existing;
mod status;
use show_existing::parse_show_existing_frame;
pub use status::{FrameHeaderParseStatus, FrameType, SefTrailingBits};
const MI_SIZE_LOG2: u32 = 2;
const FRAME_HEADER_INFO_FEATURE: &str = "AV2-5.18.2-FRAME-HEADER-INFO";
#[doc(hidden)]
pub fn all_frames_mask(n: u32) -> u32 {
    if n >= u32::BITS {
        u32::MAX
    } else {
        (1u32 << n).wrapping_sub(1)
    }
}
pub_structs! {
    /// Explicit inputs for [`parse_frame_header_core`] (AV2 § 5.18.2).
    #[derive(Debug, Clone, Copy)]
    pub struct FrameHeaderParseInput<'a> {
        /// Type of the OBU that contains the header.
        pub obu_type: ObuType,
        /// Embedded layer of the OBU.
        pub obu_mlayer_id: EmbeddedLayerId,
        /// Temporal layer of the OBU.
        pub obu_tlayer_id: TemporalLayerId,
        /// The frame is in the first picture of its temporal unit.
        pub first_picture_in_tu: bool,
        /// Sequence header; without it, only the activation fields are parsed.
        pub active_sequence: Option<&'a SequenceHeader>,
        /// Multi-frame header that `cur_mfh_id` selects; not used when that ID is 0.
        pub mfh_record: Option<&'a MultiFrameHeaderRecord>,
        /// Reference slots; without them, the values that depend on them stay `None`.
        pub reference_state: Option<&'a ReferenceHeaderState>,
    }
    /// State-aware core parse of `frame_header_info()` (AV2 § 5.18.2).
    #[derive(Debug, Clone, PartialEq, Eq)]
    #[non_exhaustive]
    #[expect(
        missing_docs,
        reason = "the other fields are syntax elements, structures and variables of § 5.18.2"
    )]
    pub struct FrameHeaderCore {
        /// Type of the OBU that contains the header.
        pub obu_type: ObuType,
        /// How far the parser got.
        pub status: FrameHeaderParseStatus,
        /// Closed-loop or open-loop key frame.
        pub is_key_frame: bool,
        pub is_regular: bool,
        pub is_bridge: bool,
        /// Closed-loop key frame that is the first picture in its temporal unit.
        pub starts_cvs: bool,
        pub cur_mfh_id: MfhId, pub seq_header_id_in_frame_header: Option<u32>,
        /// `None` with a multi-frame header, or when the ID is out of range.
        pub referenced_sequence_header_id: Option<SequenceHeaderId>,
        pub show_existing_frame: Option<bool>, pub frame_type: Option<FrameType>,
        pub frame_is_intra: Option<bool>, pub immediate_output_frame: Option<bool>,
        pub implicit_output_frame: Option<bool>, pub disable_cdf_update: Option<bool>,
        /// `OrderHintLsbs`: the signaled low bits of `OrderHint`.
        pub order_hint_lsb: Option<u32>,
        /// `OrderHint`; `None` when the reference slots are not known.
        pub order_hint: Option<u32>,
        pub refresh_frame_flags: Option<u32>, pub frame_size: Option<FrameSize>,
        pub frame_size_override_flag: Option<bool>, pub bridge_frame_ref_idx: Option<u32>,
        pub frame_to_show_map_idx: Option<u32>, pub derive_sef_order_hint: Option<bool>,
        pub allow_screen_content_tools: Option<bool>, pub force_integer_mv: Option<bool>,
        pub allow_intrabc: Option<bool>, pub intrabc: Option<IntrabcParams>,
        /// A `ref_long_term_id` has the reserved value with all bits set.
        pub forbidden_ref_long_term_id: bool,
        pub restricted_prediction_switch: Option<bool>,
        /// `long_term_id_plus_1 - 1`; -1 for no ID.
        pub long_term_id: Option<i32>,
        /// `ref_long_term_id` for each key reference frame.
        pub ref_long_term_ids: Vec<u32>,
        pub tile_info: Option<TileInfo>, pub quantization_params: Option<QuantizationParams>,
        pub segmentation_params: Option<SegmentationParams>,
        pub setup_qm_params: Option<SetupQmParams>, pub delta_q_params: Option<DeltaQParams>,
        /// Lossless segments and the quantizer matrix level of each segment.
        pub lossless_info: Option<LosslessInfo>,
        pub deblocking_filter_params: Option<DeblockingFilterParams>,
        pub gdf_params: Option<GdfParams>, pub cdef_params: Option<CdefParams>,
        pub lr_params: Option<LrParams>, pub ccso_params: Option<CcsoParams>,
        /// Fields after the CCSO parameters of an intra frame.
        pub intra_tail: Option<FrameHeaderTail>,
        /// Fields after the CCSO parameters of an inter frame.
        pub inter_tail: Option<InterTail>,
        /// `film_grain_config()` (§ 5.18.10.1).
        pub film_grain: Option<FilmGrainConfig>,
        /// Result of the trailing bits check; only for a frame that shows an existing one.
        pub sef_trailing_bits: Option<SefTrailingBits>,
        /// Fields between the order hint and the quantizers; only for inter and bridge frames.
        pub inter: Option<InterControl>,
        /// The frame resets the quantizer matrices to the default ones.
        pub reached_qm_reset: bool,
        /// Payload bits that the parser read.
        pub consumed_bits: u64,
    }
}
impl FrameHeaderCore {
    /// Returns the derived `OrderHint`, or `None` when reference state was omitted.
    pub const fn display_order_hint(&self) -> Option<u32> {
        self.order_hint
    }
    /// Returns § 7.23 `RefNumTotalRefs`, `SavedOrderHints`, and `SavedGmParams`.
    pub fn saved_global_motion_state(
        &self,
    ) -> (u32, SavedGlobalMotionOrderHints, SavedGlobalMotionParams) {
        let mut hints = [0; REFS_PER_FRAME];
        let mut params = [DEFAULT_WARP_PARAMS; REFS_PER_FRAME];
        let n = self.inter.as_ref().map_or(0, |inter| {
            for (dst, &h) in hints.iter_mut().zip(&inter.order_hints) {
                *dst = h;
            }
            inter.num_total_refs.unwrap_or(0)
        });
        if let Some(tail) = self.inter_tail.as_ref() {
            for (dst, m) in params.iter_mut().zip(tail.global_motion.references) {
                *dst = m.gm_params;
            }
        }
        (n, hints, params)
    }
    /// `CcsoLumaSizeLog2` (AV2 § 5.18.7.12), or `None` without `tile_info()`.
    pub fn ccso_luma_size_log2(&self, seq: &SequenceHeader) -> Option<u32> {
        let tiles = self.tile_info.as_ref()?;
        if seq.filter.ccso_unit_matches_sb_size {
            return Some(mi_width_log2(seq.frame_sb_size(self.frame_is_intra?)) + MI_SIZE_LOG2);
        }
        let cols = tiles.mi_col_starts.iter().take(tiles.tile_cols as usize);
        let rows = tiles.mi_row_starts.iter().take(tiles.tile_rows as usize);
        let a = cols.chain(rows).fold(0, |a, start| a | start);
        Some(a.trailing_zeros().clamp(4, 6) + MI_SIZE_LOG2)
    }
    fn set_basic(&mut self, ft: FrameType, intra: bool, imm: bool) {
        self.show_existing_frame = Some(false);
        self.frame_type = Some(ft);
        self.frame_is_intra = Some(intra);
        self.immediate_output_frame = Some(imm);
        self.implicit_output_frame = Some(false);
    }
}
#[derive(Debug, Clone, Copy)]
pub(super) struct FrameLayerIds {
    pub(super) mlayer: EmbeddedLayerId,
    pub(super) tlayer: TemporalLayerId,
}
impl FrameLayerIds {
    pub(super) fn includes(self, seq: &SequenceHeader, f: &RefSlotFacts) -> bool {
        seq.general
            .mlayer_dependency_map
            .depends_on(self.mlayer, EmbeddedLayerId::from_bits(f.mlayer_id))
            && seq.general.tlayer_dependency_map.depends_on(
                self.mlayer,
                self.tlayer,
                TemporalLayerId::from_bits(f.tlayer_id),
            )
    }
}
#[cfg(test)]
impl FrameLayerIds {
    const BASE: Self = Self {
        mlayer: EmbeddedLayerId::BASE,
        tlayer: TemporalLayerId::BASE,
    };
}
#[derive(Clone, Copy)]
struct CoreCtx<'a> {
    seq: &'a SequenceHeader,
    mfh: Option<&'a MultiFrameHeaderRecord>,
    refs: Option<&'a ReferenceHeaderState>,
    layers: FrameLayerIds,
}
fn slot_facts(refs: Option<&ReferenceHeaderState>, idx: u32) -> Option<&RefSlotFacts> {
    refs?.slot_facts_or_default(usize::try_from(idx).ok()?)
}
fn get_disp_order_hint(
    obu: ObuType,
    ft: Option<FrameType>,
    rsw: Option<bool>,
    lsb: u32,
    seq: &SequenceHeader,
    refs: Option<&ReferenceHeaderState>,
    layers: FrameLayerIds,
) -> Option<u32> {
    let bits = u32::from(seq.inter.order_hint_bits);
    if obu == ObuType::ClosedLoopKey
        || (ft == Some(FrameType::Switch) && rsw == Some(true))
        || bits == 0
    {
        return Some(lsb);
    }
    let state = refs?;
    let mut max_disp = 0u32;
    for slot in &state.slots[..state.active_len()] {
        let f = match slot {
            RefSlotState::Unknown => return None,
            RefSlotState::Invalid => continue,
            RefSlotState::Valid(f) => f,
        };
        if layers.includes(seq, f)
            && (f.implicit_output_frame || f.immediate_output_frame)
            && f.order_hint != RESTRICTED_ORDER_HINT
        {
            max_disp = max_disp.max(f.order_hint);
        }
    }
    let thresh = 1u32.checked_shl(bits - 1)?.checked_add(lsb)?;
    if max_disp < thresh {
        return Some(lsb);
    }
    lsb.checked_add((((max_disp - thresh) >> bits) + 1).checked_shl(bits)?)
}
#[expect(clippy::unnecessary_wraps, reason = "callers return it as their own")]
pub(super) fn stop_unsupported(core: &mut FrameHeaderCore, feature_id: &'static str) -> Result<()> {
    core.status = FrameHeaderParseStatus::UnsupportedUntilFeature { feature_id };
    Ok(())
}
fn stop_fhi(core: &mut FrameHeaderCore) -> Result<()> {
    stop_unsupported(core, FRAME_HEADER_INFO_FEATURE)
}
pub(super) fn frame_tail_input(
    core: &FrameHeaderCore,
    seq: &SequenceHeader,
) -> Option<FrameTailInput> {
    Some(FrameTailInput {
        film_grain_params_present: seq.film_grain_params_present?,
        single_picture_header_flag: seq.general.single_picture_header_flag,
        immediate_output_frame: core.immediate_output_frame.unwrap_or(false),
        implicit_output_frame: core.implicit_output_frame.unwrap_or(false),
    })
}
pub(super) fn read_order_hint<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    core: &mut FrameHeaderCore,
    seq: &SequenceHeader,
    (name, bits): (&'static str, u8),
    refs: Option<&ReferenceHeaderState>,
    layers: FrameLayerIds,
) -> Result<()> {
    let lsb = sr.read_bits(name, u32::from(bits))?;
    core.order_hint_lsb = Some(lsb);
    core.order_hint = get_disp_order_hint(
        core.obu_type,
        core.frame_type,
        core.restricted_prediction_switch,
        lsb,
        seq,
        refs,
        layers,
    );
    Ok(())
}
pub(super) fn read_short_or_full_refresh_flags<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    n: u32,
    enable_short: bool,
) -> Result<u32> {
    if !enable_short {
        return sr.read_bits("refresh_frame_flags", n);
    }
    if sr.read_flag("has_refresh_frame_flags")? {
        Ok(1u32.wrapping_shl(sr.read_bits("frame_to_refresh", ceil_log2(n))?))
    } else {
        sr.inferred_u64("refresh_frame_flags", "!has_refresh_frame_flags", 0);
        Ok(0)
    }
}
pub(super) fn read_explicit_frame_dims<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    seq: &SequenceHeader,
    is_bridge: bool,
) -> Result<(u32, u32)> {
    let (scope, section, w_name, h_name) = if is_bridge {
        (
            "frame_size_with_bridge",
            "5.18.4.2",
            "bridge_frame_width_minus_1",
            "bridge_frame_height_minus_1",
        )
    } else {
        (
            "frame_size",
            "5.18.4.1",
            "frame_width_minus_1",
            "frame_height_minus_1",
        )
    };
    sr.in_struct(scope, Some(section), |sr| {
        let w = sr.read_bits(w_name, seq.general.frame_width_bits.get().into())?;
        let h = sr.read_bits(h_name, seq.general.frame_height_bits.get().into())?;
        Ok((w.saturating_add(1), h.saturating_add(1)))
    })
}
pub(super) fn parse_gdf_with_tile_info<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    core: &FrameHeaderCore,
    seq: &SequenceHeader,
    coded_lossless: bool,
    intra: bool,
) -> Result<Option<GdfParams>> {
    let Some(ti) = core.tile_info.as_ref() else {
        return Ok(None);
    };
    let geom = GdfGeometry {
        sb_size: seq.frame_sb_size(intra),
        mi_cols: ti.mi_col_starts.last().copied().unwrap_or(0),
        mi_rows: ti.mi_row_starts.last().copied().unwrap_or(0),
        tile_cols: ti.tile_cols,
        tile_rows: ti.tile_rows,
        mi_col_starts: &ti.mi_col_starts,
        mi_row_starts: &ti.mi_row_starts,
    };
    parse_gdf_params_with_reader(sr, coded_lossless, seq, geom).map(Some)
}
noop_parsers! {
    /// Parses the frame-header core (AV2 § 5.18.2).
    parse_frame_header_core<'a>(input: &FrameHeaderParseInput<'a>) -> FrameHeaderCore => parse_frame_header_core_with_reader;
}
/// Parses `frame_header_info()` (AV2 § 5.18.2) while reporting syntax fields to `observer`.
///
/// # Errors
/// Returns [`Error::UnexpectedEof`] or a descriptor error on malformed input.
pub fn parse_frame_header_core_observed(
    reader: &mut BitReader<'_>,
    input: &FrameHeaderParseInput<'_>,
    mut observer: &mut dyn SyntaxObserver,
) -> Result<FrameHeaderCore> {
    let mut sr = SyntaxReader::new(reader, &mut observer);
    parse_frame_header_core_with_reader(&mut sr, input)
}
pub(crate) fn parse_frame_header_core_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    input: &FrameHeaderParseInput<'_>,
) -> Result<FrameHeaderCore> {
    sr.in_struct("frame_header_info", Some("5.18.2"), |sr| {
        let start = sr.consumed_bits();
        let pfx = parse_frame_header_prefix_with_reader(
            sr,
            input.obu_type,
            Some(input.first_picture_in_tu),
        )?;
        let mut core = init_core_from_prefix(&pfx, input.obu_type, input.first_picture_in_tu);
        if let Some(seq) = input.active_sequence {
            let mfh = (!core.cur_mfh_id.is_zero())
                .then_some(input.mfh_record)
                .flatten();
            let layers = FrameLayerIds {
                mlayer: input.obu_mlayer_id,
                tlayer: input.obu_tlayer_id,
            };
            CoreCtx {
                seq,
                mfh,
                refs: input.reference_state,
                layers,
            }
            .parse_body(sr, &mut core)?;
        }
        core.consumed_bits = sr.consumed_bits().saturating_sub(start);
        Ok(core)
    })
}
/// Builds the initial core result from the activation prefix.
pub fn init_core_from_prefix(
    p: &FrameHeaderPrefix,
    obu_type: ObuType,
    first_picture_in_tu: bool,
) -> FrameHeaderCore {
    macro_rules! none_fields {
        ($($f:ident),* $(,)?) => {
            FrameHeaderCore {
                obu_type, status: FrameHeaderParseStatus::ActivationFieldsOnly,
                is_key_frame: p.is_key_frame, is_regular: p.is_regular,
                is_bridge: p.is_bridge,
                starts_cvs: obu_type == ObuType::ClosedLoopKey && first_picture_in_tu,
                cur_mfh_id: p.cur_mfh_id,
                seq_header_id_in_frame_header: p.seq_header_id_in_frame_header,
                referenced_sequence_header_id: p.referenced_sequence_header_id,
                forbidden_ref_long_term_id: false, ref_long_term_ids: Vec::new(),
                reached_qm_reset: false, consumed_bits: 0, $($f: None,)*
            }
        };
    }
    none_fields! {
        show_existing_frame, frame_type, frame_is_intra, immediate_output_frame,
        implicit_output_frame, disable_cdf_update, order_hint_lsb, order_hint,
        refresh_frame_flags, frame_size, frame_size_override_flag, bridge_frame_ref_idx,
        frame_to_show_map_idx, derive_sef_order_hint, allow_screen_content_tools,
        force_integer_mv, allow_intrabc, intrabc, restricted_prediction_switch, long_term_id,
        tile_info, quantization_params, segmentation_params, setup_qm_params, delta_q_params,
        lossless_info, deblocking_filter_params, gdf_params, cdef_params, lr_params, ccso_params,
        intra_tail, inter_tail, film_grain, sef_trailing_bits, inter,
    }
}
/// Parses `frame_header_info()` beyond the activation prefix (AV2 § 5.18.2).
///
/// # Errors
/// Returns [`Error::UnexpectedEof`] or a descriptor error on malformed input.
#[doc(hidden)]
pub fn parse_core_body(
    reader: &mut BitReader<'_>,
    core: &mut FrameHeaderCore,
    seq: &SequenceHeader,
    mfh: Option<&MultiFrameHeaderRecord>,
    refs: Option<&ReferenceHeaderState>,
) -> Result<()> {
    let (mlayer, tlayer) = (EmbeddedLayerId::BASE, TemporalLayerId::BASE);
    parse_core_body_in_layers(reader, core, seq, mfh, refs, mlayer, tlayer)
}
/// [`parse_core_body`] of a frame whose OBU codes `mlayer` and `tlayer`.
///
/// # Errors
/// Returns [`Error::UnexpectedEof`] or a descriptor error on malformed input.
#[doc(hidden)]
pub fn parse_core_body_in_layers(
    reader: &mut BitReader<'_>,
    core: &mut FrameHeaderCore,
    seq: &SequenceHeader,
    mfh: Option<&MultiFrameHeaderRecord>,
    refs: Option<&ReferenceHeaderState>,
    mlayer: EmbeddedLayerId,
    tlayer: TemporalLayerId,
) -> Result<()> {
    let ctx = CoreCtx {
        seq,
        mfh,
        refs,
        layers: FrameLayerIds { mlayer, tlayer },
    };
    SyntaxReader::with_noop(reader, |sr| ctx.parse_body(sr, core))
}
/// [`parse_core_body`] of the frame in the OBU `header`, with syntax events for `observer`.
/// Event positions are relative to the start of `reader`. A no-op observer uses the code of
/// [`parse_core_body_in_layers`], as in `ObuEnvelope::parse_payload_observed`.
///
/// # Errors
/// Returns [`Error::UnexpectedEof`] or a descriptor error on malformed input.
pub fn parse_core_body_observed<O: SyntaxObserver>(
    reader: &mut BitReader<'_>,
    core: &mut FrameHeaderCore,
    seq: &SequenceHeader,
    mfh: Option<&MultiFrameHeaderRecord>,
    refs: Option<&ReferenceHeaderState>,
    header: &ObuHeader,
    observer: &mut O,
) -> Result<()> {
    let (mlayer, tlayer) = (header.embedded_layer_id, header.temporal_layer_id);

    if observer.is_noop() {
        return parse_core_body_in_layers(reader, core, seq, mfh, refs, mlayer, tlayer);
    }
    let layers = FrameLayerIds { mlayer, tlayer };
    let ctx = CoreCtx {
        seq,
        mfh,
        refs,
        layers,
    };
    SyntaxReader::resume(reader, observer).in_struct("frame_header_info", Some("5.18.2"), |sr| {
        ctx.parse_body(sr, core)
    })
}
impl CoreCtx<'_> {
    fn default_dims(self, core: &FrameHeaderCore) -> Option<(u32, u32)> {
        if core.cur_mfh_id.is_zero() {
            let g = &self.seq.general;
            Some((g.max_frame_width.get(), g.max_frame_height.get()))
        } else {
            self.mfh.map(|r| r.default_dims(self.seq))
        }
    }
    fn parse_body<O: SyntaxObserver>(
        self,
        sr: &mut SyntaxReader<'_, '_, O>,
        core: &mut FrameHeaderCore,
    ) -> Result<()> {
        let inter = &self.seq.inter;
        let (n_ref, lt_bits, obu) = (
            u32::from(inter.num_ref_frames),
            u32::from(inter.long_term_frame_id_bits),
            core.obu_type,
        );
        let bridge_ref = if core.is_bridge {
            let idx = sr.read_bits("bridge_frame_ref_idx", ceil_log2(n_ref))?;
            core.bridge_frame_ref_idx = Some(idx);
            if let Some(f) = slot_facts(self.refs, idx) {
                (core.order_hint_lsb, core.order_hint) =
                    (Some(f.order_hint_lsb), Some(f.order_hint));
            }
            Some(idx)
        } else {
            None
        };
        if self.seq.general.single_picture_header_flag {
            core.set_basic(FrameType::Key, true, true);
            return match bridge_ref {
                Some(idx) => self.parse_single_picture_bridge_tail(sr, core, idx),
                None => self.parse_intra_tail(sr, core, true),
            };
        }
        if let Some(idx) = bridge_ref {
            core.set_basic(FrameType::Inter, false, false);
            return self.parse_bridge_inter_path(sr, core, idx);
        }
        let show_existing = obu.is_sef();
        core.show_existing_frame = Some(show_existing);
        if show_existing {
            return parse_show_existing_frame(sr, core, self.seq, self.refs, self.layers);
        }
        let ft = if matches!(obu, ObuType::Switch | ObuType::RasFrame) {
            core.restricted_prediction_switch = Some(sr.read_flag("restricted_prediction_switch")?);
            FrameType::Switch
        } else if obu.is_tip_frame() {
            FrameType::Inter
        } else if matches!(obu, ObuType::ClosedLoopKey | ObuType::OpenLoopKey) {
            FrameType::Key
        } else if sr.read_flag("frame_is_inter")? {
            FrameType::Inter
        } else {
            FrameType::IntraOnly
        };
        let intra = matches!(ft, FrameType::Key | FrameType::IntraOnly);
        (core.frame_type, core.frame_is_intra, core.long_term_id) =
            (Some(ft), Some(intra), Some(-1));
        if ft == FrameType::Key {
            let raw = sr.read_bits("long_term_id_plus_1", lt_bits)?;
            core.long_term_id = Some(i32::try_from(raw).unwrap_or(i32::MAX) - 1);
        }
        if matches!(obu, ObuType::RasFrame | ObuType::OpenLoopKey) && lt_bits != 0 {
            let reserved = (1u32 << lt_bits).wrapping_sub(1);
            let cnt = sr.read_bits("num_key_ref_frames", 3)? as usize;
            core.ref_long_term_ids = sr.read_loop_vec("i", cnt, |sr, _| {
                let id = sr.read_bits("ref_long_term_id", lt_bits)?;
                core.forbidden_ref_long_term_id |= id == reserved;
                Ok(id)
            })?;
        }
        core.reached_qm_reset = obu == ObuType::RasFrame
            || (obu == ObuType::Switch && core.restricted_prediction_switch == Some(true));
        let pres = self.seq.general.mlayer_dependency_map.presence_map();
        let restricted = self
            .refs
            .map(|s| s.with_switch_restriction(core, self.layers.mlayer, pres));
        let next = CoreCtx {
            refs: restricted.as_deref(),
            ..self
        };
        let imm = sr.read_flag_or(
            obu != ObuType::OpenLoopKey,
            "immediate_output_frame",
            "obu_type == OBU_OPEN_LOOP_KEY",
            false,
        )?;
        core.immediate_output_frame = Some(imm);
        core.implicit_output_frame = Some(sr.read_flag_or(
            !(imm || self.seq.general.monotonic_output_order_flag),
            "implicit_output_frame",
            "immediate_output_frame || monotonic_output_order_flag",
            false,
        )?);
        if intra {
            next.parse_intra_tail(sr, core, false)
        } else {
            next.parse_inter_path(sr, core, ft)
        }
    }
    fn parse_inter_path<O: SyntaxObserver>(
        self,
        sr: &mut SyntaxReader<'_, '_, O>,
        core: &mut FrameHeaderCore,
        ft: FrameType,
    ) -> Result<()> {
        let inter = &self.seq.inter;
        let (mut c, mut tail_ran) = (InterControl::default(), false);
        let res = (|| -> Result<()> {
            let ov = sr.read_flag_or(
                ft != FrameType::Switch,
                "frame_size_override_flag",
                "FrameType == SWITCH_FRAME",
                true,
            )?;
            core.frame_size_override_flag = Some(ov);
            read_order_hint(
                sr,
                core,
                self.seq,
                ("order_hint", inter.order_hint_bits),
                self.refs,
                self.layers,
            )?;
            let ctx = InterFrameContext {
                obu_type: core.obu_type,
                obu_mlayer_id: self.layers.mlayer,
                obu_tlayer_id: self.layers.tlayer,
                frame_type: ft,
                is_bridge: false,
                bridge_frame_ref_idx: None,
                default_frame_size: self.default_dims(core).map(|(w, h)| FrameSize::new(w, h)),
                order_hint: core.order_hint,
                ras_long_term_ref_mask: self.ras_long_term_ref_mask(core),
            };
            parse_inter_control_into_with_reader(sr, self.seq, &ctx, self.refs, ov, &mut c)?;
            core.frame_size = c.frame_size;
            match c.stop {
                Some(InterStop::ReachedSharedTail) => {
                    tail_ran = true;
                    parse_inter_shared_tail(sr, core, self.seq, &c, ft, self.mfh, self.refs)?;
                }
                Some(InterStop::TipAsOutputReturn) => {
                    tail_ran = true;
                    self.parse_tip_output_tail(sr, core, &mut c)?;
                }
                Some(InterStop::BruInactiveOrBridgeReturn) => {
                    tail_ran = true;
                    c.disable_cdf_update = Some(true);
                    self.parse_bru_inactive_tail(sr, core, &c)?;
                }
                _ => {}
            }
            Ok(())
        })();
        finish_inter_control_with_tail(core, c, res, tail_ran)
    }
    fn ras_long_term_ref_mask(self, core: &FrameHeaderCore) -> Option<u32> {
        if core.obu_type != ObuType::RasFrame {
            return None;
        }
        if core.ref_long_term_ids.is_empty() {
            return Some(0);
        }
        let state = self.refs.filter(|s| !s.has_unknown_active_slots())?;
        let mut mask = 0u32;
        for i in 0..usize::from(self.seq.inter.num_ref_frames) {
            if state
                .valid_facts(i)
                .and_then(|f| f.long_term_id)
                .is_some_and(|id| core.ref_long_term_ids.contains(&id))
            {
                mask |= 1u32.checked_shl(i as u32).unwrap_or(0);
            }
        }
        Some(mask)
    }
    fn parse_tip_output_tail<O: SyntaxObserver>(
        self,
        sr: &mut SyntaxReader<'_, '_, O>,
        core: &mut FrameHeaderCore,
        c: &mut InterControl,
    ) -> Result<()> {
        let inter = &self.seq.inter;
        if inter.enable_tip_explicit_qp {
            core.quantization_params =
                Some(parse_quantization_params_with_reader(sr, self.seq, true)?);
        }
        let allow_df = sr.read_flag_or(
            inter.enable_df_sub_pu,
            "allow_df_sub_pu",
            "!enable_df_sub_pu",
            false,
        )?;
        c.allow_df_sub_pu = Some(allow_df);
        let apply_df = sr.read_flag_or(
            allow_df,
            "apply_deblocking_filter_tip",
            "!allow_df_sub_pu",
            false,
        )?;
        c.apply_deblocking_filter_tip = Some(apply_df);
        if apply_df {
            let Some(fs) = c.frame_size else {
                return stop_fhi(core);
            };
            core.tile_info = match parse_tile_info_with_reader(sr, self.seq, fs, false, false, true)
            {
                Ok(ti) => Some(ti),
                Err(Error::Unimplemented { feature }) => return stop_unsupported(core, feature),
                Err(e) => return Err(e),
            };
        }
        let Some(ti) = frame_tail_input(core, self.seq) else {
            return stop_fhi(core);
        };
        core.film_grain = Some(parse_film_grain_config_with_reader(sr, ti)?);
        core.status = FrameHeaderParseStatus::InterHeaderComplete;
        Ok(())
    }
    fn parse_bridge_inter_path<O: SyntaxObserver>(
        self,
        sr: &mut SyntaxReader<'_, '_, O>,
        core: &mut FrameHeaderCore,
        bridge_idx: u32,
    ) -> Result<()> {
        let ctx = InterFrameContext {
            obu_type: core.obu_type,
            obu_mlayer_id: self.layers.mlayer,
            obu_tlayer_id: self.layers.tlayer,
            frame_type: FrameType::Inter,
            is_bridge: true,
            bridge_frame_ref_idx: Some(bridge_idx),
            default_frame_size: None,
            order_hint: core.order_hint,
            ras_long_term_ref_mask: None,
        };
        let (mut c, mut tail_ran) = (InterControl::default(), false);
        let res = (|| -> Result<()> {
            parse_inter_control_into_with_reader(sr, self.seq, &ctx, self.refs, false, &mut c)?;
            if c.stop == Some(InterStop::BruInactiveOrBridgeReturn) {
                c.disable_cdf_update = Some(true);
                tail_ran = true;
                let (Some(fs), Some(f)) = (c.frame_size, slot_facts(self.refs, bridge_idx)) else {
                    return stop_fhi(core);
                };
                core.tile_info = Some(parse_tile_info_with_reader(
                    sr, self.seq, fs, false, true, false,
                )?);
                self.finish_inferred_quant_and_grain(sr, core, f)?;
            }
            Ok(())
        })();
        finish_inter_control_with_tail(core, c, res, tail_ran)
    }
    fn finish_inferred_quant_and_grain<O: SyntaxObserver>(
        self,
        sr: &mut SyntaxReader<'_, '_, O>,
        core: &mut FrameHeaderCore,
        f: &RefSlotFacts,
    ) -> Result<()> {
        core.quantization_params = Some(QuantizationParams::inferred_tip(
            f.base_q_idx,
            f.delta_q_u_ac,
            f.delta_q_v_ac,
        ));
        let Some(ti) = frame_tail_input(core, self.seq) else {
            return stop_fhi(core);
        };
        core.film_grain = Some(parse_film_grain_config_with_reader(sr, ti)?);
        core.status = FrameHeaderParseStatus::InterHeaderComplete;
        Ok(())
    }
    fn parse_bru_inactive_tail<O: SyntaxObserver>(
        self,
        sr: &mut SyntaxReader<'_, '_, O>,
        core: &mut FrameHeaderCore,
        c: &InterControl,
    ) -> Result<()> {
        let facts = c
            .bru_ref
            .and_then(|r| usize::try_from(r).ok())
            .and_then(|r| c.ref_frame_idx.get(r).copied())
            .and_then(|slot| slot_facts(self.refs, slot));
        let Some(f) = facts.filter(|_| self.seq.film_grain_params_present.is_some()) else {
            return stop_fhi(core);
        };
        self.finish_inferred_quant_and_grain(sr, core, f)
    }
    fn parse_single_picture_bridge_tail<O: SyntaxObserver>(
        self,
        sr: &mut SyntaxReader<'_, '_, O>,
        core: &mut FrameHeaderCore,
        bridge_idx: u32,
    ) -> Result<()> {
        let (inter, scc) = (&self.seq.inter, &self.seq.screen_content);
        let (mut c, mut tail_ran) = (InterControl::default(), false);
        let res = (|| -> Result<()> {
            let ov = sr.read_flag("bridge_frame_overwrite_flag")?;
            c.bridge_frame_overwrite_flag = Some(ov);
            c.refresh_frame_flags = Some(if !ov {
                let m = 1u32.wrapping_shl(bridge_idx);
                sr.inferred_u64(
                    "refresh_frame_flags",
                    "!bridge_frame_overwrite_flag",
                    u64::from(m),
                );
                m
            } else {
                read_short_or_full_refresh_flags(
                    sr,
                    u32::from(inter.num_ref_frames),
                    inter.enable_short_refresh_frame_flags,
                )?
            });
            let (bw, bh) = read_explicit_frame_dims(sr, self.seq, true)?;
            let vf = usize::try_from(bridge_idx)
                .ok()
                .and_then(|i| self.refs.and_then(|s| s.valid_facts(i)));
            if let Some(f) = vf {
                c.frame_size = Some(FrameSize::new(bw.min(f.width), bh.min(f.height)));
            }
            let (a_scc, a_ibc) =
                read_scc_and_intrabc(sr, core, *scc, inter.allow_frame_max_bvp_drl_bits)?;
            (c.allow_screen_content_tools, c.allow_intrabc) = (Some(a_scc), Some(a_ibc));
            (
                c.num_total_refs,
                c.tip_frame_mode,
                c.primary_ref_frame,
                c.disable_cdf_update,
            ) = (Some(0), Some(TipFrameMode::Disabled), Some(7), Some(true));
            if let (Some(fs), Some(f)) = (c.frame_size, vf) {
                core.tile_info = Some(parse_tile_info_with_reader(
                    sr, self.seq, fs, true, true, false,
                )?);
                self.finish_inferred_quant_and_grain(sr, core, f)?;
            } else {
                stop_fhi(core)?;
            }
            c.stop = Some(InterStop::BruInactiveOrBridgeReturn);
            tail_ran = true;
            Ok(())
        })();
        finish_inter_control_with_tail(core, c, res, tail_ran)
    }
    fn parse_intra_tail<O: SyntaxObserver>(
        self,
        sr: &mut SyntaxReader<'_, '_, O>,
        core: &mut FrameHeaderCore,
        single_picture: bool,
    ) -> Result<()> {
        let (inter, scc) = (&self.seq.inter, &self.seq.screen_content);
        let ft = core.frame_type.unwrap_or(FrameType::Key);
        let ov = sr.read_flag_or(
            !single_picture,
            "frame_size_override_flag",
            "single_picture_header_flag",
            false,
        )?;
        core.frame_size_override_flag = Some(ov);
        read_order_hint(
            sr,
            core,
            self.seq,
            ("order_hint", inter.order_hint_bits),
            self.refs,
            self.layers,
        )?;
        core.refresh_frame_flags = Some(read_refresh_frame_flags(sr, self.seq, core.obu_type, ft)?);
        let wb = u32::from(self.seq.general.frame_width_bits.get());
        let hb = u32::from(self.seq.general.frame_height_bits.get());
        core.frame_size = parse_frame_size_with_reader(sr, ov, wb, hb, self.default_dims(core))?;
        read_scc_and_intrabc(sr, core, *scc, inter.allow_frame_max_bvp_drl_bits)?;
        core.disable_cdf_update = Some(sr.read_flag("disable_cdf_update")?);
        let Some(cl) = parse_shared_quant_stage(sr, core, self.seq, self.mfh, true, |sr, seg| {
            parse_segmentation_params_with_reader(sr, seg, self.mfh).map(Some)
        })?
        else {
            return Ok(());
        };
        match self.parse_filter_cluster(sr, core, cl) {
            Ok(()) => Ok(()),
            Err(Error::UnexpectedEof { .. }) => {
                core.status = FrameHeaderParseStatus::StoppedInsideFilterParams;
                Ok(())
            }
            Err(e) => Err(e),
        }
    }
    fn parse_filter_cluster<O: SyntaxObserver>(
        self,
        sr: &mut SyntaxReader<'_, '_, O>,
        core: &mut FrameHeaderCore,
        cl: bool,
    ) -> Result<()> {
        if !parse_shared_pre_lr_filters(sr, core, self.seq, self.mfh, cl, true, false)? {
            return Ok(());
        }
        let flt = &self.seq.filter;
        let geom = LrGeometry::new(
            self.seq.frame_sb_size(true),
            self.seq.general.chroma_format_idc,
        );
        core.lr_params = Some(parse_lr_params_with_reader(
            sr,
            cl,
            self.seq.num_planes(),
            flt,
            geom,
        )?);
        core.ccso_params = Some(parse_ccso_params_with_reader(sr, cl, self.seq)?);
        let Some(input) = frame_tail_input(core, self.seq) else {
            return stop_fhi(core);
        };
        let tail = parse_intra_tail_grammar(sr, cl);
        match tail.and_then(|tail| Ok((tail, parse_film_grain_config_with_reader(sr, input)?))) {
            Ok((tail, film_grain)) => {
                (core.intra_tail, core.film_grain) = (Some(tail), Some(film_grain));
                core.status = FrameHeaderParseStatus::IntraHeaderComplete;
                Ok(())
            }
            Err(Error::UnexpectedEof { .. }) => {
                core.status = FrameHeaderParseStatus::StoppedInsideIntraTail;
                Ok(())
            }
            Err(e) => Err(e),
        }
    }
}
fn finish_inter_control_with_tail(
    core: &mut FrameHeaderCore,
    c: InterControl,
    res: Result<()>,
    tail_ran: bool,
) -> Result<()> {
    if let Some(size) = c.frame_size {
        core.frame_size = Some(size);
    }
    if let Some(flags) = c.refresh_frame_flags {
        core.refresh_frame_flags = Some(flags);
    }
    core.disable_cdf_update = c.disable_cdf_update;
    core.inter = Some(c);
    match res {
        Ok(()) if !tail_ran => stop_fhi(core),
        Ok(()) => Ok(()),
        Err(Error::UnexpectedEof { .. }) => {
            core.status = FrameHeaderParseStatus::StoppedInsideInterControl;
            Ok(())
        }
        Err(e) => Err(e),
    }
}
fn read_scc_and_intrabc<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    core: &mut FrameHeaderCore,
    scc: SequenceSccConfig,
    allow_bvp_drl: bool,
) -> Result<(bool, bool)> {
    let sp = parse_screen_content_params_with_reader(
        sr,
        scc.seq_force_screen_content_tools,
        scc.seq_force_integer_mv,
    )?;
    (core.allow_screen_content_tools, core.force_integer_mv) = (
        Some(sp.allow_screen_content_tools),
        Some(sp.force_integer_mv),
    );
    let ibc = parse_intrabc_params_with_reader(sr, true, allow_bvp_drl)?;
    (core.allow_intrabc, core.intrabc) = (Some(ibc.allow_intrabc), Some(ibc));
    Ok((sp.allow_screen_content_tools, ibc.allow_intrabc))
}
pub(super) fn parse_shared_quant_stage<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    core: &mut FrameHeaderCore,
    seq: &SequenceHeader,
    mfh: Option<&MultiFrameHeaderRecord>,
    intra: bool,
    parse_seg: impl FnOnce(
        &mut SyntaxReader<'_, '_, O>,
        &SequenceSegmentConfig,
    ) -> Result<Option<SegmentationParams>>,
) -> Result<Option<bool>> {
    let Some(fs) = core.frame_size else {
        stop_fhi(core)?;
        return Ok(None);
    };
    core.tile_info = match parse_tile_info_with_reader(sr, seq, fs, intra, false, false) {
        Ok(ti) => Some(ti),
        Err(Error::Unimplemented { feature }) => {
            stop_unsupported(core, feature)?;
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    let q = parse_quantization_params_with_reader(sr, seq, false)?;
    core.quantization_params = Some(q);
    if !core.cur_mfh_id.is_zero() && mfh.is_none() {
        stop_fhi(core)?;
        return Ok(None);
    }
    let seg = &seq.segment;
    let Some(s) = parse_seg(sr, seg)? else {
        stop_fhi(core)?;
        return Ok(None);
    };
    let qm = parse_setup_qm_params_with_reader(sr, seq, s.segmentation_enabled)?;
    let dq = parse_delta_q_params_with_reader(sr, q.base_q_idx)?;
    let ll = parse_lossless_info_with_reader(sr, seq, &q, &qm, dq, &s, seg.max_segments)?;
    let coded_lossless = ll.coded_lossless;
    (
        core.segmentation_params,
        core.setup_qm_params,
        core.delta_q_params,
        core.lossless_info,
    ) = (Some(s), Some(qm), Some(dq), Some(ll));
    Ok(Some(coded_lossless))
}
pub(super) fn parse_shared_pre_lr_filters<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    core: &mut FrameHeaderCore,
    seq: &SequenceHeader,
    mfh: Option<&MultiFrameHeaderRecord>,
    cl: bool,
    intra: bool,
    read_allow_df_sub_pu: bool,
) -> Result<bool> {
    let flt = &seq.filter;
    core.deblocking_filter_params = Some(parse_deblocking_filter_params_with_reader(
        sr,
        cl,
        seq.num_planes(),
        flt.df_par_bits_minus_2,
        read_allow_df_sub_pu,
        mfh,
    )?);
    let Some(gdf) = parse_gdf_with_tile_info(sr, core, seq, cl, intra)? else {
        stop_fhi(core)?;
        return Ok(false);
    };
    core.gdf_params = Some(gdf);
    core.cdef_params = Some(parse_cdef_params_with_reader(sr, cl, seq)?);
    Ok(true)
}
fn read_refresh_frame_flags<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    seq: &SequenceHeader,
    obu: ObuType,
    ft: FrameType,
) -> Result<u32> {
    let inter = &seq.inter;
    let n = u32::from(inter.num_ref_frames);
    if ft == FrameType::Key {
        if obu == ObuType::ClosedLoopKey && seq.general.max_mlayer_id.get() == 0 {
            let mask = all_frames_mask(n);
            sr.inferred_u64(
                "refresh_frame_flags",
                "obu_type == OBU_CLOSED_LOOP_KEY && max_mlayer_id == 0",
                u64::from(mask),
            );
            Ok(mask)
        } else if inter.enable_short_refresh_frame_flags {
            Ok(1u32.wrapping_shl(sr.read_bits("frame_to_refresh", ceil_log2(n))?))
        } else {
            sr.read_bits("refresh_frame_flags", n)
        }
    } else {
        read_short_or_full_refresh_flags(sr, n, inter.enable_short_refresh_frame_flags)
    }
}
#[cfg(test)]
mod proptests;
#[cfg(test)]
mod tests;
