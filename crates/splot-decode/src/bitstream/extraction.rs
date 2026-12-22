// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Decode evidence for read-only extraction planning.
//! AV2 §§ 6.4.1 and 7.3.8.11 in `docs/spec/av2/1.0.0/06-syntax-structures-semantics.md`
//! and `docs/spec/av2/1.0.0/07-decoding-process.md`.

use std::io::Cursor;
use std::sync::Arc;

use parking_lot::Mutex;
use splot_core::annexb::AnnexBObuCursor;
use splot_core::ivf::IvfHeader;
use splot_core::obu::{ParsedObu, PayloadStatus};
use splot_core::stream_reader::{ReaderError, TemporalUnit, TemporalUnitReader, UnitPosition};
use splot_core::types::{GLOBAL_XLAYER_ID, ObuType};
use splot_recon::DecodedFrame;

use crate::{
    DataProps, DecodeError, DecodeLimitName, DecodeLimits, Decoder, DecoderSettings, FrameDelay,
    ObuLocation, Picture, PictureFrame, PlaneId, ReconSample, ReferenceFrameEvent,
    ReferenceSlotState, SendStatus, ThreadCount,
};

/// Maximum source size for a bounded, immutable replay.
pub const MAX_SOURCE_BYTES: usize = 64 << 20;
/// Maximum number of outputs inspected in one replay.
pub const MAX_UNITS: usize = 4096;

pub_enums! {
    /// Why the decoder cannot establish the requested output.
    #[derive(Debug, thiserror::Error)]
    #[non_exhaustive]
    #[expect(missing_docs, reason = "each variant's error message describes it")]
    pub enum ExtractionError {
        #[error("The caller cancelled the replay.")] Cancelled,
        #[error("The input exceeds the replay limit.")] Limit,
        #[error("The selected byte does not identify a displayed frame.")] Target,
        #[error("The IVF header does not identify a supported AV2 stream and time base.")] Container,
        #[error("The IVF codec {0:02X?} is unsupported.")] Codec([u8; 4]),
        #[error("The stream requires layer or operating point context.")] Layers,
        #[error("The stream declares a layer configuration that can require external data.")] Configuration,
        #[error("The decoder cannot verify a dependency at byte {0}.")] Dependency(u64),
        #[error("Independent decoding changed the selected output or its context.")] Changed,
        #[error("The replay does not support {0:?} at byte {1}.")] Unsupported(ObuType, u64),
        #[error("The unit at byte {0} does not contain one direct output.")] Boundary(u64),
        #[error("The decoder cannot read the input. {source}")] Read { #[from] source: ReaderError },
        #[error("The decoder cannot parse the input. {source}")] Syntax { #[from] source: splot_core::Error },
        #[error("The decoder cannot reconstruct the output. {source}")] Decode { #[from] source: DecodeError },
    }
}
use ExtractionError as Error;

pub_structs! {
    /// One complete base-layer unit with exactly one direct output. Byte offsets
    /// start at zero in the source. The payload includes Annex B length prefixes.
    #[derive(Debug, Clone, PartialEq, Eq)]
    #[non_exhaustive]
    pub struct OutputUnit {
        /// Zero-based index of the unit in the source.
        pub index: usize,
        /// Byte range of the length-prefixed OBUs, without the IVF record header.
        pub payload: std::ops::Range<u64>,
        /// Timestamp of the IVF record; `None` for a raw Annex B source.
        pub pts: Option<u64>,
        /// Offset of the OBU header that starts the coded frame.
        pub coded: u64,
        /// Offset of the OBU header that shows the frame; equal to `coded` for a direct output.
        pub display: u64,
        /// Offset of the active sequence header, which can be in an earlier unit.
        pub sequence: u64,
        /// Offset of the content interpretation OBU in effect; `None` when there is none.
        pub content_interpretation: Option<u64>,
        /// Coded offsets from the active reference map. A candidate need not supply pixels.
        pub candidates: Vec<u64>,
        /// This closed-loop key activates a sequence header in this unit.
        pub reset: bool,
    }
    /// Evidence through a selected output in the original stream.
    #[derive(Debug)]
    pub struct OutputEvidence {
        /// Units from the start of the source through the selected output, in stream order.
        pub units: Vec<OutputUnit>,
        /// File header of an IVF source; `None` for a raw Annex B source.
        pub ivf: Option<IvfHeader>,
        /// Decoded picture of the selected output.
        pub target: Picture,
        /// Index in `units` of the verified independent start for the selected output.
        pub verified_start: usize,
    }
}

fn absolute(location: ObuLocation) -> Result<u64, Error> {
    location
        .user_data
        .checked_add(location.offset.get())
        .ok_or(Error::Limit)
}

fn candidates(event: &ReferenceFrameEvent, coded: u64) -> Result<Vec<u64>, Error> {
    let Some(map) = &event.mapping else {
        return Ok(Vec::new());
    };
    map.slots
        .as_slice()
        .iter()
        .map(|&slot| {
            let Some(ReferenceSlotState::Retained(reference)) =
                event.before.slots.get(slot as usize)
            else {
                return Err(Error::Dependency(coded));
            };
            let origin = reference.provenance;
            if origin.sequence_header != event.frame.sequence_header
                || origin.coded.user_data >= event.frame.coded.user_data
            {
                return Err(Error::Dependency(coded));
            }
            absolute(origin.coded)
        })
        .collect()
}

