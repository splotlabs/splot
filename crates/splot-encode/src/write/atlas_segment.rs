// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The `atlas_segment_info_obu()` writer (AV2 v1.0.0 § 5.9, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-9`) — the inverse of [`splot_core::headers::atlas_segment::parse_atlas_segment`].

use splot_core::headers::atlas_segment::{
    AtlasBasicInfo, AtlasEnhancedInfo, AtlasLabelSegmentInfo, AtlasModeInfo, AtlasMultistreamInfo,
    AtlasRegionInfo, AtlasRegionToSegmentMapping, AtlasSegment, AtlasSegmentMode,
    AtlasSegmentRegion, AtlasSingleInfo,
};

fn insert_atlas_input_stream_id(seen: &mut u32, id: u8) -> bool {
    let bit = 1 << id;
    let new = *seen & bit == 0;
    *seen |= bit;
    new
}
use crate::write::guard::{WriteResult, err_atlas as non_canonical, reject_atlas};
use splot_core::write::BitWriter;

const ATLAS_SEGMENT_ID_BITS: u32 = 3;
const INPUT_STREAM_ID_BITS: u32 = 5;
const LABEL_SEGMENT_ID_BITS: u32 = 8;
const BACKGROUND_F8: u32 = 8;
const MAX_NUM_ATLAS_SEGMENTS: u32 = 256;
const MAX_ATLAS_COLS: u32 = 64;
const MAX_ATLAS_ROWS: u32 = 64;

/// Writes an `atlas_segment_info_obu()` body (AV2 v1.0.0 § 5.9), the inverse of [`splot_core::headers::atlas_segment::parse_atlas_segment`]. The OBU header and the extensible OBU tail are the dispatch's job ([`crate::write::write_complete_obu`]); this writes the typed body only.
///
/// # Errors
/// Returns [`crate::write::WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_atlas_segment(writer: &mut BitWriter, atlas: &AtlasSegment) -> WriteResult<()> {
    writer.draft_aligned(|writer| {
        reject_atlas(
            !mode_matches_info(atlas.mode, &atlas.mode_info),
            "mode_info_variant",
        )?;
        let derived_num_segments = derive_num_segments(&atlas.mode_info)?;
        reject_atlas(atlas.num_segments != derived_num_segments, "num_segments")?;
        writer.write_bits_u8(atlas.atlas_segment_id, ATLAS_SEGMENT_ID_BITS)?;
        writer.write_uvlc(atlas.mode.idc())?;
        match &atlas.mode_info {
            AtlasModeInfo::Enhanced(info) => write_enhanced_atlas_info(writer, info)?,
            AtlasModeInfo::Basic(info) => write_basic_info(writer, info)?,
            AtlasModeInfo::Single(info) => write_single_info(writer, *info)?,
            AtlasModeInfo::Multistream(info) => write_multistream_info(writer, info, false)?,
            AtlasModeInfo::MultistreamAlpha(info) => write_multistream_info(writer, info, true)?,
            _ => return Err(non_canonical("mode_info_variant")),
        }
        write_label_segment_info(writer, &atlas.label, derived_num_segments)
    })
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
        _ => return Err(non_canonical("mode_info_variant")),
    };
    reject_atlas(minus_1 >= MAX_NUM_ATLAS_SEGMENTS, "segment_count")?;
    Ok(minus_1 + 1)
}

