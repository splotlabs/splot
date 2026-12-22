// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Plan-only AV2 stream traversal over already parsed `splot-core` structures.

use core::fmt;

use splot_core::annexb::{AnnexBObuCursor, ObuEnvelope};
use splot_core::bitio::BitReader;
use splot_core::headers::sequence::{
    MLayerDependencyMap, TLayerDependencyMap, parse_sequence_header_general,
};
use splot_core::ivf::{IvfError, IvfHeader, IvfWarning};
use splot_core::obu::ObuHeader;
use splot_core::span::ByteOffset;
use splot_core::stream::BitstreamFormat;
use splot_core::types::{
    EmbeddedLayerId, ExtendedLayerId, GLOBAL_XLAYER_ID, ObuType, TemporalLayerId,
};

use crate::bitstream::byte_stream::SourceBytes;
pub use crate::bitstream::ops_plan::{OperatingPointSelection, OperatingPointTracker};
use crate::error::{DecodeError, Result};
use crate::{DecodeLimitName, DecodeOptions, UNSUPPORTED_FEATURE_RULE_ID};

/// Feature ID for parsed stream planning.
pub const DECODE_STREAM_STATE_FEATURE_ID: &str = "DECODE-STREAM-STATE-PLANNER";

pub_enums! {
    /// Caller-selected temporal enhancement layers to decode and emit.
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub enum TemporalLayerSelection { #[default] All, Target(TemporalLayerId), OutputMask(u8) }
    /// Caller-selected embedded enhancement layers to decode and emit.
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub enum EmbeddedLayerSelection { #[default] All, Target(EmbeddedLayerId), OutputMask(u8) }
    /// Caller-selected extended enhancement layers to decode and emit.
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub enum ExtendedLayerSelection { #[default] All, Target(ExtendedLayerId), OutputMask(u32) }
    /// Source kind for a planned OBU.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum DecodeObuSourceKind { AnnexB, Ivf }
    /// Role assigned to an accepted planned OBU.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum DecodePlannedObuRole {
        Global, UnselectedLayer, SelectedLayerState, FrameCandidate, FrameContinuation, InterFrameCandidate,
    }
    /// Source issue category recorded by the parsed stream planner.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum DecodeSourceIssueKind {
        AnnexBParseError, IvfContainerError, IvfFramePayloadError, IvfWarning, IvfUnsupportedCodec,
        SequenceHeaderParseError, SequenceHeaderConformanceError, FrameHeaderConformanceError,
        ObuPayloadParseError, FrameUnitConformanceError, TilePayloadParseError,
    }
    /// Stable reason a parsed stream is outside the planner tier.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum DecodeUnsupportedReason {
        InvalidLayerScope, NonBaseEmbeddedLayer, NonBaseExtendedLayer, MultistreamSelection,
    }
}

pub_structs! {
    #[derive(Clone, Copy, Debug)]
    struct LayerDependencyFilter {
        max_mlayer_id: EmbeddedLayerId, mlayer_dependency_map: MLayerDependencyMap,
        max_tlayer_id: TemporalLayerId, tlayer_dependency_map: TLayerDependencyMap,
        decode_tlayer_masks: [u8; 8], output_tlayer_masks: [u8; 8],
    }
    #[derive(Clone, Debug)]
    struct LayerFilters {
        default: LayerDependencyFilter,
        first: Option<(ExtendedLayerId, LayerDependencyFilter)>,
        rest: Vec<(ExtendedLayerId, LayerDependencyFilter)>,
    }
    #[derive(Clone, Debug)]
    pub(crate) struct ActiveLayerFilter {
        selection: DecodeLayerSelection, changed: bool, layers: LayerFilters, ops: Option<Box<OperatingPointTracker>>,
    }
    /// The decoded layer selection.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct DecodeLayerSelection {
        temporal_layer_id: TemporalLayerId, embedded_layer_id: EmbeddedLayerId, extended_layer_id: ExtendedLayerId,
        temporal_selection: TemporalLayerSelection, embedded_selection: EmbeddedLayerSelection, extended_selection: ExtendedLayerSelection,
    }
    /// Deterministic plan over accepted parsed-stream OBU metadata.
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct DecodeStreamPlan {
        format: BitstreamFormat, selected_layer: DecodeLayerSelection, input_len_bytes: u64,
        obus: Vec<DecodePlannedObu>, obu_count: u64, frame_candidate_count: u64, source_warnings: Vec<DecodeSourceIssue>,
    }
    /// IVF frame context for an OBU planned from an IVF payload.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct DecodeIvfFrameContext {
        frame_index: usize, frame_payload_offset: ByteOffset, frame_payload_size: u32, pts: u64,
    }
    /// One accepted OBU in a parsed stream plan.
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct DecodePlannedObu {
        index: u64, source_kind: DecodeObuSourceKind, ivf_frame: Option<DecodeIvfFrameContext>,
        offset: ByteOffset, size: u32, payload_len: u64, header: ObuHeader, role: DecodePlannedObuRole,
    }
    /// Source, container, or runtime bitstream issue observed while decoding.
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct DecodeSourceIssue {
        kind: DecodeSourceIssueKind, rule_id: Option<&'static str>, spec_section: Option<&'static str>,
        offset: Option<ByteOffset>, frame_index: Option<usize>, message: String,
    }
    /// Unsupported structure metadata for plan-only stream traversal.
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct DecodeUnsupportedStructure {
        reason: DecodeUnsupportedReason, obu_type: ObuType, offset: ByteOffset,
        spec_section: &'static str, message: &'static str,
    }
    pub(super) struct PlanBuilder {
        format: BitstreamFormat, first_selected_xlayer: Option<ExtendedLayerId>, layer_filter: ActiveLayerFilter,
        input_len_bytes: u64, limits: crate::DecodeLimits, obus: Vec<DecodePlannedObu>,
        traversed_obu_count: u64, frame_candidate_count: u64, saw_any_frame: bool,
        first_unsupported: Option<DecodeUnsupportedStructure>,
    }
    /// Classifies each OBU only when the decoder reaches it.
    pub(crate) struct CandidateScan {
        index: u64, frames: u64, saw_any_frame: bool, layer_filter: ActiveLayerFilter,
    }
}

