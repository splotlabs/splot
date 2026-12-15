// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The `multistream_decoder_operation_obu()` writer (AV2 v1.0.0 § 5.6, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-6`) — the inverse of [`splot_core::hls::parse_msdo`].

#[cfg(test)]
use crate::write::guard::WriteError;
use crate::write::guard::{WriteResult, reject_msdo};
use splot_core::hls::{MultistreamDecoderOperation, SubStreamConfig};
use splot_core::write::BitWriter;

const NUM_STREAMS_MINUS_2_BITS: u32 = 3;
const F5: u32 = 5;
const LARGE_PICTURE_IDC_BITS: u32 = 3;
const TIER_BITS: u32 = 1;

/// Writes a `multistream_decoder_operation_obu()` body (AV2 v1.0.0 § 5.6), the inverse of [`splot_core::hls::parse_msdo`]. The OBU header and the `trailing_bits()` tail are the dispatch's job ([`crate::write::write_complete_obu`]); this writes the typed body only.
///
/// # Errors
/// Returns [`crate::write::WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_msdo(writer: &mut BitWriter, msdo: &MultistreamDecoderOperation) -> WriteResult<()> {
    writer.draft_aligned(|writer| {
        let count = usize::from(msdo.num_streams_minus_2) + 2;
        reject_msdo(
            usize::from(msdo.sub_stream_count) != count || count > msdo.sub_streams.len(),
            "sub_stream_count",
        )?;
        let zero = SubStreamConfig {
            sub_xlayer_id: 0,
            sub_stream_max_profile: 0,
            sub_stream_max_level: 0,
            sub_stream_max_tier: 0,
        };
        reject_msdo(
            msdo.sub_streams[count..].iter().any(|slot| *slot != zero),
            "unused_sub_stream",
        )?;
        reject_msdo(
            msdo.multistream_large_picture_idc.is_some() == msdo.multistream_even_allocation_flag,
            "large_picture_idc_flag",
        )?;
        writer.write_bits_u8(msdo.num_streams_minus_2, NUM_STREAMS_MINUS_2_BITS)?;
        writer.write_bits_u8(msdo.multistream_profile_idc.get(), F5)?;
        writer.write_bits_u8(msdo.multistream_level_idx, F5)?;
        writer.write_bits_u8(msdo.multistream_tier, TIER_BITS)?;
        writer.write_flag(msdo.multistream_even_allocation_flag)?;
        if let Some(large_picture_idc) = msdo.multistream_large_picture_idc {
            writer.write_bits_u8(large_picture_idc, LARGE_PICTURE_IDC_BITS)?;
        }
        for sub in &msdo.sub_streams[..count] {
            writer.write_bits_u8(sub.sub_xlayer_id, F5)?;
            writer.write_bits_u8(sub.sub_stream_max_profile, F5)?;
            writer.write_bits_u8(sub.sub_stream_max_level, F5)?;
            writer.write_bits_u8(sub.sub_stream_max_tier, TIER_BITS)?;
        }
        writer.write_flag(msdo.multistream_doh_constraint_flag)
    })
}

#[cfg(test)]
#[path = "msdo_tests.rs"]
mod msdo_tests;
