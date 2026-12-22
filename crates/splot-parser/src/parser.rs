// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! OBU parsing with the stream state that later OBUs refer to (AV2 § 7.3).

use crate::access::{AccessDependency, RandomAccess, RandomAccessKind, UnitAccess};
use crate::content::{ContentReset, ContentState, EffectiveContentInterpretation};
use crate::frame_unit::{FrameBoundary, FrameUnitSegmenter, SegRole, StructureFact, frame_output};
use crate::info::StreamInfo;
use crate::obus::{Obu, Obus};
use crate::references::PendingRefresh;
use splot_core::annexb::ObuEnvelope;
use splot_core::bitio::BitReader;
use splot_core::error::Result;
use splot_core::headers::frame::{
    FrameHeaderCore, FrameHeaderPrefix, ReferenceHeaderState, init_core_from_prefix,
    parse_core_body_observed,
};
use splot_core::headers::sequence::{MAX_SEQ_NUM, SequenceHeader, SequenceHeaderId};
use splot_core::hls::MfhId;
use splot_core::hls_state::ancillary::MfhSlotTable;
use splot_core::obu::{FramePayloadPrefix, ObuPayload, ParsedObu, PayloadStatus};
use splot_core::span::ByteOffset;
use splot_core::syntax::{NoopObserver, SyntaxObserver};
use splot_core::types::{EmbeddedLayerId, ExtendedLayerId, ObuType, XLayerSet};

/// A sequence header that frames can refer to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredSequenceHeader {
    /// The parsed syntax.
    pub header: SequenceHeader,
    /// Header offset of the OBU. `None` for a header from [`Parser::provide_sequence_header`].
    pub offset: Option<ByteOffset>,
}

/// The sequence header that an OBU supplies or refers to (AV2 § 7.3.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SequenceReference {
    /// The parser has the sequence header.
    Available(SequenceHeaderId),
    /// The parser has no sequence header with this ID.
    Unavailable(u32),
    /// The sequence header ID is out of range.
    IdOutOfRange(u32),
    /// The parser has no multi-frame header with this ID.
    MultiFrameHeaderUnavailable(MfhId),
    /// The multi-frame header ID is out of range.
    MultiFrameHeaderIdOutOfRange(MfhId),
}

impl SequenceReference {
    /// The ID of the sequence header when it is available.
    pub const fn id(self) -> Option<SequenceHeaderId> {
        match self {
            Self::Available(id) => Some(id),
            _ => None,
        }
    }
}

/// The state that a frame OBU adds to the stream.
#[derive(Debug)]
pub struct FrameFacts {
    /// `FirstPictureInTU` (AV2 § 5.18.2): no earlier frame OBU of the layer in this temporal unit.
    pub first_picture_in_tu: bool,
    /// The relation to the coded frame units of the layer. `None` for the global layer.
    pub boundary: Option<FrameBoundary>,
    /// Whether the frame is output. `None` when the parsed syntax does not show it. The active
    /// sequence header decides this for a bridge frame, also when the frame refers to a header
    /// that is not available.
    pub output: Option<bool>,
    /// The active sequence header of the layer before this OBU.
    pub previous_sequence: Option<SequenceHeaderId>,
    /// The frame header up to the limit of the modeled syntax. `None` when the OBU has no frame
    /// header or when its sequence header is not available.
    pub header: Option<Result<Box<FrameHeaderCore>>>,
}

impl FrameFacts {
    /// The frame header when its syntax parsed without an error.
    pub fn core(&self) -> Option<&FrameHeaderCore> {
        self.header.as_ref()?.as_deref().ok()
    }
}

/// One parsed OBU and its effect on the stream state.
#[derive(Debug)]
#[non_exhaustive]
pub struct ObuFacts<'a> {
    /// Index of the temporal unit that has this OBU, from zero.
    pub temporal_unit: u64,
    /// The payload syntax and the result of the payload end.
    pub payload: Result<ObuPayload<'a>>,
    /// The sequence header that this OBU supplies to the layer, or that its frame header or
    /// multi-frame header refers to.
    pub sequence: Option<SequenceReference>,
    /// The sequence header that this sequence header OBU replaced.
    pub replaced: Option<Box<StoredSequenceHeader>>,
    /// The facts of a frame OBU.
    pub frame: Option<FrameFacts>,
    /// Departures from the frame unit structure that this OBU shows.
    pub structure: Vec<StructureFact>,
    /// The facts of the temporal unit that this global temporal delimiter ends.
    pub previous_unit: Option<UnitFacts>,
}