fn inspect_unit(
    unit: &TemporalUnit<'_>,
    previous: Option<&OutputUnit>,
) -> Result<OutputUnit, Error> {
    let base = unit.offset.get();
    let mut obus = AnnexBObuCursor::new(unit.bytes, unit.offset);
    let mut sequence = None;
    let mut ci = None;
    let mut frame = None;
    let delimiter = obus.next_obu()?.ok_or(Error::Boundary(base))?;
    let h = delimiter.header;
    if h.obu_type != ObuType::TemporalDelimiter
        || h.extended_layer_id != GLOBAL_XLAYER_ID
        || h.embedded_layer_id.get() != 0
        || h.temporal_layer_id.get() != 0
        || !delimiter.payload.is_empty()
    {
        return Err(Error::Boundary(base));
    }
    while let Some(obu) = obus.next_obu()? {
        let h = obu.header;
        let offset = obu.offset.get();
        match h.obu_type {
            ObuType::TemporalDelimiter => return Err(Error::Boundary(base)),
            ObuType::LayerConfigurationRecord => return Err(Error::Configuration),
            ObuType::OperatingPointSet | ObuType::Msdo => return Err(Error::Layers),
            _ if h.extended_layer_id.get() != 0
                || h.embedded_layer_id.get() != 0
                || h.temporal_layer_id.get() != 0 =>
            {
                return Err(Error::Layers);
            }
            other if frame.is_some() => return Err(Error::Unsupported(other, offset)),
            ObuType::SequenceHeader if sequence.is_none() => {
                let PayloadStatus::Parsed(ParsedObu::SequenceHeader(header)) =
                    obu.payload_status()?
                else {
                    return Err(Error::Unsupported(h.obu_type, offset));
                };
                let seq = header.general;
                if seq.seq_lcr_id.get() != 0 {
                    return Err(Error::Configuration);
                }
                if seq.max_mlayer_id.get() != 0 || seq.max_tlayer_id.get() != 0 {
                    return Err(Error::Layers);
                }
                sequence = Some(offset);
            }
            ObuType::ContentInterpretation if sequence.is_some() && ci.is_none() => {
                let PayloadStatus::Parsed(ParsedObu::ContentInterpretation(info)) =
                    obu.payload_status()?
                else {
                    return Err(Error::Unsupported(h.obu_type, offset));
                };
                if info
                    .timing_info
                    .is_some_and(|t| t.time_scale == 0 || t.num_units_in_display_tick == 0)
                {
                    return Err(Error::Unsupported(h.obu_type, offset));
                }
                ci = Some(offset);
            }
            ObuType::ClosedLoopKey if sequence.is_some() => frame = Some(offset),
            ObuType::RegularTileGroup if sequence.is_none() => frame = Some(offset),
            other => return Err(Error::Unsupported(other, offset)),
        }
    }
    let coded = frame.ok_or(Error::Boundary(base))?;
    let reset = sequence.is_some();
    let (sequence, content_interpretation) = if let Some(seq) = sequence {
        (seq, ci)
    } else {
        let prior = previous.ok_or(Error::Dependency(coded))?;
        (prior.sequence, prior.content_interpretation)
    };
    Ok(OutputUnit {
        index: unit.index,
        payload: base..obus.offset().get(),
        pts: unit.pts,
        coded,
        display: coded,
        sequence,
        content_interpretation,
        candidates: Vec::new(),
        reset,
    })
}

fn decode_one(decoder: &mut Decoder, unit: &TemporalUnit<'_>) -> Result<Picture, Error> {
    let base = unit.offset.get();
    let props = DataProps::default()
        .with_user_data(base)
        .with_pts(unit.pts.unwrap_or_default().cast_signed());
    if decoder.send_data(unit.bytes, props)? != SendStatus::Accepted {
        return Err(Error::Boundary(base));
    }
    let picture = decoder.wait_picture()?.ok_or(Error::Boundary(base))?;
    if decoder.wait_picture()?.is_some() || picture.has_film_grain() {
        return Err(Error::Boundary(base));
    }
    Ok(picture)
}

fn same_samples<T: ReconSample + PartialEq>(a: &DecodedFrame<T>, b: &DecodedFrame<T>) -> bool {
    let (left, right) = (a.info(), b.info());
    left.coded_luma_size() == right.coded_luma_size()
        && left.visible_luma_rect() == right.visible_luma_rect()
        && left.pixel_format() == right.pixel_format()
        && [PlaneId::Y, PlaneId::U, PlaneId::V].into_iter().all(|id| {
            match (a.plane(id), b.plane(id)) {
                (Some(x), Some(y)) => x.visible_rows().eq(y.visible_rows()),
                (None, None) => id != PlaneId::Y,
                _ => false,
            }
        })
}

