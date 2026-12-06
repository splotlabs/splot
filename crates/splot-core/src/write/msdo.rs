// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The `multistream_decoder_operation_obu()` writer (AV2 v1.0.0 § 5.6,
//! `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-6`) — the inverse of
//! [`crate::hls::parse_msdo`].

use crate::hls::{MultistreamDecoderOperation, SubStreamConfig};
use crate::write::bit_writer::BitWriter;
use crate::write::error::{WriteError, WriteResult};

const NUM_STREAMS_MINUS_2_BITS: u32 = 3;
const F5: u32 = 5;
const LARGE_PICTURE_IDC_BITS: u32 = 3;
const TIER_BITS: u32 = 1;

/// Writes a `multistream_decoder_operation_obu()` body (AV2 v1.0.0 § 5.6), the inverse of
/// [`crate::hls::parse_msdo`]. The OBU header and the `trailing_bits()` tail are the dispatch's job
/// ([`crate::write::write_complete_obu`]); this writes the typed body only.
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_msdo(writer: &mut BitWriter, msdo: &MultistreamDecoderOperation) -> WriteResult<()> {
    if !writer.is_byte_aligned() {
        return Err(WriteError::WriterNotByteAligned);
    }

    let count = usize::from(msdo.num_streams_minus_2) + 2;
    if usize::from(msdo.sub_stream_count) != count || count > msdo.sub_streams.len() {
        return Err(WriteError::NonCanonicalMsdo {
            what: "sub_stream_count",
        });
    }
    let zero = SubStreamConfig {
        sub_xlayer_id: 0,
        sub_stream_max_profile: 0,
        sub_stream_max_level: 0,
        sub_stream_max_tier: 0,
    };
    if msdo.sub_streams[count..].iter().any(|slot| *slot != zero) {
        return Err(WriteError::NonCanonicalMsdo {
            what: "unused_sub_stream",
        });
    }
    if msdo.multistream_large_picture_idc.is_some() == msdo.multistream_even_allocation_flag {
        return Err(WriteError::NonCanonicalMsdo {
            what: "large_picture_idc_flag",
        });
    }

    let mut scratch = BitWriter::new();
    scratch.write_bits_u8(msdo.num_streams_minus_2, NUM_STREAMS_MINUS_2_BITS)?;
    scratch.write_bits_u8(msdo.multistream_profile_idc.get(), F5)?;
    scratch.write_bits_u8(msdo.multistream_level_idx, F5)?;
    scratch.write_bits_u8(msdo.multistream_tier, TIER_BITS)?;
    scratch.write_flag(msdo.multistream_even_allocation_flag)?;
    if let Some(large_picture_idc) = msdo.multistream_large_picture_idc {
        scratch.write_bits_u8(large_picture_idc, LARGE_PICTURE_IDC_BITS)?;
    }
    for sub in &msdo.sub_streams[..count] {
        scratch.write_bits_u8(sub.sub_xlayer_id, F5)?;
        scratch.write_bits_u8(sub.sub_stream_max_profile, F5)?;
        scratch.write_bits_u8(sub.sub_stream_max_level, F5)?;
        scratch.write_bits_u8(sub.sub_stream_max_tier, TIER_BITS)?;
    }
    scratch.write_flag(msdo.multistream_doh_constraint_flag)?;
    writer.append(&scratch)
}

#[cfg(test)]
include!("msdo_tests.rs");