/// The facts that only the end of a temporal unit shows.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct UnitFacts {
    /// Departures of incomplete frame units.
    pub structure: Vec<StructureFact>,
    /// The extended layers whose [`StreamInfo`] changed in the unit.
    pub changed_layers: XLayerSet,
    /// The extended layers for which the unit is a random access point, in order.
    pub random_access: Vec<RandomAccess>,
}

impl ObuFacts<'_> {
    /// The frame header fields that the parser reads without a sequence header.
    pub fn frame_header_prefix(&self) -> Option<&FrameHeaderPrefix> {
        Some(self.frame_header_prefix_and_bits()?.0)
    }
    fn is_later_tile_group(&self) -> bool {
        matches!(
            &self.payload,
            Ok(ObuPayload {
                syntax: PayloadStatus::PrefixParsed {
                    prefix: FramePayloadPrefix::TileGroup(group),
                    ..
                },
                ..
            }) if !group.is_first_tile_group
        )
    }
    fn frame_header_prefix_and_bits(&self) -> Option<(&FrameHeaderPrefix, u64)> {
        match &self.payload {
            Ok(ObuPayload {
                syntax: PayloadStatus::PrefixParsed { prefix, .. },
                ..
            }) => prefix.frame_header(),
            _ => None,
        }
    }
}

#[derive(Debug, Default)]
struct LayerState {
    sequences: [Option<Box<StoredSequenceHeader>>; MAX_SEQ_NUM as usize],
    active: Option<SequenceHeaderId>,
    multi_frame_headers: MfhSlotTable,
    references: Option<ReferenceHeaderState>,
    content: ContentState,
    /// The sequence header configuration of the last frame in the current temporal unit, and
    /// the highest embedded layer.
    configured: Option<(StreamInfo, u8)>,
    /// The configuration of each embedded layer after the last complete temporal unit.
    info: Vec<StreamInfo>,
}

impl LayerState {
    fn sequence(&self, id: SequenceHeaderId) -> Option<&StoredSequenceHeader> {
        self.sequences[usize::from(id.get())].as_deref()
    }
    fn reference(&self, id: u32) -> SequenceReference {
        match SequenceHeaderId::try_new(id) {
            None => SequenceReference::IdOutOfRange(id),
            Some(sid) if self.sequence(sid).is_some() => SequenceReference::Available(sid),
            Some(_) => SequenceReference::Unavailable(id),
        }
    }
    /// Applies the configuration of a complete temporal unit. Returns whether it changed.
    fn end_temporal_unit(&mut self, external: bool) -> bool {
        self.content.end_temporal_unit(external);
        let Some((info, max_mlayer)) = self.configured.take() else {
            return false;
        };
        let info: Vec<_> = (0..=max_mlayer)
            .map(|m| info.with_content(&self.content.effective(EmbeddedLayerId::from_bits(m))))
            .collect();
        let changed = info != self.info;
        self.info = info;
        changed
    }
    fn frame_reference(&self, prefix: &FrameHeaderPrefix) -> Option<SequenceReference> {
        let id = prefix.cur_mfh_id;
        if id.is_zero() {
            return prefix
                .seq_header_id_in_frame_header
                .map(|id| self.reference(id));
        }
        Some(if !id.in_range() {
            SequenceReference::MultiFrameHeaderIdOutOfRange(id)
        } else if let Some(record) = self.multi_frame_headers.get(id) {
            self.reference(u32::from(record.mfh_seq_header_id.get()))
        } else {
            SequenceReference::MultiFrameHeaderUnavailable(id)
        })
    }
}

/// Parses the OBUs of one stream in order.
///
/// The parser keeps the headers, the reference slots and the open frame units that later OBUs
/// refer to. It does not keep OBUs or payload bytes. Malformed syntax is a fact, not a failure:
/// the parser continues with the next OBU.
///
/// A consumer that needs only framing uses [`Obus`], which has no state and reads no payload.
#[derive(Debug, Default)]
pub struct Parser {
    hdr: Option<Box<crate::hdr::HdrState>>,
    layers: [Option<Box<LayerState>>; 32],
    pictures_in_tu: XLayerSet,
    units: FrameUnitSegmenter,
    pending_refresh: Option<PendingRefresh>,
    temporal_unit: u64,
    /// Offset of the first OBU of the current temporal unit.
    unit_offset: Option<ByteOffset>,
    access: UnitAccess,
    external: bool,
    /// See [`Parser::accept_invalid_payload_ends`].
    accepts_invalid_ends: bool,
}

