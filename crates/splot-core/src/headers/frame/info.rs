// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! State-aware AV2 frame-header parsing (§ 5.18.2 `frame_header_info()`,
//! `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18-2`).
//!
//! The activation prefix identifies the active headers. Core parsing continues through
//! intra, inter, show-existing, TIP-output, and bridge paths when the supplied sequence,
//! MFH, and reference state determines the next field. Missing state produces a coverage
//! stop; modeled-region EOF preserves the facts parsed before truncation.
//! [`FrameHeaderParseStatus`] distinguishes these outcomes. Completing a frame header
//! does not validate the following tile payload.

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
    CcsoParams, LrGeometry, LrParams, SlotFrameFilterTaps, parse_ccso_params_with_reader,
    parse_lr_params_with_reader,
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
use crate::syntax::{NoopObserver, SyntaxObserver, SyntaxReader};
use crate::types::{EmbeddedLayerId, ObuType, TemporalLayerId};

use super::global_motion::{
    DEFAULT_WARP_PARAMS, REFS_PER_FRAME, SavedGlobalMotionOrderHints, SavedGlobalMotionParams,
};
#[cfg(test)]
use super::parse_frame_header_prefix;
use super::{FrameHeaderPrefix, RESTRICTED_ORDER_HINT, parse_frame_header_prefix_with_reader};

mod seq_view;
mod show_existing;
mod status;

pub use seq_view::{CoreSeqInterView, CoreSeqView, MfhFrameView};
pub use status::{FrameHeaderParseStatus, FrameType, SefTrailingBits};

use seq_view::all_frames_mask;
use show_existing::parse_show_existing_frame;

/// A read-only view of reference-frame buffer state for frame-header decisions
/// (AV2 v1.0.0 § 7.23).
///
/// The validator models the § 7.23 reference-frame buffer state and threads it in via
/// [`FrameReferenceStateView::from_slots`]; callers with no modeled buffer (the
/// inspector, a direct/fuzz caller) pass [`FrameReferenceStateView::unknown`]. The core
/// parser uses it for § 5.18.2 `get_disp_order_hint()`, inter reference-map derivation,
/// `frame_size_with_refs()`, primary-reference selection, and show-existing / bridge order
/// hints. The validator also consumes the modeled state directly for the § 6.17.2
/// show-existing-frame slot-validity check.
#[derive(Debug, Clone, Copy, Default)]
pub struct FrameReferenceStateView<'a> {
    /// `RefValid[ i ]` per reference slot, when modeled.
    pub ref_valid: Option<&'a [bool]>,
    /// `RefOrderHint[ i ]` per reference slot, when modeled.
    pub ref_order_hint: Option<&'a [u32]>,
    /// `RefOrderHintLsbs[ i ]` per reference slot, when modeled.
    pub ref_order_hint_lsbs: Option<&'a [u32]>,
    /// `RefImplicitOutputFrame[ i ]` per reference slot, when modeled.
    pub ref_implicit_output_frame: Option<&'a [bool]>,
    /// `RefImmediateOutputFrame[ i ]` per reference slot, when modeled.
    pub ref_immediate_output_frame: Option<&'a [bool]>,
    /// `RefFrameWidth[ i ]` per reference slot, when modeled.
    pub ref_frame_width: Option<&'a [u32]>,
    /// `RefFrameHeight[ i ]` per reference slot, when modeled.
    pub ref_frame_height: Option<&'a [u32]>,
    /// `RefBaseQIdx[ i ]` per reference slot (AV2 § 7.23), when modeled. This is a
    /// § 7.7 `get_ref_frames()` scoring input: with **two or more** valid reference
    /// slots the implicit reference-map ranking depends on it, so the inter parser
    /// can only lift its at-most-one-valid-slot gate once the caller supplies it.
    /// `None` (the [`Self::from_slots`] constructor) limits the § 7.7 derivation to at
    /// most one valid slot; more valid slots stop with `UnmodeledDerivation`.
    pub ref_base_q_idx: Option<&'a [u32]>,
    /// `[RefDeltaQUAc[i], RefDeltaQVAc[i]]` per reference slot (AV2 § 7.23), used by
    /// bridge and implicit-QP TIP output frames.
    pub ref_chroma_ac_deltas: Option<&'a [[i32; 2]]>,
    /// `RefCounter[ i ]` per reference slot (AV2 § 7.23), used to identify the first slot
    /// holding each distinct frame when deriving primary-reference eligibility.
    pub ref_counter: Option<&'a [u32]>,
    /// Whether each reference slot stores an inter frame (`RefFrameType == INTER_FRAME`).
    pub ref_frame_is_inter: Option<&'a [bool]>,
    /// `RefLongTermId[i]` per reference slot, with `None` representing the spec's `-1`
    /// sentinel (not a long-term reference frame).
    pub ref_long_term_id: Option<&'a [Option<u32>]>,
    /// `RefNumTotalRefs[i]` retained by § 7.23 for global-motion base selection.
    pub ref_num_total_refs: Option<&'a [u32]>,
    /// `SavedOrderHints[i]` retained by § 7.23 for global-motion base distances.
    pub saved_global_motion_order_hints: Option<&'a [SavedGlobalMotionOrderHints]>,
    /// `SavedGmParams[i]` retained by § 7.23 for global-motion predictors and bases.
    pub saved_global_motion_params: Option<&'a [SavedGlobalMotionParams]>,
    /// Per-slot retained frame-level Wiener-NS filter class counts for Y/U/V. The inter
    /// `lr_params()` frame-filter dictionary uses these counts when reading the next
    /// frame's frame-level Wiener-NS match indices.
    pub lr_frame_filter_class_counts: Option<&'a [[u8; 3]]>,
    /// Per-slot retained frame-level Wiener-NS filter TAPS (plane, then class,
    /// then coefficients), parallel to the class counts. The § 5.18 filter-match
    /// dictionary resolves `RefFrameLrWienerNs` values from these; `None` keeps
    /// the bit-exact index parse with unresolved reference tap values (a caller
    /// that never consumes the resolved bank, like the validator, may omit them).
    pub lr_frame_filter_taps: Option<&'a [SlotFrameFilterTaps]>,
    /// Per-slot retained embedded layer ids (`RefMLayerId[i]`, AV2 § 7.23).
    pub ref_mlayer_id: Option<&'a [u8]>,
    /// Per-slot retained temporal layer ids (`RefTLayerId[i]`, AV2 § 7.23).
    pub ref_tlayer_id: Option<&'a [u8]>,
    /// § 5.18.1 `AllowedFrames` for the § 7.7 implicit reference map: the slots
    /// refreshed by the open-loop key temporal unit, for a regular frame after the
    /// OLK in that temporal unit. `None` is the spec's `-1` (every slot allowed).
    pub allowed_frames: Option<u32>,
}

impl<'a> FrameReferenceStateView<'a> {
    const UNKNOWN: Self = Self {
        ref_valid: None,
        ref_order_hint: None,
        ref_order_hint_lsbs: None,
        ref_implicit_output_frame: None,
        ref_immediate_output_frame: None,
        ref_frame_width: None,
        ref_frame_height: None,
        ref_base_q_idx: None,
        ref_chroma_ac_deltas: None,
        ref_counter: None,
        ref_frame_is_inter: None,
        ref_long_term_id: None,
        ref_num_total_refs: None,
        saved_global_motion_order_hints: None,
        saved_global_motion_params: None,
        lr_frame_filter_class_counts: None,
        lr_frame_filter_taps: None,
        ref_mlayer_id: None,
        ref_tlayer_id: None,
        allowed_frames: None,
    };

    /// A fully-unknown reference state (passed when the caller models no reference
    /// buffer for this layer).
    #[must_use]
    pub const fn unknown() -> Self {
        Self::UNKNOWN
    }

