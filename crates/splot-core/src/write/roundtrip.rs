// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The writer round-trip harness (`ENC-BITSTREAM-WRITER`): `parse → write → reparse` over the
//! complete-OBU dispatch ([`crate::write::write_complete_obu`]).

use crate::annexb::parse_annex_b_obus;
use crate::obu::{ObuHeader, ParsedObu, PayloadStatus};
use crate::write::bit_writer::BitWriter;
use crate::write::dispatch::write_complete_obu;
use crate::write::error::{WriteError, WriteResult};
use crate::write::metadata::{metadata_group_unit_passthrough_len, metadata_unit_passthrough_len};

/// The result of round-tripping one OBU through [`roundtrip_obu`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoundtripOutcome {
    /// The OBU was written via [`crate::write::write_complete_obu`] and reparsed to a model equal to
    /// the input — a clean round-trip.
    RoundTripped,
    /// A round-trip defect for a *parser-produced* model: a writer reject, an unrecoverable
    /// passthrough, a reparse failure, or a header / model mismatch. `reason` names the class.
    Failed {
        /// A short, stable label for the failure class (for a fuzz panic message / test assertion).
        reason: &'static str,
    },
}

/// Recovers the opaque `passthrough` bytes needed to re-write `parsed` (parsed from `payload`) via
/// [`crate::write::write_complete_obu`], sufficient for a *semantic* round-trip.
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn recover_roundtrip_passthrough(payload: &[u8], parsed: &ParsedObu) -> WriteResult<Vec<u8>> {
    match parsed {
        ParsedObu::Padding(pad) => slice_recover(payload, pad.padding_len),
        ParsedObu::MetadataShort(obu) => {
            let len = obu.unit.as_ref().map_or(0, metadata_unit_passthrough_len);
            zero_fill_recover(payload, len)
        }
        ParsedObu::MetadataGroup(obu) => {
            let len = obu
                .units
                .iter()
                .try_fold(0usize, |acc, unit| {
                    acc.checked_add(metadata_group_unit_passthrough_len(unit))
                })
                .ok_or(WriteError::NonCanonicalMetadata {
                    what: "roundtrip_passthrough_len",
                })?;
            zero_fill_recover(payload, len)
        }
        _ => Ok(Vec::new()),
    }
}

fn slice_recover(payload: &[u8], len: usize) -> WriteResult<Vec<u8>> {
    payload
        .get(..len)
        .map(<[u8]>::to_vec)
        .ok_or(WriteError::NonCanonicalMetadata {
            what: "roundtrip_passthrough_len",
        })
}

fn zero_fill_recover(payload: &[u8], len: usize) -> WriteResult<Vec<u8>> {
    if len > payload.len() {
        return Err(WriteError::NonCanonicalMetadata {
            what: "roundtrip_passthrough_len",
        });
    }
    Ok(vec![0u8; len])
}

/// Round-trips one OBU: recovers the passthrough, writes the complete OBU via
/// [`crate::write::write_complete_obu`], frames it with the Annex B size prefix, reparses, and
/// reports whether the reparsed `ParsedObu` equals `parsed`.
#[must_use]
pub fn roundtrip_obu(header: &ObuHeader, payload: &[u8], parsed: &ParsedObu) -> RoundtripOutcome {
    let Ok(passthrough) = recover_roundtrip_passthrough(payload, parsed) else {
        return RoundtripOutcome::Failed {
            reason: "passthrough_unrecoverable",
        };
    };

    let mut complete_writer = BitWriter::new();
    if write_complete_obu(&mut complete_writer, header, parsed, &passthrough).is_err() {
        return RoundtripOutcome::Failed {
            reason: "write_rejected",
        };
    }
    let complete = complete_writer.into_bytes();

    let Ok(total) = u32::try_from(complete.len()) else {
        return RoundtripOutcome::Failed {
            reason: "oversize_obu",
        };
    };
    let mut framed = BitWriter::new();
    if framed.write_leb128(total).is_err() || framed.write_le(&complete).is_err() {
        return RoundtripOutcome::Failed {
            reason: "reframe_failed",
        };
    }
    let bytes = framed.into_bytes();

    let Ok(obus) = parse_annex_b_obus(&bytes) else {
        return RoundtripOutcome::Failed {
            reason: "reparse_failed",
        };
    };
    let [env] = obus.as_slice() else {
        return RoundtripOutcome::Failed { reason: "reframed" };
    };
    if env.header != *header {
        return RoundtripOutcome::Failed {
            reason: "header_mismatch",
        };
    }
    match env.payload_status() {
        Ok(PayloadStatus::Parsed(reparsed)) if reparsed == *parsed => {
            RoundtripOutcome::RoundTripped
        }
        Ok(PayloadStatus::Parsed(_)) => RoundtripOutcome::Failed {
            reason: "model_mismatch",
        },
        _ => RoundtripOutcome::Failed {
            reason: "reparse_not_parsed",
        },
    }
}

#[cfg(test)]
include!("roundtrip_tests.rs");