impl Parser {
    /// Creates a parser for the start of a stream.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a parser that tracks HDR declarations for each layer (AV2 § 6.16).
    /// Each extended layer accepts up to 1024 HDR operations per temporal unit.
    /// A malformed metadata OBU or an overflow prevents resolution until the next reset.
    pub fn with_hdr_metadata() -> Self {
        Self {
            hdr: Some(Box::default()),
            ..Self::default()
        }
    }

    /// Returns HDR values for the last complete temporal unit, including frame-only
    /// declarations for its last coded frame in this layer. Use [`Self::with_hdr_metadata`].
    pub fn hdr_metadata(
        &self,
        x: ExtendedLayerId,
        m: EmbeddedLayerId,
        t: splot_core::types::TemporalLayerId,
    ) -> crate::HdrMetadata {
        if let Some(hdr) = &self.hdr
            && x.get() < 31
        {
            return hdr.effective(x, m, t, &self.content_interpretation(x, m));
        }
        crate::HdrMetadata::unknown(crate::HdrUncertainty::Context)
    }

    /// Forgets all state, including the headers from [`Self::provide_sequence_header`].
    pub fn reset(&mut self) {
        *self = if self.hdr.is_some() {
            Self::with_hdr_metadata()
        } else {
            Self::default()
        };
    }

    /// Supplies a sequence header that the stream does not carry (AV2 § 7.3.8.1).
    ///
    /// A sequence header OBU with the same ID replaces it.
    pub fn provide_sequence_header(&mut self, xlayer: ExtendedLayerId, header: SequenceHeader) {
        self.store_sequence(xlayer, header, None);
    }

    /// States that a container or application can have configuration that the parser does not
    /// know. A layer without a content interpretation OBU then has an unavailable content
    /// interpretation and not the default one. [`Self::reset`] also forgets this.
    pub const fn expect_external_configuration(&mut self) {
        self.external = true;
    }

    /// Uses sequence headers and multi-frame headers whose syntax is complete but whose trailing
    /// bits are invalid. A tool that shows as much as possible of a malformed stream can need
    /// this. [`Self::reset`] also forgets it.
    pub const fn accept_invalid_payload_ends(&mut self) {
        self.accepts_invalid_ends = true;
    }

    /// Parses the OBUs of `bytes`, whose first byte is at the absolute position `offset`.
    ///
    /// A global temporal delimiter starts a temporal unit. When a container removes the
    /// delimiters, call [`Self::end_temporal_unit`] at the end of each unit.
    pub const fn obus<'p, 'a>(
        &'p mut self,
        bytes: &'a [u8],
        offset: ByteOffset,
    ) -> ParsedObus<'p, 'a> {
        ParsedObus {
            parser: self,
            obus: Obus::new(bytes, offset),
        }
    }