    /// Builds a reference state from the caller's modeled `RefValid[]` / `RefOrderHint[]`
    /// / `RefFrameWidth[]` / `RefFrameHeight[]` slices (AV2 § 7.23), with `RefBaseQIdx`
    /// unmodeled.
    ///
    /// The slices are parallel, one entry per reference slot. The caller (the validator's
    /// § 7.23 buffer model) owns the backing storage; the view borrows it for the parse.
    /// A `cur_mfh_id == 0` / intra parse does not read these.
    ///
    /// Because `RefBaseQIdx` is left unmodeled, a § 7.7 derivation that finds **two or
    /// more** valid slots stays an `UnmodeledDerivation` stop (the ranking needs
    /// the per-slot quantizer). Use [`Self::from_slots_with_base_q_idx`] when the caller
    /// models `RefBaseQIdx` and needs the multi-valid-slot ranking.
    #[must_use]
    pub const fn from_slots(
        ref_valid: &'a [bool],
        ref_order_hint: &'a [u32],
        ref_frame_width: &'a [u32],
        ref_frame_height: &'a [u32],
    ) -> Self {
        let mut view = Self::unknown();
        view.ref_valid = Some(ref_valid);
        view.ref_order_hint = Some(ref_order_hint);
        view.ref_frame_width = Some(ref_frame_width);
        view.ref_frame_height = Some(ref_frame_height);
        view
    }

    /// Builds a reference state that additionally models `RefBaseQIdx[]` (AV2 § 7.23),
    /// the per-slot quantizer the § 7.7 `get_ref_frames()` ranking scores.
    ///
    /// The five slices are parallel, one entry per reference slot. Supplying
    /// `RefBaseQIdx` lets the inter parser run the § 7.7 ranking over **two or more**
    /// valid reference slots (the multi-reference case): every other § 7.7 scoring input
    /// is deterministic for the single-spatial-layer minimal frame (`AllowedFrames == -1`,
    /// all layers depend). The committed fixtures refresh one slot per frame, so the
    /// per-slot `RefCounter`s are naturally distinct; and even were two slots to hold one
    /// frame (a shared `RefCounter`, e.g. `refresh_frame_flags` with multiple bits), the
    /// § 7.7 `new_score_or_dist` step still drops the duplicate by identical
    /// `(orderHint, score, mLayer)`. So with `RefBaseQIdx` modeled the derivation is exact
    /// rather than an `UnmodeledDerivation` stop.
    #[must_use]
    pub const fn from_slots_with_base_q_idx(
        ref_valid: &'a [bool],
        ref_order_hint: &'a [u32],
        ref_frame_width: &'a [u32],
        ref_frame_height: &'a [u32],
        ref_base_q_idx: &'a [u32],
    ) -> Self {
        let mut view =
            Self::from_slots(ref_valid, ref_order_hint, ref_frame_width, ref_frame_height);
        view.ref_base_q_idx = Some(ref_base_q_idx);
        view
    }

    /// Attaches the remaining § 7.23 state needed to determine whether a primary-reference
    /// candidate exists.
    #[must_use]
    pub const fn with_primary_reference_state(
        mut self,
        ref_counter: &'a [u32],
        ref_frame_is_inter: &'a [bool],
    ) -> Self {
        self.ref_counter = Some(ref_counter);
        self.ref_frame_is_inter = Some(ref_frame_is_inter);
        self
    }

    /// Attaches the § 5.18.1 `AllowedFrames` mask; `None` allows every slot.
    #[must_use]
    pub const fn with_allowed_frames(mut self, allowed_frames: Option<u32>) -> Self {
        self.allowed_frames = allowed_frames;
        self
    }

    /// Attaches the § 7.23 long-term reference identifiers used by OLK and RAS frames.
    #[must_use]
    pub const fn with_long_term_id_state(mut self, ref_long_term_id: &'a [Option<u32>]) -> Self {
        self.ref_long_term_id = Some(ref_long_term_id);
        self
    }

    /// Attaches the § 7.23 state consumed by `global_motion_params()`.
    #[must_use]
    pub const fn with_global_motion_state(
        mut self,
        ref_num_total_refs: &'a [u32],
        saved_order_hints: &'a [SavedGlobalMotionOrderHints],
        saved_gm_params: &'a [SavedGlobalMotionParams],
    ) -> Self {
        self.ref_num_total_refs = Some(ref_num_total_refs);
        self.saved_global_motion_order_hints = Some(saved_order_hints);
        self.saved_global_motion_params = Some(saved_gm_params);
        self
    }

    /// Attaches the remaining per-slot quantizer state inferred by bridge and TIP-output
    /// frame headers (AV2 § 5.18.2).
    #[must_use]
    pub const fn with_quantizer_delta_state(
        mut self,
        ref_chroma_ac_deltas: &'a [[i32; 2]],
    ) -> Self {
        self.ref_chroma_ac_deltas = Some(ref_chroma_ac_deltas);
        self
    }

    /// This compact view is exact only for the single-layer decode path: it does not carry
    /// the temporal/modeling-layer dependency maps that the general `get_max_disp_order_hint`
    /// filter also reads.
    ///
    /// It attaches the § 7.23 state used by § 5.18.2 `get_disp_order_hint()` and the
    /// show-existing / bridge derivations.
    #[must_use]
    pub const fn with_single_layer_order_hint_state(
        mut self,
        ref_order_hint_lsbs: &'a [u32],
        ref_implicit_output_frame: &'a [bool],
        ref_immediate_output_frame: &'a [bool],
    ) -> Self {
        self.ref_order_hint_lsbs = Some(ref_order_hint_lsbs);
        self.ref_implicit_output_frame = Some(ref_implicit_output_frame);
        self.ref_immediate_output_frame = Some(ref_immediate_output_frame);
        self
    }

    /// Attaches the per-slot retained frame-level Wiener-NS filter TAPS.
    #[must_use]
    pub const fn with_lr_frame_filter_taps(mut self, taps: &'a [SlotFrameFilterTaps]) -> Self {
        self.lr_frame_filter_taps = Some(taps);
        self
    }

    /// Adds retained per-slot LR frame-filter class counts to an existing reference-state view.
    #[must_use]
    pub const fn with_lr_frame_filter_class_counts(mut self, counts: &'a [[u8; 3]]) -> Self {
        self.lr_frame_filter_class_counts = Some(counts);
        self
    }

    /// Attaches per-slot retained embedded layer ids (`RefMLayerId[i]`, AV2 § 7.23).
    #[must_use]
    pub const fn with_mlayer_id_state(mut self, ref_mlayer_id: &'a [u8]) -> Self {
        self.ref_mlayer_id = Some(ref_mlayer_id);
        self
    }

    /// Attaches per-slot retained temporal layer ids (`RefTLayerId[i]`, AV2 § 7.23).
    #[must_use]
    pub const fn with_tlayer_id_state(mut self, ref_tlayer_id: &'a [u8]) -> Self {
        self.ref_tlayer_id = Some(ref_tlayer_id);
        self
    }
}

/// Explicit inputs for [`parse_frame_header_core`] (AV2 v1.0.0 § 5.18.2).
///
/// Frame-header parsing depends on state the bitstream does not repeat: the active
/// sequence header, the resolving multi-frame header, the temporal-unit position, and
/// reference-frame buffers. Passing them explicitly keeps those dependencies visible
/// and lets a caller (or test) request a structured partial result by withholding
/// state rather than having the parser invent it.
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
    /// The active sequence header this frame resolves to (`load_sequence_header()`),
    /// or `None` when it is unavailable. The core parse needs a fully parsed sequence
    /// header (with its inter and screen-content configs) to read beyond the
    /// activation fields; otherwise the result is [`FrameHeaderParseStatus::ActivationFieldsOnly`].
    pub active_sequence: Option<&'a SequenceHeader>,
    /// The multi-frame header resolving a `cur_mfh_id > 0` reference, when available.
    /// Its parsed § 5.7 state supplies the § 5.18.4.1 default frame dimensions (with the
    /// § 5.18.2 omitted-size inference) and the § 5.18.7.1 MFH-gated
    /// `segmentation_params()` arm. `None` for a `cur_mfh_id == 0` direct reference, or
    /// when the in-band MFH is unresolvable — the latter keeps the unsupported/Unknown
    /// routing rather than guessing field positions.
    pub mfh_record: Option<&'a MultiFrameHeaderRecord>,
    /// Reference-frame buffer state (see [`FrameReferenceStateView`]).
    pub reference_state: FrameReferenceStateView<'a>,
}

