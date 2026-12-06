// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The `atlas_segment_info_obu()` writer (AV2 v1.0.0 § 5.9,
//! `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-9`) — the inverse of
//! [`crate::headers::atlas_segment::parse_atlas_segment`].

use crate::headers::atlas_segment::{
    AtlasBasicInfo, AtlasBasicSegment, AtlasEnhancedInfo, AtlasLabelSegmentInfo, AtlasModeInfo,
    AtlasMultistreamInfo, AtlasMultistreamSegment, AtlasRegionInfo, AtlasRegionToSegmentMapping,
    AtlasSegment, AtlasSegmentMode, AtlasSegmentRegion, AtlasSingleInfo,
    insert_atlas_input_stream_id,
};
use crate::write::bit_writer::BitWriter;
use crate::write::error::{WriteError, WriteResult};

const ATLAS_SEGMENT_ID_BITS: u32 = 3;
const INPUT_STREAM_ID_BITS: u32 = 5;
const LABEL_SEGMENT_ID_BITS: u32 = 8;
const BACKGROUND_F8: u32 = 8;
const MAX_NUM_ATLAS_SEGMENTS: u32 = 256;
const MAX_ATLAS_COLS: u32 = 64;
const MAX_ATLAS_ROWS: u32 = 64;

/// Writes an `atlas_segment_info_obu()` body (AV2 v1.0.0 § 5.9), the inverse of
/// [`crate::headers::atlas_segment::parse_atlas_segment`]. The OBU header and the
/// extensible OBU tail are the dispatch's job ([`crate::write::write_complete_obu`]);
/// this writes the typed body only.
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_atlas_segment(writer: &mut BitWriter, atlas: &AtlasSegment) -> WriteResult<()> {
    if !writer.is_byte_aligned() {
        return Err(WriteError::WriterNotByteAligned);
    }

    if !mode_matches_info(atlas.mode, &atlas.mode_info) {
        return Err(non_canonical("mode_info_variant"));
    }

    let derived_num_segments = derive_num_segments(&atlas.mode_info)?;
    if atlas.num_segments != derived_num_segments {
        return Err(non_canonical("num_segments"));
    }

    let mut scratch = BitWriter::new();
    scratch.write_bits_u8(atlas.atlas_segment_id, ATLAS_SEGMENT_ID_BITS)?;
    scratch.write_uvlc(atlas.mode.idc())?;

    match &atlas.mode_info {
        AtlasModeInfo::Enhanced(info) => write_enhanced_atlas_info(&mut scratch, info)?,
        AtlasModeInfo::Basic(info) => write_basic_info(&mut scratch, info)?,
        AtlasModeInfo::Single(info) => write_single_info(&mut scratch, *info)?,
        AtlasModeInfo::Multistream(info) => write_multistream_info(&mut scratch, info, false)?,
        AtlasModeInfo::MultistreamAlpha(info) => write_multistream_info(&mut scratch, info, true)?,
    }

    write_label_segment_info(&mut scratch, &atlas.label, derived_num_segments)?;

    writer.append(&scratch)
}

fn mode_matches_info(mode: AtlasSegmentMode, info: &AtlasModeInfo) -> bool {
    matches!(
        (mode, info),
        (AtlasSegmentMode::Enhanced, AtlasModeInfo::Enhanced(_))
            | (AtlasSegmentMode::Basic, AtlasModeInfo::Basic(_))
            | (AtlasSegmentMode::Single, AtlasModeInfo::Single(_))
            | (AtlasSegmentMode::Multistream, AtlasModeInfo::Multistream(_))
            | (
                AtlasSegmentMode::MultistreamAlpha,
                AtlasModeInfo::MultistreamAlpha(_)
            )
    )
}

fn derive_num_segments(info: &AtlasModeInfo) -> WriteResult<u32> {
    let minus_1 = match info {
        AtlasModeInfo::Single(_) => return Ok(1),
        AtlasModeInfo::Enhanced(info) => info.mapping.num_atlas_segments_minus_1,
        AtlasModeInfo::Basic(info) => info.num_atlas_segments_minus_1,
        AtlasModeInfo::Multistream(info) | AtlasModeInfo::MultistreamAlpha(info) => {
            info.num_atlas_segments_minus_1
        }
    };
    if minus_1 >= MAX_NUM_ATLAS_SEGMENTS {
        return Err(non_canonical("segment_count"));
    }
    Ok(minus_1 + 1)
}

fn write_single_info(scratch: &mut BitWriter, info: AtlasSingleInfo) -> WriteResult<()> {
    scratch.write_uvlc(info.nominal_width_minus_1)?;
    scratch.write_uvlc(info.nominal_height_minus_1)
}

