// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Copy complete units and verify the resulting stream. Keep each length field
//! with its OBU (AV2 § B.2, `docs/spec/av2/1.0.0/annex-b-length-delimited-bitstream-format.md`).

use splot_core::ivf::{IVF_FRAME_HEADER_SIZE, write_ivf_header};
use splot_decode::DecodeLimits;
use splot_decode::extraction::{
    ExtractionError as Error, OutputEvidence, OutputUnit, inspect_output,
};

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
    let mut bytes = Vec::new();
    let mut from = first.payload.start;
    if let Some(h) = &mut header {
        h.frame_count = u32::try_from(kept.len()).map_err(|_| Error::Limit)?;
        write_ivf_header(&mut bytes, h).map_err(|_| Error::Container)?;
        from = from
            .checked_sub(IVF_FRAME_HEADER_SIZE as u64)
            .ok_or(Error::Container)?;
    }
    let shift = from
        .checked_sub(bytes.len() as u64)
        .ok_or(Error::Container)?;
    let range = input
        .get(from as usize..last.payload.end as usize)
        .ok_or(Error::Target)?;
    bytes
        .try_reserve_exact(range.len())
        .map_err(|_| Error::Limit)?;
    bytes.extend_from_slice(range);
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