/// A state-aware core parse of `frame_header_info()` (AV2 v1.0.0 § 5.18.2).
///
/// Fields beyond the activation prefix are `Option`, present only when the
/// corresponding syntax was reached and exactly determined by parsed state. The
/// [`status`](Self::status) records where parsing stopped.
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
    /// `frame_size_override_flag` (AV2 § 5.18.4 / § 5.18.2), when the intra tail read
    /// or inferred it. This records the *provenance* of [`Self::frame_size`]: on the
    /// `cur_mfh_id > 0` non-override path (`Some(false)`) `FrameWidth`/`FrameHeight`
    /// come from the resolved multi-frame header's stored default dimensions
    /// (`mfh_frame_width/height_minus_1 + 1`, § 5.18.4.1, mirror :5767), whereas on the
    /// override path (`Some(true)`) they come from this frame's explicit
    /// `frame_width_minus_1` / `frame_height_minus_1` fields. A single-picture key frame
    /// infers it `false` without reading a bit. `None` when the parse stopped before the
    /// intra tail.
    pub frame_size_override_flag: Option<bool>,
    /// `bridge_frame_ref_idx`, when read (bridge frames).
    pub bridge_frame_ref_idx: Option<u32>,
    /// `frame_to_show_map_idx`, when read (show-existing-frame).
    pub frame_to_show_map_idx: Option<u32>,
    /// `derive_sef_order_hint`, when read on the show-existing-frame path. When `true`,
    /// AV2 § 5.18.2 derives `OrderHint` from `RefOrderHint[frame_to_show_map_idx]` and
    /// saves the parsed film-grain parameters into that reference slot.
    pub derive_sef_order_hint: Option<bool>,
    /// `allow_screen_content_tools`, when `screen_content_params()` was reached.
    pub allow_screen_content_tools: Option<bool>,
    /// `force_integer_mv` from `screen_content_params()` (§ 5.18.3.3), when reached. The
    /// modeled intra path derives nothing from it (`FrameIsIntra` skips the MV-precision
    /// block), but it is surfaced so the § 5.18.3.3 writer can reproduce the bit exactly.
    pub force_integer_mv: Option<bool>,
    /// `allow_intrabc`, when `intrabc_params()` was reached.
    pub allow_intrabc: Option<bool>,
    /// The full `intrabc_params()` (§ 5.18.3.4) record, when reached. Surfaces the
    /// conditionally-read `allow_global_intrabc` / `allow_local_intrabc` / `change_bvp_drl` /
    /// `max_bvp_drl_bits_minus_1` bits (which the modeled path derives nothing from) so the
    /// § 5.18.3.4 writer can reproduce them byte-for-byte. `allow_intrabc` is mirrored on the
    /// flatter [`Self::allow_intrabc`] field above for existing consumers.
    pub intrabc: Option<IntrabcParams>,
    /// `true` if any `ref_long_term_id[i]` equals the reserved value
    /// `(1 << long_term_frame_id_bits) - 1`, which AV2 § 6.17.2 forbids.
    pub forbidden_ref_long_term_id: bool,
    /// `restricted_prediction_switch` (AV2 § 5.18.2, mirror :4256), the `f(1)` read on
    /// the SWITCH / RAS frame-type arm. `Some(true)`/`Some(false)` when the bit was read
    /// (a SWITCH or RAS frame); `None` on every other frame type (the bit is not present).
    /// AV2 § 7.3.8.9: the OBU_SWITCH quantizer-matrix-level reset only applies when this is
    /// `1`. AV2 § 7.4.5: the RAS OrderHint bound applies only when this is `0` (a residual —
    /// the unwrapped OrderHint is not header-decidable).
    pub restricted_prediction_switch: Option<bool>,
    /// `LongTermId` for this frame (AV2 § 5.18.2, mirror :4231-4239): for a KEY frame when
    /// `long_term_frame_id_bits > 0` it is `long_term_id_plus_1` minus one, else `-1`. `None`
    /// when the frame type was not derived or the read did not reach this point. The § 7.23
    /// reference frame update process stores this as `RefLongTermId[i]` for the refreshed
    /// slots (mirror :14113), so a KEY frame's value becomes the long-term id of those slots.
    pub long_term_id: Option<i32>,
    /// `ref_long_term_id[0..num_key_ref_frames]` (AV2 § 5.18.2, mirror :4243-4253), the
    /// long-term ids a RAS / OLK frame lists. Empty when not a RAS / OLK frame, when
    /// `long_term_frame_id_bits == 0`, or when `num_key_ref_frames == 0`. AV2 § 6.17.2
    /// (mirror :4615-4616): a RAS frame's `ref_frame_idx[i]` must select a slot whose
    /// `RefLongTermId` is `long_term_id_in_use` in this list.
    pub ref_long_term_ids: Vec<u32>,
    /// Parsed `tile_info()` (AV2 § 5.18.7.2), when reached on the intra path.
    pub tile_info: Option<TileInfo>,
    /// Parsed `quantization_params()` (AV2 § 5.18.6.1), when reached.
    pub quantization_params: Option<QuantizationParams>,
    /// Parsed `segmentation_params()` (AV2 § 5.18.7.1), when reached.
    pub segmentation_params: Option<SegmentationParams>,
    /// Parsed `setup_qm_params()` (AV2 § 5.18.6.2), when reached. Per § 5.18.2 call
    /// order it is parsed **after** `segmentation_params()`.
    pub setup_qm_params: Option<SetupQmParams>,
    /// Parsed `delta_q_params()` (AV2 § 5.18.7.8), when reached.
    pub delta_q_params: Option<DeltaQParams>,
    /// The § 5.18.2 per-segment lossless/QM derivation and the `allow_tcq` /
    /// `allow_parity_hiding` reads, when reached.
    pub lossless_info: Option<LosslessInfo>,
    /// Parsed `deblocking_filter_params()` (AV2 § 5.18.5.2), when reached on the intra
    /// tail (after the lossless derivation).
    pub deblocking_filter_params: Option<DeblockingFilterParams>,
    /// Parsed `gdf_params()` (AV2 § 5.18.7.9), when reached. Per § 5.18.2 call order it
    /// is parsed **after** `deblocking_filter_params()`.
    pub gdf_params: Option<GdfParams>,
    /// Parsed `cdef_params()` (AV2 § 5.18.7.10), when reached. Per § 5.18.2 call order
    /// it is parsed **after** `gdf_params()`.
    pub cdef_params: Option<CdefParams>,
    /// Parsed `lr_params()` (AV2 § 5.18.7.11), when reached on the intra tail (after
    /// `cdef_params()`). If a plane signals the fixed-coded
    /// frame-level Wiener NS bank, that bank is part of this complete value via
    /// [`super::LrPlaneParams::frame_filter_bank`]. `Some` only when `lr_params()` was
    /// reached and completed; `None` when parsing stopped before it or failed/stopped
    /// inside it.
    pub lr_params: Option<LrParams>,
    /// Parsed `ccso_params()` (AV2 § 5.18.7.12), when reached. Per § 5.18.2 call order it
    /// is parsed **after** `lr_params()`.
    pub ccso_params: Option<CcsoParams>,
    /// The § 5.18.2 intra tail after `ccso_params()` — `read_tx_mode()` (§ 5.18.8.1),
    /// the no-bit `frame_reference_mode()` / `skip_mode_params()` / `allow_bawp` /
    /// `allow_warpmv_mode` intra inferences, `reduced_tx_set`, the no-bit intra arm of
    /// `global_motion_params()` (§ 5.18.9.1), and `film_grain_config()` (§ 5.18.10.1).
    /// `Some` only when the intra path parsed to completion
    /// ([`FrameHeaderParseStatus::IntraHeaderComplete`]).
    pub intra_tail: Option<FrameHeaderTail>,
    /// The parsed § 5.18.2 inter-tail coding-mode arms (mirror :5307-5341): `read_tx_mode()`,
    /// `frame_reference_mode()`'s `reference_select`, `skip_mode_params()`'s
    /// `skip_mode_present`, the gated `allow_bawp` / `allow_warpmv_mode`, `reduced_tx_set`,
    /// `global_motion_params()`'s `use_global_motion`, and `film_grain_config()`'s
    /// `apply_grain`. `Some` only when the inter path parsed to completion
    /// ([`FrameHeaderParseStatus::InterHeaderComplete`]).
    pub inter_tail: Option<crate::headers::frame::inter_shared_tail::InterTail>,
    /// The bridge early-return arm's parsed `film_grain_config()` (§ 5.18.10.1).
    /// Non-single-picture bridge frames infer `apply_grain = 0`; the field still records
    /// that completed no-bit derivation separately from the regular inter tail.
    pub bridge_film_grain: Option<FilmGrainConfig>,
    /// The show-existing-frame `film_grain_config()` (§ 5.18.10.1, mirror :4186). `Some`
    /// only on the SEF path once it parsed to completion
    /// ([`FrameHeaderParseStatus::ShowExistingFrameComplete`]); the SEF path reads only
    /// `film_grain_config()`, not the § 5.18.8 coding-mode tail.
    pub sef_film_grain: Option<FilmGrainConfig>,
    /// How a show-existing-frame OBU's `trailing_bits()` boundary resolved (AV2 § 5.2.1 /
    /// § 5.2.3). `Some` only on the [`FrameHeaderParseStatus::ShowExistingFrameComplete`]
    /// path: the SEF payload is exactly the SEF frame header plus
    /// `trailing_bits( remainingPayloadBits )` (no tile data), so the boundary is
    /// decidable from the payload alone. The validator surfaces a non-`Valid` outcome as a
    /// § 6.2.1 / § 5.2.3 diagnostic. `None` on every other path (no SEF boundary to check,
    /// or the SEF parse stopped before completing `film_grain_config()`).
    pub sef_trailing_bits: Option<SefTrailingBits>,
    /// The parsed non-intra control region (AV2 § 5.18.2, mirror :4351-5181), present on
    /// the inter / switch / TIP path (`frame_is_intra == Some(false)`, non-SEF) and on the
    /// bridge path (`parse_bridge_inter_path` records its control region here too). Carries
    /// the primary-reference signaling, the explicit reference map, the reference-grounded
    /// frame size, the BRU triple, `use_ref_frame_mvs` / TMVP, the TIP block, MV precision,
    /// the interpolation filter, and motion modes, plus the
    /// [`InterStop`](crate::headers::frame::inter::InterStop) recording where the inter
    /// region stopped. `None` on the intra / SEF paths.
    pub inter: Option<crate::headers::frame::inter::InterControl>,
    /// `true` once the parse passes the § 5.18.2 `reset_qm()` call site (AV2 mirror
    /// `05-syntax-structures.md` :4279-4283) with its trigger condition satisfied — i.e. the
    /// parse reached the point after `restricted_prediction_switch`, the
    /// `num_key_ref_frames` / `ref_long_term_id[i]` list, and the SWITCH-restricted output
    /// flush, with `obu_type == OBU_RAS_FRAME || (obu_type == OBU_SWITCH &&
    /// restricted_prediction_switch)`. This is an explicit "reached reset_qm" fact: it stays
    /// `true` even when the parse later truncates inside the inter control region (the
    /// facts-preserving [`FrameHeaderParseStatus::StoppedInsideInterControl`] keeps the core),
    /// so a consumer can confirm the § 7.3.8.9 quantizer-matrix availability reset from the
    /// parsed bits alone rather than requiring the whole core parse to complete.
    /// `false` for every frame type whose `reset_qm()` trigger is not met, and for a RAS /
    /// restricted SWITCH whose parse stops before the call site (truncated mid-prefix or
    /// mid-`ref_long_term_id` — the reset is then unconfirmed).
    pub reached_qm_reset: bool,
    /// Bits consumed by this parse (not necessarily the whole frame header).
    pub consumed_bits: u64,
}