fn check_segment_count(minus_1: u32, len: usize) -> WriteResult<()> {
    reject_atlas(
        minus_1 >= MAX_NUM_ATLAS_SEGMENTS || len != minus_1 as usize + 1,
        "segment_count",
    )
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
    reject_atlas(
        region.num_region_columns_minus_1 >= MAX_ATLAS_COLS
            || region.num_region_rows_minus_1 >= MAX_ATLAS_ROWS,
        "region_dimension",
    )?;
    let columns = region.num_region_columns_minus_1 + 1;
    let rows = region.num_region_rows_minus_1 + 1;
    reject_atlas(
        region.num_regions_in_atlas != columns.saturating_mul(rows),
        "num_regions_in_atlas",
    )?;
    let dims_bad = if region.uniform_spacing {
        region.region_width_minus_1.is_none()
            || region.region_height_minus_1.is_none()
            || !region.column_widths_minus_1.is_empty()
            || !region.row_heights_minus_1.is_empty()
    } else {
        region.region_width_minus_1.is_some()
            || region.region_height_minus_1.is_some()
            || region.column_widths_minus_1.len() != columns as usize
            || region.row_heights_minus_1.len() != rows as usize
    };
    reject_atlas(dims_bad, "region_uniform_dims")?;
    scratch.write_uvlc(region.num_region_columns_minus_1)?;
    scratch.write_uvlc(region.num_region_rows_minus_1)?;
    scratch.write_flag(region.uniform_spacing)?;
    if let (true, Some(width), Some(height)) = (
        region.uniform_spacing,
        region.region_width_minus_1,
        region.region_height_minus_1,
    ) {
        scratch.write_uvlc(width)?;
        scratch.write_uvlc(height)?;
    } else {
        for &v in region
            .column_widths_minus_1
            .iter()
            .chain(&region.row_heights_minus_1)
        {
            scratch.write_uvlc(v)?;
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
        reject_atlas(
            !mapping.segments.is_empty()
                || mapping.num_atlas_segments_minus_1
                    != region.num_regions_in_atlas.saturating_sub(1),
            "single_region_segments",
        )?;
    } else {
        check_segment_count(mapping.num_atlas_segments_minus_1, mapping.segments.len())?;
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
    check_segment_count(info.num_atlas_segments_minus_1, info.segments.len())?;
    scratch.write_flag(info.stream_id_present)?;
    scratch.write_uvlc(info.width)?;
    scratch.write_uvlc(info.height)?;
    scratch.write_uvlc(info.num_atlas_segments_minus_1)?;
    let mut seen_stream_ids = 0;
    for segment in &info.segments {
        match (info.stream_id_present, segment.input_stream_id) {
            (true, Some(id)) => write_input_stream_id(scratch, id, &mut seen_stream_ids)?,
            (false, None) => {}
            _ => return Err(non_canonical("stream_id_gate")),
        }
        write_rect_uvlc(
            scratch,
            segment.top_left_pos_x,
            segment.top_left_pos_y,
            segment.width,
            segment.height,
        )?;
    }
    Ok(())
}

fn write_multistream_info(
    scratch: &mut BitWriter,
    info: &AtlasMultistreamInfo,
    with_alpha: bool,
) -> WriteResult<()> {
    reject_atlas(
        info.alpha_segments_present.is_some() != with_alpha,
        "alpha_segments_gate",
    )?;
    check_segment_count(info.num_atlas_segments_minus_1, info.segments.len())?;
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
        let codes_alpha = alpha_coded && i as u32 != last_index;
        reject_atlas(
            !codes_alpha && segment.alpha_segment_flag,
            "alpha_segments_gate",
        )?;
        write_input_stream_id(scratch, segment.input_stream_id, &mut seen_stream_ids)?;
        write_rect_uvlc(
            scratch,
            segment.top_left_pos_x,
            segment.top_left_pos_y,
            segment.width,
            segment.height,
        )?;
        if codes_alpha {
            scratch.write_flag(segment.alpha_segment_flag)?;
        }
    }
    Ok(())
}

fn write_rect_uvlc(scratch: &mut BitWriter, x: u32, y: u32, w: u32, h: u32) -> WriteResult<()> {
    scratch.write_uvlc(x)?;
    scratch.write_uvlc(y)?;
    scratch.write_uvlc(w)?;
    scratch.write_uvlc(h)
}

fn write_input_stream_id(scratch: &mut BitWriter, id: u8, seen: &mut u32) -> WriteResult<()> {
    scratch.write_bits_u8(id, INPUT_STREAM_ID_BITS)?;
    reject_atlas(
        !insert_atlas_input_stream_id(seen, id),
        "duplicate_input_stream_id",
    )
}

fn write_label_segment_info(
    scratch: &mut BitWriter,
    label: &AtlasLabelSegmentInfo,
    num_segments: u32,
) -> WriteResult<()> {
    reject_atlas(
        label.segment_ids.len() != num_segments as usize,
        "label_segment_count",
    )?;
    scratch.write_flag(label.signaled_atlas_segment_ids)?;
    if label.signaled_atlas_segment_ids {
        for &id in &label.segment_ids {
            scratch.write_bits_u8(id, LABEL_SEGMENT_ID_BITS)?;
        }
    } else {
        for (i, &id) in label.segment_ids.iter().enumerate() {
            let expected = u8::try_from(i).unwrap_or(u8::MAX);
            reject_atlas(id != expected, "label_unsignaled_ids")?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "atlas_segment_tests.rs"]
mod atlas_segment_tests;
