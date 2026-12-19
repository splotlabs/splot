// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Copy complete units and verify the resulting stream. Keep each length field
//! with its OBU (AV2 § B.2, `docs/spec/av2/1.0.0/annex-b-length-delimited-bitstream-format.md`).

use splot_core::annexb::AnnexBObuCursor;
use splot_core::ivf::{IVF_FRAME_HEADER_SIZE, IVF_HEADER_SIZE, IvfHeader, write_ivf_header};
use splot_core::obu::{ParsedObu, PayloadStatus};
use splot_core::stream_reader::TemporalUnitReader;
use splot_core::types::{GLOBAL_XLAYER_ID, ObuType};
use splot_decode::DecodeLimits;
use splot_decode::extraction::{
    ExtractionError as Error, MAX_SOURCE_BYTES, MAX_UNITS, OutputEvidence, OutputUnit,
    inspect_output,
};

fn copy_units(
    input: &[u8],
    header: Option<IvfHeader>,
    shift: usize,
    end: usize,
) -> Result<Vec<u8>, Error> {
    let mut bytes = Vec::new();
    if let Some(h) = header {
        write_ivf_header(&mut bytes, &h).map_err(|_| Error::Container)?;
    }
    let range = input.get(shift + bytes.len()..end).ok_or(Error::Target)?;
    bytes
        .try_reserve_exact(range.len())
        .map_err(|_| Error::Limit)?;
    bytes.extend_from_slice(range);
    Ok(bytes)
}

/// Shorter diagnostic candidates that retain the selected byte and all earlier
/// units at their original offsets. Payload syntax can be malformed.
#[derive(Debug)]
pub struct DiagnosticPrefixes<'a> {
    input: &'a [u8],
    ivf: Option<IvfHeader>,
    ends: Vec<usize>,
    target: usize,
}

impl<'a> DiagnosticPrefixes<'a> {
    /// Index complete units around a validator file offset. Returns `None` if
    /// the offset is outside the payloads. No picture needs to decode.
    ///
    /// # Errors
    /// Rejects incomplete framing, unsupported layer configuration, cancellation
    /// and inputs exceeding the extraction byte or unit limits.
    pub fn new(
        input: &'a [u8],
        offset: u64,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<Self>, Error> {
        if input.len() > MAX_SOURCE_BYTES {
            return Err(Error::Limit);
        }
        let mut reader = TemporalUnitReader::with_max_unit_bytes(input, input.len());
        let mut ends = Vec::new();
        let mut target = None;
        loop {
            if cancelled() {
                return Err(Error::Cancelled);
            }
            let Some(unit) = reader.next_temporal_unit()? else {
                break;
            };
            if ends.len() == MAX_UNITS {
                return Err(Error::Limit);
            }
            let start = unit.offset.get();
            let end = start + unit.bytes.len() as u64;
            if (start..end).contains(&offset) {
                target = Some(ends.len());
            }
            let mut obus = AnnexBObuCursor::new(unit.bytes, unit.offset);
            let first = obus.next_obu()?.ok_or(Error::Boundary(start))?.header;
            if first.obu_type != ObuType::TemporalDelimiter
                || first.extended_layer_id != GLOBAL_XLAYER_ID
                || first.embedded_layer_id.get() != 0
                || first.temporal_layer_id.get() != 0
            {
                return Err(Error::Boundary(start));
            }
            while let Some(obu) = obus.next_obu()? {
                if cancelled() {
                    return Err(Error::Cancelled);
                }
                match obu.header.obu_type {
                    ObuType::TemporalDelimiter => return Err(Error::Boundary(start)),
                    ObuType::LayerConfigurationRecord => return Err(Error::Configuration),
                    ObuType::OperatingPointSet
                    | ObuType::Msdo
                    | ObuType::BridgeFrame
                    | ObuType::AtlasSegment => return Err(Error::Layers),
                    _ if obu.header.extended_layer_id.get() != 0
                        || obu.header.embedded_layer_id.get() != 0
                        || obu.header.temporal_layer_id.get() != 0 =>
                    {
                        return Err(Error::Layers);
                    }
                    ObuType::SequenceHeader => {
                        let PayloadStatus::Parsed(ParsedObu::SequenceHeader(seq)) =
                            obu.payload_status()?
                        else {
                            return Err(Error::Configuration);
                        };
                        if seq.general.seq_lcr_id.get() != 0 {
                            return Err(Error::Configuration);
                        }
                        if seq.general.max_mlayer_id.get() != 0
                            || seq.general.max_tlayer_id.get() != 0
                        {
                            return Err(Error::Layers);
                        }
                    }
                    _ => {}
                }
            }
            ends.push(end as usize);
        }
        let ivf = reader.ivf_header();
        if reader.ivf_warning().is_some()
            || ivf.is_some_and(|h| {
                h.version != 0
                    || h.header_len != IVF_HEADER_SIZE
                    || h.fourcc != *b"AV02"
                    || h.timebase_denominator == 0
                    || h.timebase_numerator == 0
            })
        {
            return Err(Error::Container);
        }
        Ok(target.map(|target| Self {
            input,
            ivf,
            ends,
            target,
        }))
    }

    /// Zero-based temporal unit containing the diagnostic.
    #[must_use]
    pub const fn target_unit(&self) -> usize {
        self.target
    }

    /// Number of complete units in the original file.
    #[must_use]
    pub fn unit_count(&self) -> usize {
        self.ends.len()
    }

    /// Produce one candidate at a time, shortest first. Each step retains
    /// one more complete unit. Only the IVF packet count changes in the prefix.
    /// Recheck the selected diagnostic on each candidate before accepting it.
    pub fn candidates(&self) -> impl ExactSizeIterator<Item = Result<Vec<u8>, Error>> + '_ {
        (self.target + 1..self.ends.len()).map(|count| {
            let mut header = self.ivf;
            if let Some(h) = &mut header {
                h.frame_count = u32::try_from(count).map_err(|_| Error::Limit)?;
            }
            copy_units(self.input, header, 0, self.ends[count - 1])
        })
    }
}