impl FrameHeaderCore {
    /// Returns the derived `OrderHint`; partial-parser callers that omit the required
    /// reference state receive `None`, never the coded LSB as a semantic substitute.
    #[must_use]
    pub const fn display_order_hint(&self) -> Option<u32> {
        self.order_hint
    }

    /// Returns the § 7.23 `RefNumTotalRefs`, `SavedOrderHints` and `SavedGmParams` values
    /// that this frame stores into each refreshed slot. Unparsed parts take the identity
    /// values that `global_motion_params()` (§ 5.18.9.1) sets before its early returns.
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
    seq: &CoreSeqView,
    reference_state: &FrameReferenceStateView<'_>,
    layer_ids: FrameLayerIds,
) -> Option<u32> {
    let restricted_switch =
        frame_type == Some(FrameType::Switch) && restricted_prediction_switch == Some(true);
    if obu_type == ObuType::ClosedLoopKey || restricted_switch || seq.order_hint_bits == 0 {
        return Some(order_hint_lsbs);
    }

    let valid = reference_state.ref_valid?;
    let hints = reference_state.ref_order_hint?;
    let implicit = reference_state.ref_implicit_output_frame?;
    let immediate = reference_state.ref_immediate_output_frame?;
    let mut max_disp = 0u32;
    for (index, is_valid) in valid.iter().copied().enumerate() {
        if !is_valid {
            continue;
        }
        if let Some(ref_mlayers) = reference_state.ref_mlayer_id {
            let ref_mlayer = ref_mlayers.get(index).copied()?;
            if !seq
                .mlayer_dependency_map
                .depends_on(layer_ids.mlayer, EmbeddedLayerId::from_bits(ref_mlayer))
            {
                continue;
            }
        }
        if let Some(ref_tlayers) = reference_state.ref_tlayer_id {
            let ref_tlayer = ref_tlayers.get(index).copied()?;
            if !seq.tlayer_dependency_map.depends_on(
                layer_ids.mlayer,
                layer_ids.tlayer,
                TemporalLayerId::from_bits(ref_tlayer),
            ) {
                continue;
            }
        }
        let showable = implicit.get(index).copied()? || immediate.get(index).copied()?;
        if showable {
            let hint = hints.get(index).copied()?;
            if hint != RESTRICTED_ORDER_HINT {
                max_disp = max_disp.max(hint);
            }
        }
    }

    let half_window = 1u32.checked_shl(seq.order_hint_bits - 1)?;
    let threshold = half_window.checked_add(order_hint_lsbs)?;
    if max_disp < threshold {
        return Some(order_hint_lsbs);
    }
    let wraps = (max_disp - threshold) >> seq.order_hint_bits;
    order_hint_lsbs.checked_add((wraps + 1).checked_shl(seq.order_hint_bits)?)
}

/// Matrix Feature ID for the frame-header-info coverage this phase does not model.
const FRAME_HEADER_INFO_FEATURE: &str = "AV2-5.18.2-FRAME-HEADER-INFO";

