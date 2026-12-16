// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! OBU parsing with the stream state that later OBUs refer to (AV2 § 7.3).

use crate::frame_unit::{FrameBoundary, FrameUnitSegmenter, SegRole, StructureFact, frame_output};
use crate::obus::{Obu, Obus};
use crate::references::PendingRefresh;
use splot_core::annexb::ObuEnvelope;
use splot_core::bitio::BitReader;
use splot_core::error::Result;
use splot_core::headers::frame::{
    FrameHeaderCore, FrameHeaderPrefix, ReferenceHeaderState, init_core_from_prefix,
    parse_core_body_in_layers, parse_core_body_observed,
};
use splot_core::headers::sequence::{MAX_SEQ_NUM, SequenceHeader, SequenceHeaderId};
use splot_core::hls::MfhId;
use splot_core::hls_state::ancillary::MfhSlotTable;
use splot_core::obu::{ObuPayload, ParsedObu, PayloadStatus};
use splot_core::span::ByteOffset;
use splot_core::syntax::SyntaxObserver;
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
    /// Whether the frame is output. `None` when the parsed syntax does not show it.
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
    /// Departures from the frame unit structure. A delimiter has those of the unit before it.
    pub structure: Vec<StructureFact>,
}

impl ObuFacts<'_> {
    /// The frame header fields that the parser reads without a sequence header.
    pub fn frame_header_prefix(&self) -> Option<&FrameHeaderPrefix> {
        Some(self.frame_header_prefix_and_bits()?.0)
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
    layers: [Option<Box<LayerState>>; 32],
    pictures_in_tu: XLayerSet,
    units: FrameUnitSegmenter,
    pending_refresh: Option<PendingRefresh>,
    temporal_unit: u64,
    unit_has_obus: bool,
}

impl Parser {
    /// Creates a parser for the start of a stream.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Forgets all state, including the headers from [`Self::provide_sequence_header`].
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Supplies a sequence header that the stream does not carry (AV2 § 7.3.8.1).
    ///
    /// A sequence header OBU with the same ID replaces it.
    pub fn provide_sequence_header(&mut self, xlayer: ExtendedLayerId, header: SequenceHeader) {
        self.store_sequence(xlayer, header, None);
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
        self.advance(obu, None)
    }

    /// [`Self::observe`] with an event for each syntax element of the payload, for example for a
    /// [`SyntaxRecorder`](splot_core::syntax::SyntaxRecorder).
    pub fn observe_syntax<'a>(
        &mut self,
        obu: &ObuEnvelope<'a>,
        observer: &mut dyn SyntaxObserver,
    ) -> ObuFacts<'a> {
        self.advance(obu, Some(observer))
    }

    fn advance<'a>(
        &mut self,
        obu: &ObuEnvelope<'a>,
        mut observer: Option<&mut dyn SyntaxObserver>,
    ) -> ObuFacts<'a> {
        let (x, ty) = (obu.header.extended_layer_id, obu.header.obu_type);
        let structure = if ty == ObuType::TemporalDelimiter && x.is_global() {
            self.end_temporal_unit()
        } else {
            Vec::new()
        };
        self.unit_has_obus = true;
        let first_picture_in_tu = !self.pictures_in_tu.contains(x);
        let mut facts = ObuFacts {
            temporal_unit: self.temporal_unit,
            payload: match observer.as_deref_mut() {
                None => obu.parse_payload(Some(first_picture_in_tu)),
                Some(o) => obu.parse_payload_observed(Some(first_picture_in_tu), o),
            },
            sequence: None,
            replaced: None,
            frame: None,
            structure,
        };
        if ty.is_frame_bearing() {
            self.observe_frame(obu, first_picture_in_tu, observer, &mut facts);
            return facts;
        }
        match &facts.payload {
            Ok(ObuPayload {
                syntax: PayloadStatus::Parsed(ParsedObu::SequenceHeader(header)),
                tail: None | Some(Ok(())),
            }) if can_activate(obu) => {
                let id = header.general.seq_header_id;
                facts.sequence = Some(SequenceReference::Available(id));
                facts.replaced = self.store_sequence(x, header.as_ref().clone(), Some(obu.offset));
            }
            Ok(ObuPayload {
                syntax: PayloadStatus::Parsed(ParsedObu::MultiFrameHeader(header)),
                tail,
            }) => {
                let layer = self.layers[usize::from(x.get())].get_or_insert_default();
                facts.sequence = Some(layer.reference(header.mfh_seq_header_id));
                if matches!(tail, Some(Ok(()))) {
                    layer.multi_frame_headers.save_from_obu(obu, header);
                }
            }
            _ => {}
        }
        self.units
            .observe(obu, SegRole::of_ancillary(obu), &mut facts.structure);
        facts
    }

    /// Ends the current temporal unit and returns the departures of its incomplete frame units.
    ///
    /// Call it at the end of the stream, and at the end of each unit that has no delimiter after
    /// it. A second call has no effect.
    pub fn end_temporal_unit(&mut self) -> Vec<StructureFact> {
        let mut facts = Vec::new();
        self.units.flush(&mut facts);
        self.pictures_in_tu.clear();
        self.temporal_unit += u64::from(core::mem::take(&mut self.unit_has_obus));
        facts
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

    fn observe_frame(
        &mut self,
        obu: &ObuEnvelope<'_>,
        first_picture_in_tu: bool,
        observer: Option<&mut dyn SyntaxObserver>,
        facts: &mut ObuFacts<'_>,
    ) {
        let (x, ty) = (obu.header.extended_layer_id, obu.header.obu_type);
        self.pictures_in_tu.insert(x);
        let mut previous_sequence = None;
        let mut header = None;
        if let Some((prefix, prefix_bits)) = facts.frame_header_prefix_and_bits() {
            let layer = self.layers[usize::from(x.get())].get_or_insert_default();
            let reference = layer.frame_reference(prefix);
            if let Some(id) = reference.and_then(SequenceReference::id) {
                previous_sequence = layer.active.replace(id);
                let role = SegRole::of_frame(obu, None, None);
                if self.units.commits_pending_ref_update(obu, role) {
                    self.commit_refresh();
                    self.prepare_references(x, ty, first_picture_in_tu);
                }
                let prefix = (prefix, prefix_bits);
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
        facts.frame = Some(FrameFacts {
            first_picture_in_tu,
            boundary,
            output: role.output().or_else(|| frame_output(core)),
            previous_sequence,
            header,
        });
    }

    fn frame_header(
        &self,
        obu: &ObuEnvelope<'_>,
        (prefix, prefix_bits): (&FrameHeaderPrefix, u64),
        id: SequenceHeaderId,
        first_picture_in_tu: bool,
        observer: Option<&mut dyn SyntaxObserver>,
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
            let (reader, core) = (&mut reader, &mut core);
            match observer {
                None => parse_core_body_in_layers(
                    reader,
                    core,
                    sequence,
                    multi_frame_header,
                    references,
                    header.embedded_layer_id,
                    header.temporal_layer_id,
                ),
                Some(observer) => parse_core_body_observed(
                    reader,
                    core,
                    sequence,
                    multi_frame_header,
                    references,
                    header,
                    observer,
                ),
            }
        });
        core.consumed_bits = reader.consumed_bits() - u64::from(header.obu_type.is_tile_group());
        Some(parsed.map(|()| Box::new(core)))
    }

    fn prepare_references(&mut self, x: ExtendedLayerId, ty: ObuType, first_picture: bool) {
        if let Some(references) = self.layers[usize::from(x.get())]
            .as_deref_mut()
            .and_then(|l| l.references.as_mut())
        {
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