fn write_enhanced_atlas_info(scratch: &mut BitWriter, info: &AtlasEnhancedInfo) -> WriteResult<()> {
    write_region_info(scratch, &info.region)?;
    write_region_to_segment_mapping(scratch, &info.region, &info.mapping)
}

fn write_region_info(scratch: &mut BitWriter, region: &AtlasRegionInfo) -> WriteResult<()> {
    if region.num_region_columns_minus_1 >= MAX_ATLAS_COLS
        || region.num_region_rows_minus_1 >= MAX_ATLAS_ROWS
    {
        return Err(non_canonical("region_dimension"));
    }
    let columns = region.num_region_columns_minus_1 + 1;
    let rows = region.num_region_rows_minus_1 + 1;

    if region.num_regions_in_atlas != columns.saturating_mul(rows) {
        return Err(non_canonical("num_regions_in_atlas"));
    }

    if region.uniform_spacing {
        if region.region_width_minus_1.is_none()
            || region.region_height_minus_1.is_none()
            || !region.column_widths_minus_1.is_empty()
            || !region.row_heights_minus_1.is_empty()
        {
            return Err(non_canonical("region_uniform_dims"));
        }
    } else if region.region_width_minus_1.is_some()
        || region.region_height_minus_1.is_some()
        || region.column_widths_minus_1.len() != columns as usize
        || region.row_heights_minus_1.len() != rows as usize
    {
        return Err(non_canonical("region_uniform_dims"));
    }

    scratch.write_uvlc(region.num_region_columns_minus_1)?;
    scratch.write_uvlc(region.num_region_rows_minus_1)?;
    scratch.write_flag(region.uniform_spacing)?;
    if region.uniform_spacing {
        let width = region
            .region_width_minus_1
            .ok_or_else(|| non_canonical("region_uniform_dims"))?;
        let height = region
            .region_height_minus_1
            .ok_or_else(|| non_canonical("region_uniform_dims"))?;
        scratch.write_uvlc(width)?;
        scratch.write_uvlc(height)?;
    } else {
        for &width in &region.column_widths_minus_1 {
            scratch.write_uvlc(width)?;
        }
        for &height in &region.row_heights_minus_1 {
            scratch.write_uvlc(height)?;
        }
    }
    Ok(())
}

fn write_region_to_segment_mapping(
    scratch: &mut BitWriter,
    region: &AtlasRegionInfo,
    mapping: &AtlasRegionToSegmentMapping,
) -> WriteResult<()> {
    scratch.write_flag(mapping.single_region_per_atlas_segment)?;
    if mapping.single_region_per_atlas_segment {
        if !mapping.segments.is_empty() {
            return Err(non_canonical("single_region_segments"));
        }
        if mapping.num_atlas_segments_minus_1 != region.num_regions_in_atlas.saturating_sub(1) {
            return Err(non_canonical("single_region_segments"));
        }
    } else {
        if mapping.num_atlas_segments_minus_1 >= MAX_NUM_ATLAS_SEGMENTS {
            return Err(non_canonical("segment_count"));
        }
        let count = mapping.num_atlas_segments_minus_1 as usize + 1;
        if mapping.segments.len() != count {
            return Err(non_canonical("segment_count"));
        }
        scratch.write_uvlc(mapping.num_atlas_segments_minus_1)?;
        for segment in &mapping.segments {
            write_segment_region(scratch, segment)?;
        }
    }
    Ok(())
}

fn write_segment_region(scratch: &mut BitWriter, segment: &AtlasSegmentRegion) -> WriteResult<()> {
    scratch.write_uvlc(segment.top_left_region_column)?;
    scratch.write_uvlc(segment.top_left_region_row)?;
    scratch.write_uvlc(segment.bottom_right_region_column_off)?;
    scratch.write_uvlc(segment.bottom_right_region_row_off)
}

fn write_basic_info(scratch: &mut BitWriter, info: &AtlasBasicInfo) -> WriteResult<()> {
    if info.num_atlas_segments_minus_1 >= MAX_NUM_ATLAS_SEGMENTS {
        return Err(non_canonical("segment_count"));
    }
    let count = info.num_atlas_segments_minus_1 as usize + 1;
    if info.segments.len() != count {
        return Err(non_canonical("segment_count"));
    }

    scratch.write_flag(info.stream_id_present)?;
    scratch.write_uvlc(info.width)?;
    scratch.write_uvlc(info.height)?;
    scratch.write_uvlc(info.num_atlas_segments_minus_1)?;
    let mut seen_stream_ids = 0;
    for segment in &info.segments {
        write_basic_segment(
            scratch,
            info.stream_id_present,
            segment,
            &mut seen_stream_ids,
        )?;
    }
    Ok(())
}