/// Parses the frame-header core (AV2 v1.0.0 § 5.18.2). See the module docs for the
/// modeled paths and stop points.
///
/// # Errors
/// Returns [`Error::UnexpectedEof`](crate::error::Error::UnexpectedEof) or a typed
/// descriptor error if the payload ends or is malformed before a modeled field can be
/// read. A branch that needs unmodeled state returns `Ok` with a partial
/// [`FrameHeaderParseStatus`], never an error and never a guessed value.
pub fn parse_frame_header_core(
    reader: &mut BitReader<'_>,
    input: &FrameHeaderParseInput<'_>,
) -> Result<FrameHeaderCore> {
    let mut noop = NoopObserver;
    let mut sr = SyntaxReader::new(reader, &mut noop);
    parse_frame_header_core_with_reader(&mut sr, input)
}

/// Parses `frame_header_info()` (AV2 v1.0.0 § 5.18.2) while reporting syntax
/// fields and bit spans to `observer`.
///
/// # Errors
/// Returns [`Error::UnexpectedEof`] or a typed descriptor error if the payload
/// ends or is malformed before a modeled field can be read.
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

        if let Some(seq) = input.active_sequence.and_then(CoreSeqView::from_sequence) {
            let mfh_view = if core.cur_mfh_id.is_zero() {
                None
            } else {
                input
                    .mfh_record
                    .map(|record| MfhFrameView::from_record(record, &seq))
            };
            parse_core_body_with_reader(
                sr,
                &mut core,
                &seq,
                mfh_view.as_ref(),
                &input.reference_state,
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

/// Builds the initial core result from the activation prefix, with all post-prefix
/// fields unset and the conservative [`FrameHeaderParseStatus::ActivationFieldsOnly`]
/// status.
///
/// `first_picture_in_tu` is the known stateful `FirstPictureInTU`; the core's
/// `starts_cvs` is derived directly from it and `obu_type` per AV2 § 5.18.2
/// (`startCVS = obu_type == OBU_CLOSED_LOOP_KEY && FirstPictureInTU`), so the core
/// always carries a concrete `bool` and never unwraps the prefix's `Option` (the
/// prefix may be `None` only on the stateless front door, which does not reach here).
#[doc(hidden)]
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

/// Parses `frame_header_info()` beyond the activation prefix (AV2 § 5.18.2), setting
/// `core`'s fields and stop [`FrameHeaderParseStatus`]. The reader starts positioned
/// just after the activation/reference fields.
#[doc(hidden)]
pub fn parse_core_body(
    reader: &mut BitReader<'_>,
    core: &mut FrameHeaderCore,
    seq: &CoreSeqView,
    mfh: Option<&MfhFrameView>,
    reference_state: &FrameReferenceStateView<'_>,
) -> Result<()> {
    let mut noop = NoopObserver;
    let mut sr = SyntaxReader::new(reader, &mut noop);
    parse_core_body_with_reader(
        &mut sr,
        core,
        seq,
        mfh,
        reference_state,
        FrameLayerIds::BASE,
    )
}

/// [`parse_core_body`] of a frame whose OBU codes `obu_mlayer_id = mlayer` and
/// `obu_tlayer_id = tlayer` (§ 5.2.2).
#[doc(hidden)]
pub fn parse_core_body_in_layers(
    reader: &mut BitReader<'_>,
    core: &mut FrameHeaderCore,
    seq: &CoreSeqView,
    mfh: Option<&MfhFrameView>,
    reference_state: &FrameReferenceStateView<'_>,
    mlayer: EmbeddedLayerId,
    tlayer: TemporalLayerId,
) -> Result<()> {
    let mut noop = NoopObserver;
    let mut sr = SyntaxReader::new(reader, &mut noop);
    parse_core_body_with_reader(
        &mut sr,
        core,
        seq,
        mfh,
        reference_state,
        FrameLayerIds { mlayer, tlayer },
    )
}

pub(super) fn parse_core_body_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    core: &mut FrameHeaderCore,
    seq: &CoreSeqView,
    mfh: Option<&MfhFrameView>,
    reference_state: &FrameReferenceStateView<'_>,
    layer_ids: FrameLayerIds,
) -> Result<()> {
    let obu_type = core.obu_type;

    let bridge_frame_ref_idx = if core.is_bridge {
        let idx = sr.read_bits("bridge_frame_ref_idx", ceil_log2(seq.num_ref_frames))?;
        core.bridge_frame_ref_idx = Some(idx);
        if let Ok(index) = usize::try_from(idx) {
            core.order_hint_lsb = reference_state
                .ref_order_hint_lsbs
                .and_then(|hints| hints.get(index))
                .copied();
            core.order_hint = reference_state
                .ref_order_hint
                .and_then(|hints| hints.get(index))
                .copied();
        }
        Some(idx)
    } else {
        None
    };

    if seq.single_picture_header_flag {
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
        let long_term_id_plus_1 =
            sr.read_bits("long_term_id_plus_1", seq.long_term_frame_id_bits)?;
        core.long_term_id = Some(i32::try_from(long_term_id_plus_1).unwrap_or(i32::MAX) - 1);
    }
    if (obu_type == ObuType::RasFrame || obu_type == ObuType::OpenLoopKey)
        && seq.long_term_frame_id_bits != 0
    {
        let reserved_long_term_id = (1u32 << seq.long_term_frame_id_bits).wrapping_sub(1);
        let num_key_ref_frames = sr.read_bits("num_key_ref_frames", 3)?;
        let mut ref_long_term_ids = Vec::with_capacity(num_key_ref_frames as usize);
        for i in 0..num_key_ref_frames {
            let ref_long_term_id = sr.in_loop_item("i", i as usize, |sr| {
                sr.read_bits("ref_long_term_id", seq.long_term_frame_id_bits)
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

    let immediate_output_frame = if obu_type == ObuType::OpenLoopKey {
        sr.inferred_bool(
            "immediate_output_frame",
            "obu_type == OBU_OPEN_LOOP_KEY",
            false,
        );
        false
    } else {
        sr.read_flag("immediate_output_frame")?
    };
    core.immediate_output_frame = Some(immediate_output_frame);
    let implicit_output_frame = if immediate_output_frame || seq.monotonic_output_order_flag {
        sr.inferred_bool(
            "implicit_output_frame",
            "immediate_output_frame || monotonic_output_order_flag",
            false,
        );
        false
    } else {
        sr.read_flag("implicit_output_frame")?
    };
    core.implicit_output_frame = Some(implicit_output_frame);

    if frame_is_intra {
        return parse_intra_tail(sr, core, seq, mfh, false, reference_state, layer_ids);
    }

    parse_inter_path(sr, core, seq, mfh, frame_type, reference_state, layer_ids)
}

fn parse_inter_path<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    core: &mut FrameHeaderCore,
    seq: &CoreSeqView,
    mfh: Option<&MfhFrameView>,
    frame_type: FrameType,
    reference_state: &FrameReferenceStateView<'_>,
    layer_ids: FrameLayerIds,
) -> Result<()> {
    use crate::headers::frame::inter::{
        InterFrameContext, InterStop, parse_inter_control_into_with_reader,
    };
    use crate::headers::frame::inter_shared_tail::{InterMfhState, parse_inter_shared_tail};

    let obu_type = core.obu_type;

    let mut control = crate::headers::frame::inter::InterControl::default();

    let mut tail_ran = false;

    let result = (|| -> Result<()> {
        let frame_size_override_flag = if frame_type == FrameType::Switch {
            sr.inferred_bool(
                "frame_size_override_flag",
                "FrameType == SWITCH_FRAME",
                true,
            );
            true
        } else {
            sr.read_flag("frame_size_override_flag")?
        };
        core.frame_size_override_flag = Some(frame_size_override_flag);

        let order_hint = sr.read_bits("order_hint_lsb", seq.order_hint_bits)?;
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

        let inter_seq = build_inter_seq_view(seq);
        let ras_long_term_ref_mask = ras_long_term_ref_mask(core, seq, reference_state);
        let ctx = InterFrameContext {
            obu_type,
            obu_mlayer_id: layer_ids.mlayer,
            obu_tlayer_id: layer_ids.tlayer,
            frame_type,
            is_bridge: false,
            bridge_frame_ref_idx: None,
            default_frame_size: if core.cur_mfh_id.is_zero() {
                Some(FrameSize::new(seq.max_frame_width, seq.max_frame_height))
            } else {
                mfh.map(|view| FrameSize::new(view.default_dims.0, view.default_dims.1))
            },
            order_hint: core.order_hint,
            ras_long_term_ref_mask,
        };

        parse_inter_control_into_with_reader(
            sr,
            &inter_seq,
            &ctx,
            reference_state,
            frame_size_override_flag,
            &mut control,
        )?;

        core.frame_size = control.frame_size;
        match control.stop {
            Some(InterStop::ReachedSharedTail) => {
                tail_ran = true;
                parse_inter_shared_tail(
                    sr,
                    core,
                    seq,
                    &control,
                    frame_type,
                    InterMfhState {
                        seg: mfh.and_then(|view| view.seg.as_ref()),
                        deblocking: mfh.map(|view| &view.deblocking),
                        missing: !core.cur_mfh_id.is_zero() && mfh.is_none(),
                    },
                    reference_state,
                )?;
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
    seq: &CoreSeqView,
    reference_state: &FrameReferenceStateView<'_>,
) -> Option<u32> {
    if core.obu_type != ObuType::RasFrame {
        return None;
    }
    if core.ref_long_term_ids.is_empty() {
        return Some(0);
    }
    let valid = reference_state.ref_valid?;
    let long_term_ids = reference_state.ref_long_term_id?;
    let mut mask = 0u32;
    let num_ref_frames = usize::try_from(seq.num_ref_frames).unwrap_or(0);
    for index in 0..num_ref_frames {
        let retained = valid.get(index).copied().unwrap_or(false)
            && long_term_ids
                .get(index)
                .copied()
                .flatten()
                .is_some_and(|id| core.ref_long_term_ids.contains(&id));
        if retained {
            mask |= 1u32.checked_shl(index as u32).unwrap_or(0);
        }
    }
    Some(mask)
}

/// Parses the `TipFrameMode == TIP_FRAME_AS_OUTPUT` terminal arm of § 5.18.2
/// (mirror :4945-5031): optional explicit quantization, the TIP deblocking flags,
/// conditional `tile_info()`, and `film_grain_config()`.
fn parse_tip_output_tail<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    core: &mut FrameHeaderCore,
    seq: &CoreSeqView,
    control: &mut crate::headers::frame::inter::InterControl,
) -> Result<()> {
    if seq.inter.enable_tip_explicit_qp {
        core.quantization_params =
            Some(parse_quantization_params_with_reader(sr, &seq.quant, true)?);
    }

    let allow_df_sub_pu = if seq.filter.enable_df_sub_pu {
        sr.read_flag("allow_df_sub_pu")?
    } else {
        sr.inferred_bool("allow_df_sub_pu", "!enable_df_sub_pu", false);
        false
    };
    control.allow_df_sub_pu = Some(allow_df_sub_pu);
    let apply_deblocking_filter_tip = if allow_df_sub_pu {
        sr.read_flag("apply_deblocking_filter_tip")?
    } else {
        sr.inferred_bool("apply_deblocking_filter_tip", "!allow_df_sub_pu", false);
        false
    };
    control.apply_deblocking_filter_tip = Some(apply_deblocking_filter_tip);

    if apply_deblocking_filter_tip {
        let Some(frame_size) = control.frame_size else {
            core.status = FrameHeaderParseStatus::UnsupportedUntilFeature {
                feature_id: FRAME_HEADER_INFO_FEATURE,
            };
            return Ok(());
        };
        core.tile_info =
            match parse_tile_info_with_reader(sr, &seq.tile, frame_size, false, false, true) {
                Ok(tile_info) => Some(tile_info),
                Err(Error::Unimplemented { feature }) => {
                    core.status = FrameHeaderParseStatus::UnsupportedUntilFeature {
                        feature_id: feature,
                    };
                    return Ok(());
                }
                Err(error) => return Err(error),
            };
    }

    let Some(film_grain_params_present) = seq.film_grain_params_present else {
        core.status = FrameHeaderParseStatus::UnsupportedUntilFeature {
            feature_id: FRAME_HEADER_INFO_FEATURE,
        };
        return Ok(());
    };
    let film_grain = parse_film_grain_config_with_reader(
        sr,
        FrameTailInput {
            coded_lossless: false,
            film_grain_params_present,
            single_picture_header_flag: seq.single_picture_header_flag,
            immediate_output_frame: core.immediate_output_frame.unwrap_or(false),
            implicit_output_frame: core.implicit_output_frame.unwrap_or(false),
        },
    )?;
    control.tip_film_grain = Some(film_grain);
    core.status = FrameHeaderParseStatus::InterHeaderComplete;
    Ok(())
}

/// Publishes control facts and converts EOF to `StoppedInsideInterControl`.
/// On success, preserves the tail parser status if it ran; otherwise records a coverage stop.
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

/// Builds the [`InterSeqView`](crate::headers::frame::inter::InterSeqView) the inter
/// control region consumes from the parsed sequence configuration. Shared by the
/// non-bridge inter path and the bridge path.
#[doc(hidden)]
pub fn build_inter_seq_view(seq: &CoreSeqView) -> crate::headers::frame::inter::InterSeqView {
    use crate::headers::frame::inter::InterSeqView;
    InterSeqView {
        num_ref_frames: seq.num_ref_frames,
        enable_short_refresh_frame_flags: seq.enable_short_refresh_frame_flags,
        explicit_ref_frame_map: seq.inter.explicit_ref_frame_map,
        enable_ref_frame_mvs: seq.inter.enable_ref_frame_mvs,
        enable_bru: seq.inter.enable_bru,
        enable_tip: seq.inter.enable_tip,
        enable_tip_output: seq.inter.enable_tip_output,
        enable_tip_hole_fill: seq.inter.enable_tip_hole_fill,
        enable_refinemv: seq.inter.enable_refinemv,
        enable_tip_refinemv: seq.inter.enable_tip_refinemv,
        seq_max_drl_bits_minus_1: seq.inter.seq_max_drl_bits_minus_1,
        allow_frame_max_drl_bits: seq.inter.allow_frame_max_drl_bits,
        seq_frame_motion_modes_present_flag: seq.inter.seq_frame_motion_modes_present_flag,
        seq_enabled_motion_modes: seq.inter.seq_enabled_motion_modes,
        enable_opfl_refine: seq.inter.enable_opfl_refine,
        max_mlayer_id: seq.max_mlayer_id,
        mlayer_dependency_map: seq.mlayer_dependency_map,
        tlayer_dependency_map: seq.tlayer_dependency_map,
        seq_force_screen_content_tools: seq.seq_force_screen_content_tools,
        seq_force_integer_mv: seq.seq_force_integer_mv,
        allow_frame_max_bvp_drl_bits: seq.allow_frame_max_bvp_drl_bits,
        frame_width_bits: seq.frame_width_bits,
        frame_height_bits: seq.frame_height_bits,
        sb_size: seq.tile.frame_sb_size(false),
    }
}

/// Parses a bridge frame's `frame_header_info()` reference-control region (AV2 § 5.18.2,
/// `IsBridge` arm). The reader is positioned just after `bridge_frame_ref_idx` (mirror
/// :4121); the bridge skips the non-bridge `frame_size_override_flag` / `order_hint` reads
/// (mirror :4353-4367) and enters the control region directly via
/// [`parse_inter_control_into`](crate::headers::frame::inter::parse_inter_control_into) with
/// `is_bridge == true`.
///
/// The bridge takes the `IsBridge` reference-control arms verbatim:
/// `primary_ref_frame = PRIMARY_REF_NONE` (mirror :4345, no bits),
/// `bridge_frame_overwrite_flag` f(1) (mirror :4425), the bridge `refresh_frame_flags`
/// arms (mirror :4489/:4533), `NumTotalRefs = 1` (mirror :4597),
/// `ref_frame_idx[0] = bridge_frame_ref_idx` (mirror :4615, no bits), and
/// `frame_size_with_bridge()` (mirror :4633, § 5.18.4.2). It then hits the
/// `IsBridge` early-return arm (mirror :4971/:5045). With the selected reference's
/// § 7.23 quantizer state available, the zero-bit bridge `tile_info()` layout, inherited
/// quantizer, and `film_grain_config()` are derived and the header completes. Missing
/// reference facts remain an unsupported stop, with parsed bridge facts preserved.
fn parse_bridge_inter_path<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    core: &mut FrameHeaderCore,
    seq: &CoreSeqView,
    bridge_frame_ref_idx: u32,
    reference_state: &FrameReferenceStateView<'_>,
    layer_ids: FrameLayerIds,
) -> Result<()> {
    use crate::headers::frame::inter::{
        InterFrameContext, InterStop, parse_inter_control_into_with_reader,
    };

    let inter_seq = build_inter_seq_view(seq);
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
        parse_inter_control_into_with_reader(
            sr,
            &inter_seq,
            &ctx,
            reference_state,
            false,
            &mut control,
        )?;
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
    seq: &CoreSeqView,
    control: &crate::headers::frame::inter::InterControl,
    bridge_frame_ref_idx: u32,
    reference_state: &FrameReferenceStateView<'_>,
) -> Result<()> {
    let Some(frame_size) = control.frame_size else {
        core.status = FrameHeaderParseStatus::UnsupportedUntilFeature {
            feature_id: FRAME_HEADER_INFO_FEATURE,
        };
        return Ok(());
    };
    let Some(index) = usize::try_from(bridge_frame_ref_idx).ok() else {
        core.status = FrameHeaderParseStatus::UnsupportedUntilFeature {
            feature_id: FRAME_HEADER_INFO_FEATURE,
        };
        return Ok(());
    };
    let quantizer = reference_state
        .ref_base_q_idx
        .and_then(|values| values.get(index))
        .copied()
        .zip(
            reference_state
                .ref_chroma_ac_deltas
                .and_then(|values| values.get(index))
                .copied(),
        );
    let Some((base_q_idx, [delta_q_u_ac, delta_q_v_ac])) = quantizer else {
        core.status = FrameHeaderParseStatus::UnsupportedUntilFeature {
            feature_id: FRAME_HEADER_INFO_FEATURE,
        };
        return Ok(());
    };

    core.tile_info = Some(parse_tile_info_with_reader(
        sr, &seq.tile, frame_size, false, true, false,
    )?);
    core.quantization_params = Some(QuantizationParams::inferred_tip(
        base_q_idx,
        delta_q_u_ac,
        delta_q_v_ac,
    ));

    let Some(film_grain_params_present) = seq.film_grain_params_present else {
        core.status = FrameHeaderParseStatus::UnsupportedUntilFeature {
            feature_id: FRAME_HEADER_INFO_FEATURE,
        };
        return Ok(());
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
    seq: &CoreSeqView,
    control: &crate::headers::frame::inter::InterControl,
    reference_state: &FrameReferenceStateView<'_>,
) -> Result<()> {
    let slot = control
        .bru_ref
        .and_then(|bru_ref| usize::try_from(bru_ref).ok())
        .and_then(|bru_ref| control.ref_frame_idx.get(bru_ref).copied())
        .and_then(|slot| usize::try_from(slot).ok());
    let quantizer = slot.and_then(|index| {
        reference_state
            .ref_base_q_idx
            .and_then(|values| values.get(index))
            .copied()
            .zip(
                reference_state
                    .ref_chroma_ac_deltas
                    .and_then(|values| values.get(index))
                    .copied(),
            )
    });
    let (Some((base_q_idx, [delta_q_u_ac, delta_q_v_ac])), Some(film_grain_params_present)) =
        (quantizer, seq.film_grain_params_present)
    else {
        core.status = FrameHeaderParseStatus::UnsupportedUntilFeature {
            feature_id: FRAME_HEADER_INFO_FEATURE,
        };
        return Ok(());
    };
    core.quantization_params = Some(QuantizationParams::inferred_tip(
        base_q_idx,
        delta_q_u_ac,
        delta_q_v_ac,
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
    seq: &CoreSeqView,
    bridge_frame_ref_idx: u32,
    reference_state: &FrameReferenceStateView<'_>,
) -> Result<()> {
    use crate::headers::frame::inter::{InterControl, InterStop, TipFrameMode};

    const PRIMARY_REF_NONE: u8 = 7;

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
        } else if seq.enable_short_refresh_frame_flags {
            if sr.read_flag("has_refresh_frame_flags")? {
                1u32.wrapping_shl(sr.read_bits("frame_to_refresh", ceil_log2(seq.num_ref_frames))?)
            } else {
                sr.inferred_u64("refresh_frame_flags", "!has_refresh_frame_flags", 0);
                0
            }
        } else {
            sr.read_bits("refresh_frame_flags", seq.num_ref_frames)?
        };
        control.refresh_frame_flags = Some(refresh_frame_flags);

        let bridge_max_width = sr
            .read_bits("bridge_frame_width_minus_1", seq.frame_width_bits)?
            .saturating_add(1);
        let bridge_max_height = sr
            .read_bits("bridge_frame_height_minus_1", seq.frame_height_bits)?
            .saturating_add(1);
        let index = usize::try_from(bridge_frame_ref_idx).ok();
        let reference_valid = index
            .and_then(|index| reference_state.ref_valid?.get(index))
            .copied()
            == Some(true);
        let reference_size = index.and_then(|index| {
            reference_state
                .ref_frame_width?
                .get(index)
                .copied()
                .zip(reference_state.ref_frame_height?.get(index).copied())
        });
        if reference_valid && let Some((reference_width, reference_height)) = reference_size {
            control.frame_size = Some(FrameSize::new(
                bridge_max_width.min(reference_width),
                bridge_max_height.min(reference_height),
            ));
        }

        let scc = parse_screen_content_params_with_reader(
            sr,
            seq.seq_force_screen_content_tools,
            seq.seq_force_integer_mv,
        )?;
        core.allow_screen_content_tools = Some(scc.allow_screen_content_tools);
        core.force_integer_mv = Some(scc.force_integer_mv);
        control.allow_screen_content_tools = Some(scc.allow_screen_content_tools);

        let intrabc = parse_intrabc_params_with_reader(sr, true, seq.allow_frame_max_bvp_drl_bits)?;
        core.allow_intrabc = Some(intrabc.allow_intrabc);
        core.intrabc = Some(intrabc);
        control.allow_intrabc = Some(intrabc.allow_intrabc);

        control.num_total_refs = Some(0);
        control.tip_frame_mode = Some(TipFrameMode::Disabled);
        control.primary_ref_frame = Some(PRIMARY_REF_NONE);
        control.disable_cdf_update = Some(true);

        let quantizer = index.and_then(|index| {
            reference_state
                .ref_base_q_idx?
                .get(index)
                .copied()
                .zip(reference_state.ref_chroma_ac_deltas?.get(index).copied())
        });
        if let (Some(frame_size), Some((base_q_idx, [delta_q_u_ac, delta_q_v_ac]))) =
            (control.frame_size, quantizer)
        {
            core.tile_info = Some(parse_tile_info_with_reader(
                sr, &seq.tile, frame_size, true, true, false,
            )?);
            core.quantization_params = Some(QuantizationParams::inferred_tip(
                base_q_idx,
                delta_q_u_ac,
                delta_q_v_ac,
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
    seq: &CoreSeqView,
    mfh: Option<&MfhFrameView>,
    single_picture: bool,
    reference_state: &FrameReferenceStateView<'_>,
    layer_ids: FrameLayerIds,
) -> Result<()> {
    let frame_type = core.frame_type.unwrap_or(FrameType::Key);
    let frame_size_override_flag = if single_picture {
        sr.inferred_bool(
            "frame_size_override_flag",
            "single_picture_header_flag",
            false,
        );
        false
    } else {
        sr.read_flag("frame_size_override_flag")?
    };
    core.frame_size_override_flag = Some(frame_size_override_flag);

    let order_hint_lsb = sr.read_bits("order_hint_lsb", seq.order_hint_bits)?;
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
        Some((seq.max_frame_width, seq.max_frame_height))
    } else {
        mfh.map(|view| view.default_dims)
    };
    core.frame_size = parse_frame_size_with_reader(
        sr,
        frame_size_override_flag,
        seq.frame_width_bits,
        seq.frame_height_bits,
        default_dims,
    )?;
    let scc = parse_screen_content_params_with_reader(
        sr,
        seq.seq_force_screen_content_tools,
        seq.seq_force_integer_mv,
    )?;
    core.allow_screen_content_tools = Some(scc.allow_screen_content_tools);
    core.force_integer_mv = Some(scc.force_integer_mv);
    let intrabc = parse_intrabc_params_with_reader(sr, true, seq.allow_frame_max_bvp_drl_bits)?;
    core.allow_intrabc = Some(intrabc.allow_intrabc);
    core.intrabc = Some(intrabc);

    core.disable_cdf_update = Some(sr.read_flag("disable_cdf_update")?);

    parse_intra_structures(sr, core, seq, mfh)
}

fn parse_intra_structures<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    core: &mut FrameHeaderCore,
    seq: &CoreSeqView,
    mfh: Option<&MfhFrameView>,
) -> Result<()> {
    let Some(frame_size) = core.frame_size else {
        core.status = FrameHeaderParseStatus::UnsupportedUntilFeature {
            feature_id: FRAME_HEADER_INFO_FEATURE,
        };
        return Ok(());
    };

    core.tile_info =
        match parse_tile_info_with_reader(sr, &seq.tile, frame_size, true, false, false) {
            Ok(tile_info) => Some(tile_info),
            Err(Error::Unimplemented { feature }) => {
                core.status = FrameHeaderParseStatus::UnsupportedUntilFeature {
                    feature_id: feature,
                };
                return Ok(());
            }
            Err(error) => return Err(error),
        };

    let quantization = parse_quantization_params_with_reader(sr, &seq.quant, false)?;
    core.quantization_params = Some(quantization);

    if !core.cur_mfh_id.is_zero() && mfh.is_none() {
        core.status = FrameHeaderParseStatus::UnsupportedUntilFeature {
            feature_id: FRAME_HEADER_INFO_FEATURE,
        };
        return Ok(());
    }
    let mfh_seg = mfh.and_then(|view| view.seg.as_ref());
    let segmentation = parse_segmentation_params_with_reader(sr, &seq.seg, mfh_seg)?;

    let qm = parse_setup_qm_params_with_reader(sr, &seq.quant, segmentation.segmentation_enabled)?;

    let delta_q = parse_delta_q_params_with_reader(sr, quantization.base_q_idx)?;

    core.lossless_info = Some(parse_lossless_info_with_reader(
        sr,
        &seq.quant,
        &quantization,
        &qm,
        delta_q,
        &segmentation,
        seq.seg.max_segments,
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
    seq: &CoreSeqView,
    mfh: Option<&MfhFrameView>,
    coded_lossless: bool,
) -> Result<()> {
    let mfh_deblocking = mfh.map(|view| &view.deblocking);
    core.deblocking_filter_params = Some(parse_deblocking_filter_params_with_reader(
        sr,
        coded_lossless,
        seq.quant.num_planes,
        seq.filter.df_par_bits_minus_2,
        false,
        mfh_deblocking,
    )?);

    let gdf = {
        let Some(tile_info) = core.tile_info.as_ref() else {
            core.status = FrameHeaderParseStatus::UnsupportedUntilFeature {
                feature_id: FRAME_HEADER_INFO_FEATURE,
            };
            return Ok(());
        };
        let geometry = GdfGeometry {
            sb_size: seq.tile.frame_sb_size(true),
            mi_cols: tile_info.mi_col_starts.last().copied().unwrap_or(0),
            mi_rows: tile_info.mi_row_starts.last().copied().unwrap_or(0),
            tile_cols: tile_info.tile_cols,
            tile_rows: tile_info.tile_rows,
            mi_col_starts: &tile_info.mi_col_starts,
            mi_row_starts: &tile_info.mi_row_starts,
        };
        parse_gdf_params_with_reader(sr, coded_lossless, seq.filter, geometry)?
    };
    core.gdf_params = Some(gdf);

    core.cdef_params = Some(parse_cdef_params_with_reader(
        sr,
        coded_lossless,
        seq.quant.num_planes,
        seq.filter,
    )?);

    let lr_geometry = LrGeometry::new(seq.tile.frame_sb_size(true), seq.chroma_format_idc);
    core.lr_params = Some(parse_lr_params_with_reader(
        sr,
        coded_lossless,
        seq.quant.num_planes,
        seq.restoration,
        lr_geometry,
    )?);

    core.ccso_params = Some(parse_ccso_params_with_reader(
        sr,
        coded_lossless,
        seq.quant.num_planes,
        seq.ccso,
    )?);

    parse_intra_tail_structures(sr, core, seq, coded_lossless)
}

fn parse_intra_tail_structures<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    core: &mut FrameHeaderCore,
    seq: &CoreSeqView,
    coded_lossless: bool,
) -> Result<()> {
    let Some(film_grain_params_present) = seq.film_grain_params_present else {
        core.status = FrameHeaderParseStatus::UnsupportedUntilFeature {
            feature_id: FRAME_HEADER_INFO_FEATURE,
        };
        return Ok(());
    };
    let input = FrameTailInput {
        coded_lossless,
        film_grain_params_present,
        single_picture_header_flag: seq.single_picture_header_flag,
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
    seq: &CoreSeqView,
    obu_type: ObuType,
    frame_type: FrameType,
) -> Result<u32> {
    if frame_type == FrameType::Key {
        if obu_type == ObuType::ClosedLoopKey && seq.max_mlayer_id == 0 {
            let mask = all_frames_mask(seq.num_ref_frames);
            sr.inferred_u64(
                "refresh_frame_flags",
                "obu_type == OBU_CLOSED_LOOP_KEY && max_mlayer_id == 0",
                u64::from(mask),
            );
            Ok(mask)
        } else if seq.enable_short_refresh_frame_flags {
            let frame_to_refresh =
                sr.read_bits("frame_to_refresh", ceil_log2(seq.num_ref_frames))?;
            Ok(1u32.wrapping_shl(frame_to_refresh))
        } else {
            sr.read_bits("refresh_frame_flags", seq.num_ref_frames)
        }
    } else if seq.enable_short_refresh_frame_flags {
        let has_refresh_frame_flags = sr.read_flag("has_refresh_frame_flags")?;
        if has_refresh_frame_flags {
            let frame_to_refresh =
                sr.read_bits("frame_to_refresh", ceil_log2(seq.num_ref_frames))?;
            Ok(1u32.wrapping_shl(frame_to_refresh))
        } else {
            sr.inferred_u64("refresh_frame_flags", "!has_refresh_frame_flags", 0);
            Ok(0)
        }
    } else {
        sr.read_bits("refresh_frame_flags", seq.num_ref_frames)
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod proptests;