    /// Parses the next OBU of the stream.
    pub fn observe<'a>(&mut self, obu: &ObuEnvelope<'a>) -> ObuFacts<'a> {
        self.advance(obu, &mut NoopObserver)
    }

    /// [`Self::observe`] with an event for each syntax element that it reads, for example for a
    /// [`SyntaxRecorder`](splot_core::syntax::SyntaxRecorder).
    ///
    /// The events of a frame OBU stop where the frame header or its modeled syntax ends. The
    /// elements after `seq_header_id_in_frame_header` are not in the scope of the payload prefix.
    pub fn observe_syntax<'a, O: SyntaxObserver>(
        &mut self,
        obu: &ObuEnvelope<'a>,
        observer: &mut O,
    ) -> ObuFacts<'a> {
        self.advance(obu, observer)
    }

    fn advance<'a, O: SyntaxObserver>(
        &mut self,
        obu: &ObuEnvelope<'a>,
        observer: &mut O,
    ) -> ObuFacts<'a> {
        let (x, ty) = (obu.header.extended_layer_id, obu.header.obu_type);
        let ends_unit = ty == ObuType::TemporalDelimiter && x.is_global();
        let previous_unit =
            (ends_unit && self.unit_offset.is_some()).then(|| self.end_temporal_unit());
        if !ty.is_reserved() {
            self.unit_offset.get_or_insert(obu.offset);
        }
        let first_picture_in_tu = !self.pictures_in_tu.contains(x);
        let mut facts = ObuFacts {
            temporal_unit: self.temporal_unit,
            payload: obu.parse_payload_observed(Some(first_picture_in_tu), observer),
            sequence: None,
            replaced: None,
            frame: None,
            structure: Vec::new(),
            previous_unit,
        };
        if ty.is_frame_bearing() {
            self.observe_frame(obu, first_picture_in_tu, observer, &mut facts);
            return facts;
        }
        match &facts.payload {
            Ok(ObuPayload {
                syntax: PayloadStatus::Parsed(ParsedObu::SequenceHeader(header)),
                tail,
            }) if can_activate(obu)
                && (self.accepts_invalid_ends || matches!(tail, None | Some(Ok(())))) =>
            {
                let id = header.general.seq_header_id;
                facts.sequence = Some(SequenceReference::Available(id));
                facts.replaced = self.store_sequence(x, header.as_ref().clone(), Some(obu.offset));
                let sent = AccessDependency::SequenceHeader(u32::from(id.get()));
                self.access.note_sent(x, sent);
            }
            Ok(ObuPayload {
                syntax: PayloadStatus::Parsed(ParsedObu::MultiFrameHeader(header)),
                tail,
            }) => {
                let layer = self.layers[usize::from(x.get())].get_or_insert_default();
                facts.sequence = Some(layer.reference(header.mfh_seq_header_id));
                if (self.accepts_invalid_ends || matches!(tail, Some(Ok(()))))
                    && let Some(id) = layer.multi_frame_headers.save_from_obu(obu, header)
                {
                    let sent = AccessDependency::MultiFrameHeader(id.get());
                    self.access.note_sent(x, sent);
                }
            }
            Ok(ObuPayload {
                syntax: PayloadStatus::Parsed(ParsedObu::LayerConfigurationRecord(record)),
                tail: Some(Ok(())),
            }) => self.access.note_record(x, record),
            Ok(ObuPayload {
                syntax: PayloadStatus::Parsed(ParsedObu::AtlasSegment(atlas)),
                tail: Some(Ok(())),
            }) => {
                let sent = AccessDependency::AtlasSegment(atlas.atlas_segment_id);
                self.access.note_sent(x, sent);
            }
            Ok(ObuPayload {
                syntax: PayloadStatus::Parsed(ParsedObu::FilmGrain(grain)),
                tail: Some(Ok(())),
            }) => {
                for model in &grain.models {
                    let sent = AccessDependency::FilmGrainModel(model.slot);
                    self.access.note_sent(x, sent);
                }
            }
            _ => {}
        }
        if matches!(ty, ObuType::MetadataShort | ObuType::MetadataGroup)
            && let Some(hdr) = &mut self.hdr
        {
            hdr.observe(obu, facts.payload.as_ref().ok());
        }
        if ty == ObuType::ContentInterpretation {
            let layer = self.layers[usize::from(x.get())].get_or_insert_default();
            layer.content.declare(obu, facts.payload.as_ref().ok());
        }
        self.units
            .observe(obu, SegRole::of_ancillary(obu), &mut facts.structure);
        facts
    }

    /// Ends the current temporal unit.
    ///
    /// Call it at the end of the stream, and at the end of each unit that has no delimiter after
    /// it. A second call has no effect.
    pub fn end_temporal_unit(&mut self) -> UnitFacts {
        let mut facts = UnitFacts::default();
        self.units.flush(&mut facts.structure);
        for (x, layer) in (0..).zip(&mut self.layers) {
            if let Some(hdr) = &mut self.hdr
                && self.unit_offset.is_some()
            {
                let seq = layer.as_ref().and_then(|l| l.sequence(l.active?));
                hdr.finish(ExtendedLayerId::from_bits(x), seq.map(|s| &s.header));
            }
            if layer
                .as_mut()
                .is_some_and(|l| l.end_temporal_unit(self.external))
            {
                facts.changed_layers.insert(ExtendedLayerId::from_bits(x));
            }
        }
        self.pictures_in_tu.clear();
        if let Some(offset) = self.unit_offset.take() {
            facts.random_access = self.access.take(offset);
            self.temporal_unit += 1;
        }
        facts
    }

    /// The configuration of an embedded layer after the last complete temporal unit.
    ///
    /// `None` until a frame of the extended layer uses an available sequence header. A header
    /// that no frame uses has no effect. [`UnitFacts::changed_layers`] shows when this changes.
    pub fn stream_info(
        &self,
        xlayer: ExtendedLayerId,
        mlayer: EmbeddedLayerId,
    ) -> Option<&StreamInfo> {
        self.layer(xlayer)?.info.get(usize::from(mlayer.get()))
    }
    /// The content interpretation of an embedded layer after the last complete temporal unit.
    pub fn content_interpretation(
        &self,
        xlayer: ExtendedLayerId,
        mlayer: EmbeddedLayerId,
    ) -> EffectiveContentInterpretation<'_> {
        self.layer(xlayer)
            .map_or(EffectiveContentInterpretation::Unavailable, |layer| {
                layer.content.effective(mlayer)
            })
    }

    /// The ID of the sequence header that is active in a layer.
    ///
    /// Before the first frame of the layer, this is its first sequence header from the stream.
    pub fn active_sequence_id(&self, xlayer: ExtendedLayerId) -> Option<SequenceHeaderId> {
        self.layer(xlayer)?.active
    }
    /// The sequence header that is active in a layer.
    pub fn active_sequence(&self, xlayer: ExtendedLayerId) -> Option<&StoredSequenceHeader> {
        let layer = self.layer(xlayer)?;
        layer.sequence(layer.active?)
    }
    /// The available sequence header with this ID.
    pub fn sequence(
        &self,
        xlayer: ExtendedLayerId,
        id: SequenceHeaderId,
    ) -> Option<&StoredSequenceHeader> {
        self.layer(xlayer)?.sequence(id)
    }
    /// The available sequence headers of a layer.
    pub fn sequences(
        &self,
        xlayer: ExtendedLayerId,
    ) -> impl Iterator<Item = &StoredSequenceHeader> {
        let layer = self.layer(xlayer);
        layer
            .into_iter()
            .flat_map(|l| l.sequences.iter().flatten().map(AsRef::as_ref))
    }
    /// The available multi-frame headers of a layer.
    pub fn multi_frame_headers(&self, xlayer: ExtendedLayerId) -> Option<&MfhSlotTable> {
        Some(&self.layer(xlayer)?.multi_frame_headers)
    }
    /// The reference slots before the refresh of the last frame (AV2 § 7.23).
    pub fn references(&self, xlayer: ExtendedLayerId) -> Option<&ReferenceHeaderState> {
        self.layer(xlayer)?.references.as_ref()
    }
    /// The number of complete frame units of an embedded layer in the current temporal unit.
    pub fn completed_frame_units(&self, xlayer: ExtendedLayerId, mlayer: EmbeddedLayerId) -> u32 {
        self.units.completed_units(xlayer, mlayer)
    }

    fn layer(&self, xlayer: ExtendedLayerId) -> Option<&LayerState> {
        self.layers[usize::from(xlayer.get())].as_deref()
    }

    fn store_sequence(
        &mut self,
        xlayer: ExtendedLayerId,
        header: SequenceHeader,
        offset: Option<ByteOffset>,
    ) -> Option<Box<StoredSequenceHeader>> {
        let id = header.general.seq_header_id;
        let layer = self.layers[usize::from(xlayer.get())].get_or_insert_default();
        if offset.is_some() {
            layer.active.get_or_insert(id);
        }
        layer.sequences[usize::from(id.get())]
            .replace(Box::new(StoredSequenceHeader { header, offset }))
    }

    fn observe_frame<O: SyntaxObserver>(
        &mut self,
        obu: &ObuEnvelope<'_>,
        first_picture_in_tu: bool,
        observer: &mut O,
        facts: &mut ObuFacts<'_>,
    ) {
        let (x, ty) = (obu.header.extended_layer_id, obu.header.obu_type);
        self.pictures_in_tu.insert(x);
        let (mut previous_sequence, mut header) = (None, None);
        if let Some(prefix) = facts.frame_header_prefix_and_bits() {
            let layer = self.layers[usize::from(x.get())].get_or_insert_default();
            let reference = layer.frame_reference(prefix.0);
            if let Some(id) = reference.and_then(SequenceReference::id) {
                previous_sequence = layer.active.replace(id);
                layer.configured = layer.sequence(id).map(|stored| {
                    let max_mlayer = stored.header.general.max_mlayer_id.get();
                    (StreamInfo::new(&stored.header), max_mlayer)
                });
                let role = SegRole::of_frame(obu, None, None);
                if self.units.commits_pending_ref_update(obu, role) {
                    self.commit_refresh();
                    self.prepare_references(x, ty, first_picture_in_tu);
                }
                header = self.frame_header(obu, prefix, id, first_picture_in_tu, observer);
            }
            facts.sequence = reference;
        }
        let core = header.as_ref().and_then(|h| h.as_deref().ok());
        let single_picture = self
            .active_sequence(x)
            .map(|s| s.header.general.single_picture_header_flag);
        let role = SegRole::of_frame(obu, core, single_picture);
        let boundary = self.units.observe(obu, role, &mut facts.structure);
        self.update_references(obu, first_picture_in_tu, core, boundary);
        self.note_access(obu, first_picture_in_tu, core, facts);
        self.reset_content(obu, facts);
        if let Some(hdr) = &mut self.hdr {
            hdr.frame(obu, boundary);
        }
        facts.frame = Some(FrameFacts {
            first_picture_in_tu,
            boundary,
            output: role.output().or_else(|| frame_output(core)),
            previous_sequence,
            header,
        });
    }

    /// Records what a decoder that starts at this temporal unit needs for the frame.
    fn note_access(
        &mut self,
        obu: &ObuEnvelope<'_>,
        first_picture_in_tu: bool,
        core: Option<&FrameHeaderCore>,
        facts: &ObuFacts<'_>,
    ) {
        let (x, ty) = (obu.header.extended_layer_id, obu.header.obu_type);
        if x.is_global() || ty.is_leading_frame() || facts.is_later_tile_group() {
            return;
        }
        let kind = match ty {
            ObuType::ClosedLoopKey if first_picture_in_tu => Some(RandomAccessKind::ClosedLoopKey),
            ObuType::OpenLoopKey if first_picture_in_tu => Some(RandomAccessKind::OpenLoopKey),
            ObuType::RasFrame => Some(RandomAccessKind::RasFrame),
            _ => None,
        };
        let mut used = Vec::new();
        if let Some(prefix) = facts
            .frame_header_prefix()
            .filter(|p| !p.cur_mfh_id.is_zero() && p.cur_mfh_id.in_range())
        {
            used.push(AccessDependency::MultiFrameHeader(prefix.cur_mfh_id.get()));
        }
        match facts.sequence {
            Some(SequenceReference::Available(id)) => {
                if let Some(stored) = self.sequence(x, id) {
                    if stored.offset.is_some() {
                        used.push(AccessDependency::SequenceHeader(u32::from(id.get())));
                    }
                    let record = Some(stored.header.general.seq_lcr_id.get());
                    let record = record.filter(|&id| id != 0);
                    used.extend(record.map(AccessDependency::LayerConfigurationRecord));
                }
            }
            Some(SequenceReference::Unavailable(id)) => {
                used.push(AccessDependency::SequenceHeader(id));
            }
            _ => {}
        }
        self.access.note_frame(x, kind, used, core);
    }

    /// Records the frame that initializes the content interpretation (AV2 § 7.3.8.11): a CLK, an
    /// OLK or, when no earlier frame initialized it, the RAS frame at which decoding starts.
    fn reset_content(&mut self, obu: &ObuEnvelope<'_>, facts: &ObuFacts<'_>) {
        let header = &obu.header;
        let layer =
            self.layers[usize::from(header.extended_layer_id.get())].get_or_insert_default();
        let initializes = match header.obu_type {
            ObuType::ClosedLoopKey | ObuType::OpenLoopKey => true,
            ObuType::RasFrame => layer.content.is_uninitialized(),
            _ => false,
        };
        if !initializes || facts.is_later_tile_group() {
            return;
        }
        let id = facts.sequence.and_then(SequenceReference::id);
        let reset = id.and_then(|id| layer.sequence(id)).and_then(|stored| {
            let general = &stored.header.general;
            let (m, t) = (header.embedded_layer_id, header.temporal_layer_id);
            let mfh = facts.frame_header_prefix()?.cur_mfh_id;
            let usable = stored.header.is_fully_parsed()
                && (mfh.is_zero()
                    || layer
                        .multi_frame_headers
                        .resolve_for_frame(mfh, &stored.header, m, t)
                        .is_ok());
            usable.then(|| ContentReset {
                offset: obu.offset,
                sequence_header: stored.offset,
                max_mlayer: general.max_mlayer_id,
                presence: general.mlayer_dependency_map.presence_map(),
            })
        });
        layer.content.reset(reset);
        if let Some(hdr) = &mut self.hdr {
            hdr.reset_layer(header.extended_layer_id);
        }
    }

    fn frame_header<O: SyntaxObserver>(
        &self,
        obu: &ObuEnvelope<'_>,
        (prefix, prefix_bits): (&FrameHeaderPrefix, u64),
        id: SequenceHeaderId,
        first_picture_in_tu: bool,
        observer: &mut O,
    ) -> Option<Result<Box<FrameHeaderCore>>> {
        let (header, layer) = (&obu.header, self.layer(obu.header.extended_layer_id)?);
        let sequence = &layer.sequence(id)?.header;
        let multi_frame_header = layer
            .multi_frame_headers
            .get(prefix.cur_mfh_id)
            .filter(|m| m.mfh_seq_header_id == id);
        let references = layer
            .references
            .as_ref()
            .filter(|r| !r.has_unknown_active_slots());
        let mut core = init_core_from_prefix(prefix, header.obu_type, first_picture_in_tu);
        let mut reader = BitReader::new(obu.payload, obu.payload_offset());
        let parsed = reader.skip_bits(prefix_bits).and_then(|()| {
            if !sequence.is_core_ready() {
                return Ok(());
            }
            parse_core_body_observed(
                &mut reader,
                &mut core,
                sequence,
                multi_frame_header,
                references,
                header,
                observer,
            )
        });
        core.consumed_bits = reader.consumed_bits() - u64::from(header.obu_type.is_tile_group());
        Some(parsed.map(|()| Box::new(core)))
    }

    fn prepare_references(&mut self, x: ExtendedLayerId, ty: ObuType, first_picture: bool) {
        let layer = self.layers[usize::from(x.get())].as_deref_mut();
        if let Some(references) = layer.and_then(|l| l.references.as_mut()) {
            references.prepare_for_frame(ty, first_picture);
        }
    }

    fn commit_refresh(&mut self) {
        if let Some(pending) = self.pending_refresh.take() {
            let x = pending.header.extended_layer_id;
            let layer = self.layers[usize::from(x.get())].get_or_insert_default();
            pending.apply(layer.references.get_or_insert_default());
        }
    }

    fn update_references(
        &mut self,
        obu: &ObuEnvelope<'_>,
        first_picture: bool,
        core: Option<&FrameHeaderCore>,
        boundary: Option<FrameBoundary>,
    ) {
        match boundary {
            None | Some(FrameBoundary::ContinuesUnit) => {}
            Some(FrameBoundary::OpensNewUnit) => {
                let (x, ty) = (obu.header.extended_layer_id, obu.header.obu_type);
                self.commit_refresh();
                self.prepare_references(x, ty, first_picture);
                self.pending_refresh = Some(self.derive_refresh(obu, first_picture, core));
            }
            Some(FrameBoundary::Ambiguous) => {
                self.commit_refresh();
                self.pending_refresh = Some(PendingRefresh::unknown(obu, first_picture));
            }
        }
    }
}

