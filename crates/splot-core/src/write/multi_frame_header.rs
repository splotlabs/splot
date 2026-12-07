// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The `multi_frame_header_obu()` writer (AV2 v1.0.0 § 5.7,
//! `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-7`) — the inverse of
//! [`crate::hls::parse_multi_frame_header`].

use crate::hls::{MfhFrameSize, MultiFrameHeader};
use crate::write::bit_writer::BitWriter;
use crate::write::error::{WriteError, WriteResult};
use crate::write::segment::write_seg_info;

const FRAME_SIZE_BITS_F4: u32 = 4;
const EXT_SEG_NUM_SEGMENTS: u8 = 16;
const BASE_SEG_NUM_SEGMENTS: u8 = 8;

/// Writes a `multi_frame_header_obu()` body (AV2 v1.0.0 § 5.7), the inverse of
/// [`crate::hls::parse_multi_frame_header`]. The OBU header and the extensible OBU tail
/// are the dispatch's job ([`crate::write::write_complete_obu`]); this writes the typed
/// body only.
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_multi_frame_header(writer: &mut BitWriter, mfh: &MultiFrameHeader) -> WriteResult<()> {
    if !writer.is_byte_aligned() {
        return Err(WriteError::WriterNotByteAligned);
    }

    let mut scratch = BitWriter::new();

    scratch.write_uvlc(mfh.mfh_seq_header_id)?;
    scratch.write_uvlc(mfh.mfh_id_minus_1)?;

    scratch.write_flag(mfh.mfh_frame_size.is_some())?;
    if let Some(frame_size) = &mfh.mfh_frame_size {
        write_frame_size(&mut scratch, frame_size)?;
    }

    scratch.write_flag(mfh.mfh_deblocking_filter_update)?;
    if mfh.mfh_deblocking_filter_update {
        for &apply in &mfh.mfh_apply_deblocking_filter {
            scratch.write_flag(apply)?;
        }
    } else if mfh.mfh_apply_deblocking_filter.iter().any(|&apply| apply) {
        return Err(non_canonical("deblocking_apply_forced_false"));
    }

    scratch.write_flag(mfh.mfh_seg_info_present_flag)?;
    write_seg_info_section(&mut scratch, mfh)?;

    writer.append(&scratch)
}

fn write_frame_size(scratch: &mut BitWriter, frame_size: &MfhFrameSize) -> WriteResult<()> {
    let width_minus_1_bits = checked_bits_minus_1(frame_size.width_bits, "frame_width_bits")?;
    let height_minus_1_bits = checked_bits_minus_1(frame_size.height_bits, "frame_height_bits")?;
    scratch.write_bits_u8(width_minus_1_bits, FRAME_SIZE_BITS_F4)?;
    scratch.write_bits_u8(height_minus_1_bits, FRAME_SIZE_BITS_F4)?;
    scratch.write_bits(frame_size.width_minus_1, u32::from(frame_size.width_bits))?;
    scratch.write_bits(frame_size.height_minus_1, u32::from(frame_size.height_bits))
}

fn checked_bits_minus_1(bits: u8, what: &'static str) -> WriteResult<u8> {
    if !(1..=16).contains(&bits) {
        return Err(non_canonical(what));
    }
    Ok(bits - 1)
}

fn write_seg_info_section(scratch: &mut BitWriter, mfh: &MultiFrameHeader) -> WriteResult<()> {
    if mfh.mfh_seg_info_present_flag {
        let ext_seg = mfh
            .mfh_ext_seg_flag
            .ok_or_else(|| non_canonical("seg_info_present_flag"))?;
        let allow_change = mfh
            .mfh_allow_seg_info_change
            .ok_or_else(|| non_canonical("seg_info_present_flag"))?;
        let segment_info = mfh
            .segment_info
            .as_ref()
            .ok_or_else(|| non_canonical("seg_info_present_flag"))?;
        scratch.write_flag(ext_seg)?;
        scratch.write_flag(allow_change)?;
        let num_segments = if ext_seg {
            EXT_SEG_NUM_SEGMENTS
        } else {
            BASE_SEG_NUM_SEGMENTS
        };
        write_seg_info(scratch, segment_info, num_segments)?;
    } else if mfh.mfh_ext_seg_flag.is_some()
        || mfh.mfh_allow_seg_info_change.is_some()
        || mfh.segment_info.is_some()
    {
        return Err(non_canonical("seg_info_present_flag"));
    }
    Ok(())
}

fn non_canonical(what: &'static str) -> WriteError {
    WriteError::NonCanonicalMultiFrameHeader { what }
}

#[cfg(test)]
include!("multi_frame_header_tests.rs");