fn write_basic_segment(
    scratch: &mut BitWriter,
    stream_id_present: bool,
    segment: &AtlasBasicSegment,
    seen_stream_ids: &mut u32,
) -> WriteResult<()> {
    if stream_id_present {
        let stream_id = segment
            .input_stream_id
            .ok_or_else(|| non_canonical("stream_id_gate"))?;
        write_input_stream_id(scratch, stream_id, seen_stream_ids)?;
    } else if segment.input_stream_id.is_some() {
        return Err(non_canonical("stream_id_gate"));
    }
    scratch.write_uvlc(segment.top_left_pos_x)?;
    scratch.write_uvlc(segment.top_left_pos_y)?;
    scratch.write_uvlc(segment.width)?;
    scratch.write_uvlc(segment.height)
}

fn write_multistream_info(
    scratch: &mut BitWriter,
    info: &AtlasMultistreamInfo,
    with_alpha: bool,
) -> WriteResult<()> {
    if info.alpha_segments_present.is_some() != with_alpha {
        return Err(non_canonical("alpha_segments_gate"));
    }
    if info.num_atlas_segments_minus_1 >= MAX_NUM_ATLAS_SEGMENTS {
        return Err(non_canonical("segment_count"));
    }
    let count = info.num_atlas_segments_minus_1 as usize + 1;
    if info.segments.len() != count {
        return Err(non_canonical("segment_count"));
    }

    scratch.write_uvlc(info.width)?;
    scratch.write_uvlc(info.height)?;
    scratch.write_uvlc(info.num_atlas_segments_minus_1)?;
    if let Some(alpha_present) = info.alpha_segments_present {
        scratch.write_flag(alpha_present)?;
    }
    scratch.write_flag(info.background.is_some())?;
    if let Some((red, green, blue)) = info.background {
        scratch.write_bits_u8(red, BACKGROUND_F8)?;
        scratch.write_bits_u8(green, BACKGROUND_F8)?;
        scratch.write_bits_u8(blue, BACKGROUND_F8)?;
    }

    let alpha_coded = info.alpha_segments_present == Some(true);
    let last_index = info.num_atlas_segments_minus_1;
    let mut seen_stream_ids = 0;
    for (i, segment) in info.segments.iter().enumerate() {
        let is_last = i as u32 == last_index;
        let codes_alpha = alpha_coded && !is_last;
        if !codes_alpha && segment.alpha_segment_flag {
            return Err(non_canonical("alpha_segments_gate"));
        }
        write_multistream_segment(scratch, segment, codes_alpha, &mut seen_stream_ids)?;
    }
    Ok(())
}

fn write_multistream_segment(
    scratch: &mut BitWriter,
    segment: &AtlasMultistreamSegment,
    codes_alpha: bool,
    seen_stream_ids: &mut u32,
) -> WriteResult<()> {
    write_input_stream_id(scratch, segment.input_stream_id, seen_stream_ids)?;
    scratch.write_uvlc(segment.top_left_pos_x)?;
    scratch.write_uvlc(segment.top_left_pos_y)?;
    scratch.write_uvlc(segment.width)?;
    scratch.write_uvlc(segment.height)?;
    if codes_alpha {
        scratch.write_flag(segment.alpha_segment_flag)?;
    }
    Ok(())
}

fn write_input_stream_id(scratch: &mut BitWriter, id: u8, seen: &mut u32) -> WriteResult<()> {
    scratch.write_bits_u8(id, INPUT_STREAM_ID_BITS)?;
    if !insert_atlas_input_stream_id(seen, id) {
        return Err(non_canonical("duplicate_input_stream_id"));
    }
    Ok(())
}

fn write_label_segment_info(
    scratch: &mut BitWriter,
    label: &AtlasLabelSegmentInfo,
    num_segments: u32,
) -> WriteResult<()> {
    if label.segment_ids.len() != num_segments as usize {
        return Err(non_canonical("label_segment_count"));
    }

    scratch.write_flag(label.signaled_atlas_segment_ids)?;
    if label.signaled_atlas_segment_ids {
        for &id in &label.segment_ids {
            scratch.write_bits_u8(id, LABEL_SEGMENT_ID_BITS)?;
        }
    } else {
        for (i, &id) in label.segment_ids.iter().enumerate() {
            let expected = u8::try_from(i).unwrap_or(u8::MAX);
            if id != expected {
                return Err(non_canonical("label_unsignaled_ids"));
            }
        }
    }
    Ok(())
}

fn non_canonical(what: &'static str) -> WriteError {
    WriteError::NonCanonicalAtlasSegment { what }
}

#[cfg(test)]
include!("atlas_segment_tests.rs");