/// Whether frames of the layer can refer to this sequence header OBU (AV2 § 6.2.2).
fn can_activate(obu: &ObuEnvelope<'_>) -> bool {
    let header = &obu.header;
    !header.extended_layer_id.is_global()
        && header.temporal_layer_id.get() == 0
        && header.embedded_layer_id.get() == 0
}

/// Iterator over the parsed OBUs of one byte range. See [`Parser::obus`].
///
/// The iterator returns the OBUs before a malformed or truncated OBU, then the error, then `None`.
#[derive(Debug)]
pub struct ParsedObus<'p, 'a> {
    parser: &'p mut Parser,
    obus: Obus<'a>,
}

impl ParsedObus<'_, '_> {
    /// Absolute end of the OBUs returned so far, which is the valid prefix after an error.
    pub const fn offset(&self) -> ByteOffset {
        self.obus.offset()
    }
    /// The stream state after the last returned OBU.
    pub const fn parser(&self) -> &Parser {
        self.parser
    }
}

impl<'a> Iterator for ParsedObus<'_, 'a> {
    type Item = Result<(Obu<'a>, ObuFacts<'a>)>;
    fn next(&mut self) -> Option<Self::Item> {
        let obu = self.obus.next()?;
        Some(obu.map(|obu| (obu, self.parser.observe(&obu))))
    }
}
impl std::iter::FusedIterator for ParsedObus<'_, '_> {}
