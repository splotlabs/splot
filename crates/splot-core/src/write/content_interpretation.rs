// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The `content_interpretation_obu()` writer (AV2 v1.0.0 § 5.15,
//! `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-15`) — the inverse of
//! [`crate::headers::content_interpretation::parse_content_interpretation`].

use crate::headers::content_interpretation::{
    AspectRatioInfo, ChromaSamplePosition, ColorDescription, ContentInterpretation,
};
use crate::headers::sequence::TimingInfo;
use crate::write::bit_writer::BitWriter;
use crate::write::error::{WriteError, WriteResult};

const F2: u32 = 2;
const COLOR_DESCRIPTION_RG: u32 = 2;
const F8: u32 = 8;
const TIMING_F32: u32 = 32;
const ASPECT_RATIO_EXTENDED_SAR: u8 = 255;

/// Writes a `content_interpretation_obu()` body (AV2 v1.0.0 § 5.15), the inverse of
/// [`crate::headers::content_interpretation::parse_content_interpretation`]. The OBU
/// header and the extensible OBU tail are the dispatch's job
/// ([`crate::write::write_complete_obu`]); this writes the typed body only.
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_content_interpretation(
    writer: &mut BitWriter,
    ci: &ContentInterpretation,
) -> WriteResult<()> {
    if !writer.is_byte_aligned() {
        return Err(WriteError::WriterNotByteAligned);
    }

    let mut scratch = BitWriter::new();
    scratch.write_bits_u8(ci.scan_type_idc.get(), F2)?;
    scratch.write_flag(ci.color_description.is_some())?;
    scratch.write_flag(ci.chroma_sample_position.is_some())?;
    scratch.write_flag(ci.aspect_ratio.is_some())?;
    scratch.write_flag(ci.timing_info.is_some())?;
    scratch.write_bits_u8(ci.reserved_2bit, F2)?;

    if let Some(color) = &ci.color_description {
        write_color_description(&mut scratch, color)?;
    }
    if let Some(chroma) = &ci.chroma_sample_position {
        write_chroma_sample_position(
            &mut scratch,
            ci.scan_type_idc.is_progressive_frame(),
            *chroma,
        )?;
    }
    if let Some(aspect) = &ci.aspect_ratio {
        write_aspect_ratio_info(&mut scratch, aspect)?;
    }
    if let Some(timing) = &ci.timing_info {
        write_timing_info(&mut scratch, timing)?;
    }

    writer.append(&scratch)
}

fn write_color_description(scratch: &mut BitWriter, color: &ColorDescription) -> WriteResult<()> {
    scratch.write_rg(color.color_description_idc, COLOR_DESCRIPTION_RG)?;
    if color.color_description_idc == 0 {
        let primaries = color
            .primaries
            .ok_or_else(|| non_canonical("color_primaries_idc"))?;
        scratch.write_bits_u8(primaries.color_primaries, F8)?;
        scratch.write_bits_u8(primaries.transfer_characteristics, F8)?;
        scratch.write_bits_u8(primaries.matrix_coefficients, F8)?;
    } else if color.primaries.is_some() {
        return Err(non_canonical("color_primaries_idc"));
    }
    scratch.write_flag(color.full_range_flag)
}

fn write_chroma_sample_position(
    scratch: &mut BitWriter,
    is_progressive_frame: bool,
    chroma: ChromaSamplePosition,
) -> WriteResult<()> {
    scratch.write_uvlc(chroma.top)?;
    if is_progressive_frame {
        if chroma.bottom != chroma.top {
            return Err(non_canonical("chroma_bottom_progressive"));
        }
    } else {
        scratch.write_uvlc(chroma.bottom)?;
    }
    Ok(())
}

fn write_aspect_ratio_info(scratch: &mut BitWriter, aspect: &AspectRatioInfo) -> WriteResult<()> {
    scratch.write_bits_u8(aspect.aspect_ratio_idc, F8)?;
    if aspect.aspect_ratio_idc == ASPECT_RATIO_EXTENDED_SAR {
        let sar = aspect
            .extended_sar
            .ok_or_else(|| non_canonical("extended_sar_idc"))?;
        scratch.write_uvlc(sar.sar_width)?;
        scratch.write_uvlc(sar.sar_height)?;
    } else if aspect.extended_sar.is_some() {
        return Err(non_canonical("extended_sar_idc"));
    }
    Ok(())
}

fn write_timing_info(scratch: &mut BitWriter, timing: &TimingInfo) -> WriteResult<()> {
    if timing.num_units_in_display_tick == 0 {
        return Err(non_canonical("timing_display_tick_zero"));
    }
    if timing.time_scale == 0 {
        return Err(non_canonical("timing_time_scale_zero"));
    }
    scratch.write_bits(timing.num_units_in_display_tick, TIMING_F32)?;
    scratch.write_bits(timing.time_scale, TIMING_F32)?;
    scratch.write_flag(timing.equal_picture_interval)?;
    if timing.equal_picture_interval {
        let ticks = timing
            .num_ticks_per_picture_minus_1
            .ok_or_else(|| non_canonical("timing_num_ticks_gate"))?;
        scratch.write_uvlc(ticks)?;
    } else if timing.num_ticks_per_picture_minus_1.is_some() {
        return Err(non_canonical("timing_num_ticks_gate"));
    }
    Ok(())
}

fn non_canonical(what: &'static str) -> WriteError {
    WriteError::NonCanonicalContentInterpretation { what }
}

#[cfg(test)]
include!("content_interpretation_tests.rs");