/// A checked extract in the input format. Output unit zero maps to
/// `source.units[source.verified_start]`. The last unit is the requested output.
#[derive(Debug)]
#[non_exhaustive]
pub struct VerifiedExtract {
    /// The new IVF or Annex B stream.
    pub bytes: Vec<u8>,
    /// Original units through the selected output, including any discarded prefix.
    pub source: OutputEvidence,
    /// A fresh decode of the new bytes with the new unit indices and byte offsets.
    pub output: OutputEvidence,
}

fn mapped(old: &OutputUnit, new: &OutputUnit, start: usize, shift: u64) -> bool {
    let original = |offset: u64| offset + shift;
    old.index == new.index + start
        && old.payload.start == original(new.payload.start)
        && old.payload.end == original(new.payload.end)
        && old.pts == new.pts
        && old.coded == original(new.coded)
        && old.display == original(new.display)
        && old.sequence == original(new.sequence)
        && old.content_interpretation == new.content_interpretation.map(original)
        && old.reset == new.reset
        && old
            .candidates
            .iter()
            .copied()
            .eq(new.candidates.iter().copied().map(original))
}

/// Extract the independent range through the coded OBU header at byte `coded`.
/// Keep all intervening units, including metadata and original IVF timestamps.
/// The checks cover the selected output, not conformance or any later data.
///
/// # Errors
/// Returns an error on cancellation, an unsupported range, a decode failure
/// or a mismatch in the new stream.
pub fn extract_output(
    input: &[u8],
    coded: u64,
    limits: DecodeLimits,
    cancelled: &dyn Fn() -> bool,
) -> Result<VerifiedExtract, Error> {
    let source = inspect_output(input, coded, limits, cancelled)?;
    let kept = &source.units[source.verified_start..];
    let first = kept.first().ok_or(Error::Target)?;
    let last = kept.last().ok_or(Error::Target)?;
    let mut header = source.ivf;
    let mut shift = first.payload.start;
    if let Some(h) = &mut header {
        h.frame_count = u32::try_from(kept.len()).map_err(|_| Error::Limit)?;
        shift = shift
            .checked_sub(IVF_FRAME_HEADER_SIZE as u64 + u64::from(h.header_len))
            .ok_or(Error::Container)?;
    }
    let bytes = copy_units(input, header, shift as usize, last.payload.end as usize)?;
    let output = inspect_output(
        &bytes,
        coded.checked_sub(shift).ok_or(Error::Target)?,
        limits,
        cancelled,
    )?;
    if output.ivf != header
        || output.verified_start != 0
        || output.units.len() != kept.len()
        || !kept
            .iter()
            .zip(&output.units)
            .all(|(old, new)| mapped(old, new, first.index, shift))
        || !source.same_target(&output)
    {
        return Err(Error::Changed);
    }
    if cancelled() {
        return Err(Error::Cancelled);
    }
    Ok(VerifiedExtract {
        bytes,
        source,
        output,
    })
}