macro_rules! fn_items {
    () => {};
    ($(#[$m:meta])* $vis:vis const fn $n:ident($($a:tt)*) -> $t:ty => $b:expr; $($r:tt)*) => {
        $(#[$m])* $vis const fn $n($($a)*) -> $t { $b }
        fn_items! { $($r)* }
    };
    ($(#[$m:meta])* $vis:vis fn $n:ident $(<$($lt:lifetime),+>)? ($($a:tt)*) -> $t:ty => $b:expr; $($r:tt)*) => {
        $(#[$m])* $vis fn $n $(<$($lt),+>)? ($($a)*) -> $t { $b }
        fn_items! { $($r)* }
    };
    ($(#[$m:meta])* $vis:vis fn $n:ident($($a:tt)*) => $b:block; $($r:tt)*) => {
        $(#[$m])* $vis fn $n($($a)*) $b
        fn_items! { $($r)* }
    };
}

macro_rules! impl_layer_sel {
    ($ty:ident, $err:ident, $max:literal, $tmsg:literal, $zmsg:literal $(, |$m:ident| $mcond:expr => $mmsg:literal)?) => {
        impl $ty {
            pub(crate) const fn validate(self) -> Result<()> {
                let reason = match self {
                    Self::Target(t) if t.get() > $max => $tmsg,
                    Self::OutputMask(0) => $zmsg,
                    $(Self::OutputMask($m) if $mcond => $mmsg,)?
                    _ => return Ok(()),
                };
                Err(DecodeError::$err { reason })
            }
        }
    };
}
impl_layer_sel!(TemporalLayerSelection, InvalidTemporalSelection, 3, "temporal layer target must be within 0..=3", "temporal output mask must select at least one temporal layer", |m| m > 0x0F => "temporal output mask must only set bits within 0..=3");
impl_layer_sel!(
    EmbeddedLayerSelection,
    InvalidEmbeddedSelection,
    7,
    "embedded layer target must be within 0..=7",
    "embedded output mask must select at least one embedded layer"
);
impl_layer_sel!(ExtendedLayerSelection, InvalidExtendedSelection, 30, "extended layer target must be within 0..=30", "extended output mask must select at least one extended layer", |m| (m & (1u32 << 31)) != 0 => "extended output mask must not select global xlayer 31");

impl TemporalLayerSelection {
    /// Selects only the temporal base layer (`obu_tlayer_id == 0`).
    pub const BASE_ONLY: Self = Self::Target(TemporalLayerId::BASE);
    fn_items! {
        pub(crate) const fn requested_output_mask(self) -> u8 => match self {
            Self::All => 0x0F,
            Self::Target(t) => if t.get() >= 3 { 0x0F } else { (1u8 << (t.get() + 1)) - 1 },
            Self::OutputMask(m) => m & 0x0F,
        };
    }
}

impl EmbeddedLayerSelection {
    /// Selects only the embedded base layer (`obu_mlayer_id == 0`).
    pub const BASE_ONLY: Self = Self::Target(EmbeddedLayerId::BASE);
    fn_items! {
        pub(crate) const fn requested_output_mask(self) -> u8 => match self {
            Self::All => u8::MAX,
            Self::Target(t) => if t.get() > 7 { 0 } else { 1u8 << t.get() },
            Self::OutputMask(m) => m,
        };
    }
}

impl ExtendedLayerSelection {
    pub_getters! {
        "Returns `true` when `xlayer` (`0..=30`) is selected for decode and emission."
        #[must_use] const fn is_xlayer_selected(self, xlayer: ExtendedLayerId) -> bool => {
            let id = xlayer.get();
            id <= 30 && match self { Self::All => true, Self::Target(t) => t.get() == id, Self::OutputMask(m) => (m & (1u32 << id)) != 0 }
        };
    }
}

impl LayerDependencyFilter {
    fn_items! {
        fn new(temporal: TemporalLayerSelection, embedded: EmbeddedLayerSelection) -> Self => {
            let (mm, tm) = (embedded.requested_output_mask(), temporal.requested_output_mask());
            let output_tlayer_masks = std::array::from_fn(|m| if mm & (1u8 << m) != 0 { tm } else { 0 });
            let (max_m, max_t) = (EmbeddedLayerId::from_bits(7), TemporalLayerId::from_bits(3));
            let mut filter = Self { max_mlayer_id: max_m, mlayer_dependency_map: MLayerDependencyMap::default_for(max_m), max_tlayer_id: max_t, tlayer_dependency_map: TLayerDependencyMap::default_for(max_t, max_m), decode_tlayer_masks: [0; 8], output_tlayer_masks };
            filter.recompute_masks();
            filter
        };
        fn set_output_tlayer_masks(&mut self, masks: [u8; 8]) => { self.output_tlayer_masks = masks; self.recompute_masks(); };
        fn apply_sequence_general(&mut self, g: &splot_core::headers::sequence::SequenceHeaderGeneral) => {
            (self.max_mlayer_id, self.mlayer_dependency_map, self.max_tlayer_id, self.tlayer_dependency_map) = (g.max_mlayer_id, g.mlayer_dependency_map, g.max_tlayer_id, g.tlayer_dependency_map);
            self.recompute_masks();
        };
        fn recompute_masks(&mut self) => {
            self.decode_tlayer_masks = splot_core::hls_state::ops::compute_decode_tlayer_masks(self.output_tlayer_masks, self.max_mlayer_id, self.max_tlayer_id, self.mlayer_dependency_map, &self.tlayer_dependency_map);
        };
        const fn mask_has(masks: [u8; 8], m: EmbeddedLayerId, t: TemporalLayerId) -> bool => m.get() <= 7 && t.get() <= 3 && (masks[m.get() as usize] & (1u8 << t.get())) != 0;
        const fn is_layer_selected(&self, m: EmbeddedLayerId, t: TemporalLayerId) -> bool => Self::mask_has(self.decode_tlayer_masks, m, t);
        const fn is_layer_output(&self, m: EmbeddedLayerId, t: TemporalLayerId) -> bool => Self::mask_has(self.output_tlayer_masks, m, t);
    }
}

impl LayerFilters {
    fn_items! {
        fn get(&self, xlayer: ExtendedLayerId) -> &LayerDependencyFilter => self.first.iter().chain(&self.rest).find(|(id, _)| *id == xlayer).map_or(&self.default, |(_, f)| f);
        fn get_or_insert(&mut self, xlayer: ExtendedLayerId) -> &mut LayerDependencyFilter => {
            let first = self.first.get_or_insert((xlayer, self.default));
            if first.0 == xlayer { return &mut first.1; }
            if let Some(i) = self.rest.iter().position(|(id, _)| *id == xlayer) { return &mut self.rest[i].1; }
            &mut self.rest.push_mut((xlayer, self.default)).1
        };
    }
}

impl ActiveLayerFilter {
    fn_items! {
        pub(crate) fn from_options(options: &DecodeOptions) -> Self => {
            let (temporal, embedded, op) = (options.temporal_layer_selection(), options.embedded_layer_selection(), options.operating_point_selection());
            Self {
                changed: false,
                selection: DecodeLayerSelection::BASE.with_temporal_selection(temporal).with_embedded_selection(embedded).with_extended_selection(options.extended_layer_selection()),
                layers: LayerFilters { default: LayerDependencyFilter::new(temporal, embedded), first: None, rest: Vec::new() },
                ops: (!op.is_none()).then(|| Box::new(OperatingPointTracker::from_valid_selection(op))),
            }
        };
        pub(crate) const fn extended_filtering_disabled(&self) -> bool => matches!(self.selection.extended_selection, ExtendedLayerSelection::All) && self.ops.is_none();
        pub(crate) fn is_xlayer_selected(&self, xlayer: ExtendedLayerId) -> bool => self.ops.as_ref().map_or_else(|| self.selection.extended_selection.is_xlayer_selected(xlayer), |ops| ops.is_xlayer_selected(xlayer));
        pub(crate) fn observe_envelope(&mut self, env: ObuEnvelope<'_>) -> Result<()> => {
            if OperatingPointTracker::accepts(&env) && let Some(ops) = &mut self.ops {
                ops.apply_obu(env)?;
                self.changed = true;
                if let Some(entries) = ops.resolved_entries() {
                    for &(xlayer, masks) in entries { self.layers.get_or_insert(xlayer).set_output_tlayer_masks(masks); }
                } else {
                    for (_, f) in self.layers.first.iter_mut().chain(&mut self.layers.rest) { f.set_output_tlayer_masks(self.layers.default.output_tlayer_masks); }
                }
                return Ok(());
            }
            let h = env.header;
            if h.obu_type != ObuType::SequenceHeader || h.extended_layer_id == GLOBAL_XLAYER_ID || h.temporal_layer_id != TemporalLayerId::BASE || h.embedded_layer_id != EmbeddedLayerId::BASE {
                return Ok(());
            }
            let mut reader = BitReader::new(env.payload, env.payload_offset());
            if let Ok(general) = parse_sequence_header_general(&mut reader) {
                let layers = self.layers.get_or_insert(h.extended_layer_id);
                let prev = layers.decode_tlayer_masks;
                layers.apply_sequence_general(&general);
                self.changed |= prev != layers.decode_tlayer_masks;
            }
            Ok(())
        };
        fn check_operating_point_for_frame(&self, xlayer: ExtendedLayerId, offset: ByteOffset) -> Result<()> => match &self.ops {
            Some(ops) if ops.should_fail_unavailable_frame(xlayer) => Err(ops.unavailable_error(offset)),
            _ => Ok(()),
        };
        pub(crate) fn ensure_operating_point_at_eof(&self, saw_frame: bool, offset: ByteOffset) -> Result<()> => match &self.ops {
            Some(ops) if saw_frame && !ops.ever_resolved() => Err(ops.unavailable_error(offset)),
            _ => Ok(()),
        };
        #[must_use] pub(crate) fn is_layer_output_for(&self, x: ExtendedLayerId, m: EmbeddedLayerId, t: TemporalLayerId) -> bool => self.is_xlayer_selected(x) && self.layers.get(x).is_layer_output(m, t);
        #[must_use] pub(crate) fn is_obu_selected(&self, h: ObuHeader) -> bool => {
            if h.obu_type.is_reserved() || matches!(h.obu_type, ObuType::TemporalDelimiter) { return true; }
            if h.extended_layer_id == GLOBAL_XLAYER_ID {
                if !h.obu_type.permits_global_xlayer() { return false; }
            } else if !self.is_xlayer_selected(h.extended_layer_id) {
                return false;
            }
            h.obu_type.requires_base_temporal_and_embedded_layer() || self.layers.get(h.extended_layer_id).is_layer_selected(h.embedded_layer_id, h.temporal_layer_id)
        };
    }
}

impl Default for DecodeLayerSelection {
    fn default() -> Self {
        Self {
            temporal_selection: TemporalLayerSelection::All,
            embedded_selection: EmbeddedLayerSelection::All,
            extended_selection: ExtendedLayerSelection::All,
            ..Self::BASE
        }
    }
}

impl DecodeLayerSelection {
    /// The base layer: temporal 0, embedded 0, extended 0.
    pub const BASE: Self = Self {
        temporal_layer_id: TemporalLayerId::from_bits(0),
        embedded_layer_id: EmbeddedLayerId::from_bits(0),
        extended_layer_id: ExtendedLayerId::from_bits(0),
        temporal_selection: TemporalLayerSelection::BASE_ONLY,
        embedded_selection: EmbeddedLayerSelection::BASE_ONLY,
        extended_selection: ExtendedLayerSelection::Target(ExtendedLayerId::from_bits(0)),
    };
    pub_getters! {
        "Returns the planner's base-layer selection." #[must_use] const fn base() -> Self => Self::BASE;
        "Selected temporal layer id." #[must_use] const fn temporal_layer_id(self) -> TemporalLayerId => self.temporal_layer_id;
        "Configured temporal-layer selection policy." #[must_use] const fn temporal_selection(self) -> TemporalLayerSelection => self.temporal_selection;
        "Selected embedded layer id." #[must_use] const fn embedded_layer_id(self) -> EmbeddedLayerId => self.embedded_layer_id;
        "Configured embedded-layer selection policy." #[must_use] const fn embedded_selection(self) -> EmbeddedLayerSelection => self.embedded_selection;
        "Selected extended layer id." #[must_use] const fn extended_layer_id(self) -> ExtendedLayerId => self.extended_layer_id;
        "Configured extended-layer selection policy." #[must_use] const fn extended_selection(self) -> ExtendedLayerSelection => self.extended_selection;
        "Returns a copy with the configured temporal-layer selection policy." #[must_use] const fn with_temporal_selection(mut self, s: TemporalLayerSelection) -> Self => { self.temporal_selection = s; self.temporal_layer_id = match s { TemporalLayerSelection::Target(t) => t, _ => TemporalLayerId::BASE }; self };
        "Returns a copy with the configured embedded-layer selection policy." #[must_use] const fn with_embedded_selection(mut self, s: EmbeddedLayerSelection) -> Self => { self.embedded_selection = s; self.embedded_layer_id = match s { EmbeddedLayerSelection::Target(t) => t, _ => EmbeddedLayerId::BASE }; self };
        "Returns a copy with the configured extended-layer selection policy." #[must_use] const fn with_extended_selection(mut self, s: ExtendedLayerSelection) -> Self => { self.extended_selection = s; self };
    }
}

impl DecodeStreamPlan {
    pub_getters! {
        "Source container format." #[must_use] const fn format(&self) -> BitstreamFormat => self.format;
        "Selected layer." #[must_use] const fn selected_layer(&self) -> DecodeLayerSelection => self.selected_layer;
        "Caller-supplied input length in bytes." #[must_use] const fn input_len_bytes(&self) -> u64 => self.input_len_bytes;
        "Count of planned OBUs." #[must_use] const fn obu_count(&self) -> u64 => self.obu_count;
        "Count of accepted frame candidates." #[must_use] const fn frame_candidate_count(&self) -> u64 => self.frame_candidate_count;
        "Planned OBUs in deterministic source order." fn obus(&self) -> core::slice::Iter<'_, DecodePlannedObu> => self.obus.iter();
        "Non-fatal source/container warnings carried into the plan." #[must_use] fn source_warnings(&self) -> &[DecodeSourceIssue] => &self.source_warnings;
    }
    /// Accepted frame candidates of any kind (key or inter), in deterministic source order.
    #[cfg(test)]
    pub fn frame_candidates_all(&self) -> impl Iterator<Item = &DecodePlannedObu> {
        self.obus.iter().filter(|obu| obu.role.is_frame_candidate())
    }
}

impl DecodeIvfFrameContext {
    fn_items! {
        pub(crate) const fn new(frame_index: usize, frame_payload_offset: ByteOffset, frame_payload_size: u32, pts: u64) -> Self => Self { frame_index, frame_payload_offset, frame_payload_size, pts };
    }
    pub_getters! {
        "Zero-based IVF frame index." #[must_use] const fn frame_index(self) -> usize => self.frame_index;
        "Absolute offset of the IVF frame payload." #[must_use] const fn frame_payload_offset(self) -> ByteOffset => self.frame_payload_offset;
        "Declared IVF frame payload size." #[must_use] const fn frame_payload_size(self) -> u32 => self.frame_payload_size;
        "IVF presentation timestamp metadata." #[must_use] const fn pts(self) -> u64 => self.pts;
    }
}

impl DecodePlannedObuRole {
    pub_getters! {
        "Whether this role is a frame candidate (key or inter) decoded into an output frame."
        #[must_use] const fn is_frame_candidate(self) -> bool => matches!(self, Self::FrameCandidate | Self::InterFrameCandidate);
        "Whether this role carries tile data for an already-open coded frame."
        #[must_use] const fn is_frame_continuation(self) -> bool => matches!(self, Self::FrameContinuation);
    }
}

impl DecodePlannedObu {
    fn_items! {
        const fn new(index: u64, source_kind: DecodeObuSourceKind, ivf_frame: Option<DecodeIvfFrameContext>, env: ObuEnvelope<'_>, role: DecodePlannedObuRole) -> Self => Self { index, source_kind, ivf_frame, offset: env.offset, size: env.size, payload_len: env.payload.len() as u64, header: env.header, role };
        fn end(&self) -> u64 => self.offset.get().saturating_add(u64::from(self.size));
    }
    pub_getters! {
        "Zero-based OBU index in the plan." #[must_use] const fn index(&self) -> u64 => self.index;
        "Source kind for this OBU." #[must_use] const fn source_kind(&self) -> DecodeObuSourceKind => self.source_kind;
        "IVF context when the OBU came from an IVF frame payload." #[must_use] const fn ivf_frame(&self) -> Option<DecodeIvfFrameContext> => self.ivf_frame;
        "Absolute byte offset of the OBU header." #[must_use] const fn offset(&self) -> ByteOffset => self.offset;
        "Declared OBU size in bytes, including the OBU header." #[must_use] const fn size(&self) -> u32 => self.size;
        "OBU payload length in bytes." #[must_use] const fn payload_len(&self) -> u64 => self.payload_len;
        "Parsed OBU header." #[must_use] const fn header(&self) -> ObuHeader => self.header;
        "Parsed OBU type." #[must_use] const fn obu_type(&self) -> ObuType => self.header.obu_type;
        "Planner role for this OBU." #[must_use] const fn role(&self) -> DecodePlannedObuRole => self.role;
    }
}

macro_rules! issue_ctors {
    ($($name:ident => $kind:ident;)*) => {$(pub(crate) const fn $name(offset: ByteOffset, spec: &'static str, msg: String) -> Self { Self::new(DecodeSourceIssueKind::$kind, None, Some(spec), Some(offset), None, msg) })*};
    (framed $($name:ident => $kind:ident;)*) => {$(pub(crate) const fn $name(offset: ByteOffset, frame: Option<usize>, spec: &'static str, msg: String) -> Self { Self::new(DecodeSourceIssueKind::$kind, None, Some(spec), Some(offset), frame, msg) })*};
}

impl DecodeSourceIssue {
    fn_items! {
        const fn new(kind: DecodeSourceIssueKind, rule_id: Option<&'static str>, spec_section: Option<&'static str>, offset: Option<ByteOffset>, frame_index: Option<usize>, message: String) -> Self => Self { kind, rule_id, spec_section, offset, frame_index, message };
    }
    pub(crate) const fn unit_rule(
        rule_id: &'static str,
        offset: Option<ByteOffset>,
        spec: &'static str,
        msg: String,
    ) -> Self {
        Self::new(
            DecodeSourceIssueKind::FrameUnitConformanceError,
            Some(rule_id),
            Some(spec),
            offset,
            None,
            msg,
        )
    }
    issue_ctors! { sequence_header_parse => SequenceHeaderParseError; sequence_header_conformance => SequenceHeaderConformanceError; obu_payload_parse => ObuPayloadParseError; tile_payload => TilePayloadParseError; }
    issue_ctors! { framed frame_header_conformance => FrameHeaderConformanceError; frame_unit_conformance => FrameUnitConformanceError; }
    pub_getters! {
        "Source issue category." #[must_use] const fn kind(&self) -> DecodeSourceIssueKind => self.kind;
        "Source parser rule id, when the parser exposes one." #[must_use] const fn rule_id(&self) -> Option<&'static str> => self.rule_id;
        "AV2 section associated with the issue, when known." #[must_use] const fn spec_section(&self) -> Option<&'static str> => self.spec_section;
        "Source byte offset, when known." #[must_use] const fn offset(&self) -> Option<ByteOffset> => self.offset;
        "IVF frame index, when the issue is frame-local." #[must_use] const fn frame_index(&self) -> Option<usize> => self.frame_index;
        "Human-readable source parser message." #[must_use] fn message(&self) -> &str => &self.message;
    }
}

impl fmt::Display for DecodeSourceIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.rule_id, self.offset, self.frame_index) {
            (Some(r), Some(o), Some(fi)) => write!(
                f,
                "{:?} ({r}) in IVF frame {fi} at byte {o}: {}",
                self.kind, self.message
            ),
            (Some(r), Some(o), None) => {
                write!(f, "{:?} ({r}) at byte {o}: {}", self.kind, self.message)
            }
            (_, _, Some(fi)) => write!(f, "{:?} in IVF frame {fi}: {}", self.kind, self.message),
            _ => write!(f, "{:?}: {}", self.kind, self.message),
        }
    }
}

/// Generates an exhaustive `const fn as_str(self) -> &'static str` label mapping.
#[macro_export]
macro_rules! impl_reason_labels {
    ($vis:vis $name:ident { $($variant:ident => $label:literal),+ $(,)? }) => {
        impl $name {
            /// Stable snake-case label.
            #[must_use]
            $vis const fn as_str(self) -> &'static str { match self { $(Self::$variant => $label),+ } }
        }
    };
}

impl_reason_labels!(pub DecodeUnsupportedReason {
    InvalidLayerScope => "invalid_layer_scope", NonBaseEmbeddedLayer => "non_base_embedded_layer",
    NonBaseExtendedLayer => "non_base_extended_layer", MultistreamSelection => "multistream_selection",
});
impl_reason_labels!(pub DecodeSourceIssueKind {
    AnnexBParseError => "annex_b_parse_error", IvfContainerError => "ivf_container_error",
    IvfFramePayloadError => "ivf_frame_payload_error", IvfWarning => "ivf_warning",
    IvfUnsupportedCodec => "ivf_unsupported_codec", SequenceHeaderParseError => "sequence_header_parse_error",
    SequenceHeaderConformanceError => "sequence_header_conformance_error", FrameHeaderConformanceError => "frame_header_conformance_error",
    ObuPayloadParseError => "obu_payload_parse_error", FrameUnitConformanceError => "frame_unit_conformance_error",
    TilePayloadParseError => "tile_payload_parse_error",
});

macro_rules! impl_display_as_str {
    ($($t:ty),+) => {$(impl fmt::Display for $t { fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(self.as_str()) } })+};
}
impl_display_as_str!(DecodeSourceIssueKind, DecodeUnsupportedReason);

impl DecodeUnsupportedStructure {
    pub_getters! {
        "Stable decoder diagnostic rule id for diagnostic adaptation." #[must_use] const fn rule_id(&self) -> &'static str => UNSUPPORTED_FEATURE_RULE_ID;
        "Feature ID that owns this unsupported planner result." #[must_use] const fn feature_id(&self) -> &'static str => DECODE_STREAM_STATE_FEATURE_ID;
        "Stable unsupported reason." #[must_use] const fn reason(&self) -> DecodeUnsupportedReason => self.reason;
        "OBU type that triggered the unsupported result." #[must_use] const fn obu_type(&self) -> ObuType => self.obu_type;
        "OBU byte offset that triggered the unsupported result." #[must_use] const fn offset(&self) -> ByteOffset => self.offset;
        "AV2 spec section associated with the unsupported result." #[must_use] const fn spec_section(&self) -> &'static str => self.spec_section;
        "Human-readable unsupported result." #[must_use] const fn message(&self) -> &'static str => self.message;
    }
}

impl fmt::Display for DecodeUnsupportedStructure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} at byte {} for {}: {}",
            self.reason,
            self.offset,
            self.obu_type.spec_name(),
            self.message
        )
    }
}

impl PlanBuilder {
    fn_items! {
        pub(super) fn new(format: BitstreamFormat, input_len_bytes: u64, options: &DecodeOptions) -> Result<Self> => {
            options.validate_selections()?;
            let limits = options.limits();
            limits.ensure(DecodeLimitName::MaxInputBytes, input_len_bytes)?;
            Ok(Self { format, first_selected_xlayer: None, layer_filter: ActiveLayerFilter::from_options(options), input_len_bytes, limits, obus: Vec::new(), traversed_obu_count: 0, frame_candidate_count: 0, saw_any_frame: false, first_unsupported: None })
        };
        pub(super) fn read_obus(&mut self, bytes: &[u8], frame: Option<DecodeIvfFrameContext>, roles: &mut Vec<DecodePlannedObuRole>) -> Result<Option<splot_core::Error>> => {
            let base = frame.map_or(ByteOffset::new(0), DecodeIvfFrameContext::frame_payload_offset);
            let mut cursor = AnnexBObuCursor::new(bytes, base);
            while cursor.has_remaining() {
                self.traversed_obu_count = self.traversed_obu_count.saturating_add(1);
                self.ensure_limit(DecodeLimitName::MaxObus, self.traversed_obu_count)?;
                match cursor.next_obu() {
                    Ok(Some(obu)) => if let Some(role) = self.classify(obu)? { roles.push(role); },
                    Ok(None) => break,
                    Err(err) => return Ok(Some(err)),
                }
            }
            if self.first_unsupported.is_none() {
                let src = match self.format { BitstreamFormat::AnnexB => DecodeObuSourceKind::AnnexB, BitstreamFormat::Ivf => DecodeObuSourceKind::Ivf };
                let mut cursor = AnnexBObuCursor::new(bytes, base);
                for role in roles.drain(..) {
                    match cursor.next_obu() {
                        Ok(Some(obu)) => self.obus.push(DecodePlannedObu::new(self.obus.len() as u64, src, frame, obu, role)),
                        Ok(None) => break,
                        Err(err) => return Ok(Some(err)),
                    }
                }
            } else {
                roles.clear();
            }
            Ok(None)
        };
        fn ensure_limit(&mut self, name: DecodeLimitName, count: u64) -> Result<()> => {
            if let Err(source) = self.limits.ensure(name, count) {
                return Err(self.first_unsupported.take().map_or_else(|| source.into(), |unsupported| DecodeError::UnsupportedStructure { unsupported }));
            }
            Ok(())
        };
        fn classify(&mut self, env: ObuEnvelope<'_>) -> Result<Option<DecodePlannedObuRole>> => {
            self.saw_any_frame |= is_coded_frame_obu(env.header.obu_type);
            let role = match classify_obu(env, &mut self.layer_filter) {
                Ok(role) => role,
                Err(DecodeError::UnsupportedStructure { unsupported }) => { self.first_unsupported.get_or_insert(unsupported); return Ok(None); }
                Err(err) => return Err(err),
            };
            let xl = env.header.extended_layer_id;
            if self.first_selected_xlayer.is_none() && xl != GLOBAL_XLAYER_ID && self.layer_filter.is_xlayer_selected(xl) { self.first_selected_xlayer = Some(xl); }
            if role.is_frame_candidate() {
                self.frame_candidate_count = self.frame_candidate_count.saturating_add(1);
                self.ensure_limit(DecodeLimitName::MaxFramesToDecode, self.frame_candidate_count)?;
            }
            Ok(self.first_unsupported.is_none().then_some(role))
        };
        pub(super) fn finish(self, warnings: &[IvfWarning]) -> Result<DecodeStreamPlan> => {
            if let Some(unsupported) = self.first_unsupported { return Err(DecodeError::UnsupportedStructure { unsupported }); }
            self.layer_filter.ensure_operating_point_at_eof(self.saw_any_frame, ByteOffset::new(self.input_len_bytes))?;
            Ok(DecodeStreamPlan {
                format: self.format,
                selected_layer: DecodeLayerSelection { extended_layer_id: self.first_selected_xlayer.unwrap_or(DecodeLayerSelection::BASE.extended_layer_id), ..self.layer_filter.selection },
                input_len_bytes: self.input_len_bytes, obu_count: self.obus.len() as u64, obus: self.obus,
                frame_candidate_count: self.frame_candidate_count, source_warnings: warnings.iter().map(issue_from_ivf_warning).collect(),
            })
        };
    }
}

impl CandidateScan {
    fn_items! {
        pub(crate) fn new(options: &DecodeOptions) -> Self => Self { index: 0, frames: 0, saw_any_frame: false, layer_filter: ActiveLayerFilter::from_options(options) };
        pub(crate) const fn layer_filter(&self) -> &ActiveLayerFilter => &self.layer_filter;
        pub(crate) const fn selection_changed(&self) -> bool => self.layer_filter.changed;
        pub(crate) fn finish_eof(&self, offset: ByteOffset) -> Result<()> => self.layer_filter.ensure_operating_point_at_eof(self.saw_any_frame, offset);
        pub(crate) fn next<'a>(&mut self, obus: impl Iterator<Item = Result<ObuEnvelope<'a>>>, ivf_frame: Option<DecodeIvfFrameContext>, limits: crate::DecodeLimits) -> Result<Option<DecodePlannedObu>> => {
            self.layer_filter.changed = false;
            for env in obus {
                let env = env?;
                let role = classify_obu(env, &mut self.layer_filter)?;
                self.saw_any_frame |= is_coded_frame_obu(env.header.obu_type);
                self.index += 1;
                limits.ensure(DecodeLimitName::MaxObus, self.index)?;
                if role.is_frame_candidate() {
                    self.frames += 1;
                    limits.ensure(DecodeLimitName::MaxFramesToDecode, self.frames)?;
                    let src = if ivf_frame.is_some() { DecodeObuSourceKind::Ivf } else { DecodeObuSourceKind::AnnexB };
                    return Ok(Some(DecodePlannedObu::new(self.index - 1, src, ivf_frame, env, role)));
                }
            }
            Ok(None)
        };
    }
}

fn_items! {
    pub(crate) const fn is_coded_frame_obu(kind: ObuType) -> bool => kind.is_regular_frame() || kind.is_leading_frame() || matches!(kind, ObuType::ClosedLoopKey);
    /// A tile group continues an open frame when its first payload bit is zero (§ 5.19).
    pub(crate) fn is_tile_group_continuation(env: &ObuEnvelope<'_>) -> bool => env.header.obu_type.is_tile_group() && env.payload.first().is_some_and(|b| b & 0x80 == 0);
    pub(super) fn payload_error(frame: Option<usize>, error: &splot_core::Error) -> DecodeError => DecodeError::MalformedSource {
        issue: issue_from_core_error(if frame.is_some() { DecodeSourceIssueKind::IvfFramePayloadError } else { DecodeSourceIssueKind::AnnexBParseError }, frame, error),
    };
    fn classify_obu(env: ObuEnvelope<'_>, layer_filter: &mut ActiveLayerFilter) -> Result<DecodePlannedObuRole> => {
        let (h, ty) = (env.header, env.header.obu_type);
        if ty.is_reserved() { return Ok(DecodePlannedObuRole::Global); }
        let bad = |spec_section, message| Err(DecodeError::UnsupportedStructure { unsupported: DecodeUnsupportedStructure { reason: DecodeUnsupportedReason::InvalidLayerScope, obu_type: ty, offset: env.offset, spec_section, message } });
        if ty.requires_global_xlayer() && h.extended_layer_id != GLOBAL_XLAYER_ID { return bad("6.2.2", "this OBU type must use the AV2 global extended layer id"); }
        if h.extended_layer_id == GLOBAL_XLAYER_ID && !ty.permits_global_xlayer() { return bad("6.2.2", "this OBU type is not permitted to use the AV2 global extended layer id"); }
        if ty == ObuType::Msdo && (h.temporal_layer_id != TemporalLayerId::BASE || h.embedded_layer_id != EmbeddedLayerId::BASE) { return bad("6.6", "OBU_MSDO must use obu_tlayer_id == 0 and obu_mlayer_id == 0"); }
        if ty == ObuType::TemporalDelimiter { return Ok(DecodePlannedObuRole::Global); }
        layer_filter.observe_envelope(env)?;
        if is_coded_frame_obu(ty) { layer_filter.check_operating_point_for_frame(h.extended_layer_id, env.offset)?; }
        if !layer_filter.is_obu_selected(h) { return Ok(DecodePlannedObuRole::UnselectedLayer); }
        Ok(match ty {
            ObuType::Padding | ObuType::Msdo => DecodePlannedObuRole::Global,
            _ if is_tile_group_continuation(&env) => DecodePlannedObuRole::FrameContinuation,
            ObuType::ClosedLoopKey | ObuType::OpenLoopKey => DecodePlannedObuRole::FrameCandidate,
            t if is_coded_frame_obu(t) => DecodePlannedObuRole::InterFrameCandidate,
            ObuType::OperatingPointSet | ObuType::LayerConfigurationRecord | ObuType::AtlasSegment if h.extended_layer_id == GLOBAL_XLAYER_ID => DecodePlannedObuRole::Global,
            _ => DecodePlannedObuRole::SelectedLayerState,
        })
    };
    /// The tile-group OBUs in `bytes` that continue `candidate`'s coded frame, skipping padding, up to the end of its IVF frame record.
    pub(crate) fn tile_group_continuations<'a>(bytes: SourceBytes<'a>, candidate: &DecodePlannedObu) -> impl Iterator<Item = (DecodePlannedObu, ObuEnvelope<'a>)> => {
        let end = candidate.ivf_frame.map_or(bytes.end(), |f| f.frame_payload_offset.get().saturating_add(u64::from(f.frame_payload_size)).min(bytes.end()));
        let from = candidate.end();
        let mut cursor = AnnexBObuCursor::new(bytes.get(from, end).unwrap_or_default(), ByteOffset::new(from));
        core::iter::from_fn(move || cursor.next_obu().ok().flatten())
            .enumerate()
            .filter(|(_, env)| env.header.obu_type != ObuType::Padding)
            .take_while(move |(_, env)| {
                let (h, ch) = (env.header, candidate.header);
                h.obu_type == ch.obu_type && h.temporal_layer_id == ch.temporal_layer_id && h.embedded_layer_id == ch.embedded_layer_id && h.extended_layer_id == ch.extended_layer_id && is_tile_group_continuation(env)
            })
            .map(move |(off, env)| (DecodePlannedObu::new(candidate.index + 1 + off as u64, candidate.source_kind, candidate.ivf_frame, env, DecodePlannedObuRole::FrameContinuation), env))
    };
    pub(crate) fn issue_from_core_error(kind: DecodeSourceIssueKind, frame: Option<usize>, error: &splot_core::Error) -> DecodeSourceIssue => DecodeSourceIssue::new(kind, None, None, error.byte_offset(), frame, error.to_string());
    pub(crate) fn issue_from_ivf_error(error: &IvfError) -> DecodeSourceIssue => {
        let frame = match error { IvfError::TruncatedFrameHeader { frame_index, .. } | IvfError::TruncatedFramePayload { frame_index, .. } => Some(*frame_index), _ => None };
        DecodeSourceIssue::new(DecodeSourceIssueKind::IvfContainerError, Some(error.rule_id()), None, Some(error.offset()), frame, error.to_string())
    };
    fn issue_from_ivf_warning(warning: &IvfWarning) -> DecodeSourceIssue => {
        let frame = match warning { IvfWarning::TrailingPartialFrameHeader { frame_index, .. } => Some(*frame_index), _ => None };
        DecodeSourceIssue::new(DecodeSourceIssueKind::IvfWarning, Some(warning.rule_id()), None, Some(warning.offset()), frame, warning.to_string())
    };
    pub(super) fn check_ivf_codec(header: IvfHeader) -> Result<()> => {
        let [b0, b1, b2, b3] = header.fourcc;
        if header.fourcc == *b"AV02" { return Ok(()); }
        Err(DecodeError::MalformedSource { issue: DecodeSourceIssue::new(DecodeSourceIssueKind::IvfUnsupportedCodec, Some("decode/unsupported-ivf-codec"), None, Some(ByteOffset::new(8)), None, format!("IVF codec fourcc 0x{b0:02X}{b1:02X}{b2:02X}{b3:02X} is not AV02")) })
    };
    pub(super) fn ivf_frame_context(frame: splot_core::ivf::IvfFrame<'_>) -> DecodeIvfFrameContext => DecodeIvfFrameContext::new(frame.index, frame.payload_offset, frame.size, frame.pts);
}

#[cfg(test)]
mod tests;