impl OutputEvidence {
    /// Compare PTS values, interpretation, geometry and visible native samples.
    /// The caller checks the time bases and the mapping between streams.
    #[must_use]
    pub fn same_target(&self, other: &Self) -> bool {
        let (a, b) = (&self.target, &other.target);
        a.props().pts == b.props().pts
            && a.content_interpretation() == b.content_interpretation()
            && match (a.decoded_frame(), b.decoded_frame()) {
                (Some(PictureFrame::Eight(x)), Some(PictureFrame::Eight(y))) => same_samples(x, y),
                (Some(PictureFrame::Ten(x)), Some(PictureFrame::Ten(y))) => same_samples(x, y),
                _ => false,
            }
    }
}

/// Inspect the source through the coded OBU header at byte `coded`. Verify
/// the active sequence start by decoding from it without earlier state.
/// The replay preserves the original unit positions and timestamps. It checks
/// direct single-layer outputs without film grain or an operating point.
/// It does not establish conformance or the safety of removing interior units.
///
/// # Errors
/// Returns an error on cancellation, an unsupported boundary or a decode failure.
pub fn inspect_output(
    input: &[u8],
    coded: u64,
    limits: DecodeLimits,
    cancelled: &dyn Fn() -> bool,
) -> Result<OutputEvidence, Error> {
    if cancelled() {
        return Err(Error::Cancelled);
    }
    if input.len() > MAX_SOURCE_BYTES {
        return Err(Error::Limit);
    }
    limits
        .ensure(DecodeLimitName::MaxInputBytes, input.len() as u64)
        .map_err(|_| Error::Limit)?;
    if coded >= input.len() as u64 {
        return Err(Error::Target);
    }
    let mut reader = TemporalUnitReader::with_max_unit_bytes(Cursor::new(input), input.len());
    let settings = DecoderSettings::default()
        .with_threads(ThreadCount::from(1))
        .with_frame_delay(FrameDelay::from(1))
        .with_limits(limits);
    let (source, restart) = replay(&mut reader, coded, &settings, cancelled)?;
    if source.verified_start != 0 {
        reader.seek(restart)?;
        let (independent, _) = replay(&mut reader, coded, &settings, cancelled)?;
        if independent.units != source.units[source.verified_start..]
            || source.target.provenance() != independent.target.provenance()
            || !source.same_target(&independent)
        {
            return Err(Error::Changed);
        }
    }
    if cancelled() {
        return Err(Error::Cancelled);
    }
    Ok(source)
}

fn replay(
    reader: &mut TemporalUnitReader<Cursor<&[u8]>>,
    coded: u64,
    settings: &DecoderSettings,
    cancelled: &dyn Fn() -> bool,
) -> Result<(OutputEvidence, UnitPosition), Error> {
    let capture = Arc::new(Mutex::new(None));
    let observed = Arc::clone(&capture);
    let mut restart = None;
    let mut decoder = Decoder::new_with_reference_observer(*settings, move |event| {
        *observed.lock() = Some(event);
    })?;
    let mut units = Vec::new();
    let mut buffer = Vec::new();
    loop {
        if cancelled() {
            return Err(Error::Cancelled);
        }
        if units.len() == MAX_UNITS {
            return Err(Error::Limit);
        }
        let unit = reader
            .next_temporal_unit_into(&mut buffer)?
            .ok_or(Error::Target)?;
        if unit.pts.is_some() {
            settings
                .limits
                .ensure(DecodeLimitName::MaxIvfFrameRecords, unit.index as u64 + 1)
                .map_err(|_| Error::Limit)?;
        }
        if unit.index == 0
            && let Some(h) = reader.ivf_header()
        {
            super::stream_plan::check_ivf_codec(h).map_err(|_| Error::Codec(h.fourcc))?;
            if h.version != 0
                || h.header_len != 32
                || h.timebase_denominator == 0
                || h.timebase_numerator == 0
            {
                return Err(Error::Container);
            }
        }
        let mut item = inspect_unit(&unit, units.last())?;
        if item.reset {
            restart = Some((units.len(), unit.position()));
        }
        if item.coded != coded && coded < item.payload.end {
            return Err(Error::Target);
        }
        let picture = decode_one(&mut decoder, &unit)?;
        let event = capture
            .lock()
            .take()
            .ok_or(Error::Boundary(item.payload.start))?;
        let source = picture.provenance();
        if event.frame != source
            || event.resets_sequence != item.reset
            || source.coded != source.display
            || absolute(source.coded)? != item.coded
            || absolute(source.sequence_header)? != item.sequence
            || picture.content_interpretation().is_some() != item.content_interpretation.is_some()
        {
            return Err(Error::Dependency(item.coded));
        }
        item.candidates = candidates(&event, item.coded)?;
        let found = item.coded == coded;
        units.push(item);
        if found {
            decoder.drain();
            if decoder.wait_picture()?.is_some() {
                return Err(Error::Boundary(coded));
            }
            let (verified_start, position) = restart.ok_or(Error::Dependency(coded))?;
            return Ok((
                OutputEvidence {
                    units,
                    target: picture,
                    verified_start,
                    ivf: reader.ivf_header(),
                },
                position,
            ));
        }
    }
}
