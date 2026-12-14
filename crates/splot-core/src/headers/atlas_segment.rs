// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 atlas segment info OBU syntax model (AV2 v1.0.0 § 5.9).

use crate::bitio::BitReader;
use crate::error::{AtlasSegmentErrorKind, Error, Result};
use crate::syntax::{SyntaxObserver, SyntaxReader};
use crate::types::ExtendedLayerId;

const MAX_NUM_ATLAS_SEGMENTS: u32 = 256;
const MAX_ATLAS_COLS: u32 = 64;
const MAX_ATLAS_ROWS: u32 = 64;

/// `ats_atlas_segment_mode_idc` (AV2 v1.0.0 § 6.9, Table 6.11).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AtlasSegmentMode {
    /// `ENHANCED_ATLAS` (0): region grid plus region-to-segment mapping.
    Enhanced,
    /// `BASIC_ATLAS` (1): explicit per-segment rectangles.
    Basic,
    /// `SINGLE_ATLAS` (2): one segment with nominal dimensions.
    Single,
    /// `MULTISTREAM_ATLAS` (3): per-segment input-stream composition.
    Multistream,
    /// `MULTISTREAM_ALPHA_ATLAS` (4): multistream plus per-segment alpha flags.
    MultistreamAlpha,
}

impl AtlasSegmentMode {
    /// Maps an `ats_atlas_segment_mode_idc` value to a mode, returning `None` for the out-of-range values (`> 4`) that have no defined syntax (AV2 § 6.9).
    #[must_use]
    pub const fn from_idc(idc: u32) -> Option<Self> {
        const MODES: [AtlasSegmentMode; 5] = [
            AtlasSegmentMode::Enhanced,
            AtlasSegmentMode::Basic,
            AtlasSegmentMode::Single,
            AtlasSegmentMode::Multistream,
            AtlasSegmentMode::MultistreamAlpha,
        ];
        if (idc as usize) < MODES.len() {
            Some(MODES[idc as usize])
        } else {
            None
        }
    }
    #[doc(hidden)]
    #[must_use]
    pub const fn requires_global_scope(self) -> bool {
        matches!(self, Self::Multistream | Self::MultistreamAlpha)
    }

    /// Returns the `ats_atlas_segment_mode_idc` value for this mode.
    #[must_use]
    pub const fn idc(self) -> u32 {
        match self {
            Self::Enhanced => 0,
            Self::Basic => 1,
            Self::Single => 2,
            Self::Multistream => 3,
            Self::MultistreamAlpha => 4,
        }
    }
}

/// Parsed `atlas_segment_info_obu()` syntax (AV2 v1.0.0 § 5.9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtlasSegment {
    /// `atlas_segment_id[obu_xlayer_id]` (`f(3)`): the atlas id (= `xAId`).
    pub atlas_segment_id: u8,
    /// `ats_atlas_segment_mode_idc` mapped to its mode.
    pub mode: AtlasSegmentMode,
    /// `numSegments`: the number of atlas segments derived from the mode.
    pub num_segments: u32,
    /// The per-mode parsed information.
    pub mode_info: AtlasModeInfo,
    /// `ats_label_segment_info()` (AV2 § 5.9.1): the segment-id assignment.
    pub label: AtlasLabelSegmentInfo,
}

/// The per-mode body of an atlas segment info OBU (AV2 v1.0.0 § 5.9).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum AtlasModeInfo {
    /// `ats_enhanced_atlas_info()` (AV2 § 5.9.2).
    Enhanced(AtlasEnhancedInfo),
    /// `ats_basic_info()` (AV2 § 5.9.5).
    Basic(AtlasBasicInfo),
    /// The `SINGLE_ATLAS` nominal dimensions (AV2 § 5.9).
    Single(AtlasSingleInfo),
    /// `ats_multistream_info()` (AV2 § 5.9.3).
    Multistream(AtlasMultistreamInfo),
    /// `ats_multistream_with_alpha_info()` (AV2 § 5.9.4).
    MultistreamAlpha(AtlasMultistreamInfo),
}

/// The `SINGLE_ATLAS` nominal dimensions (AV2 v1.0.0 § 5.9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtlasSingleInfo {
    /// `ats_nominal_width_minus_1[xAId]` (`uvlc()`).
    pub nominal_width_minus_1: u32,
    /// `ats_nominal_height_minus_1[xAId]` (`uvlc()`).
    pub nominal_height_minus_1: u32,
}

/// `ats_enhanced_atlas_info(xAId)` (AV2 v1.0.0 § 5.9.2).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct AtlasEnhancedInfo {
    /// `ats_region_info(xAId)` (AV2 § 5.9.2.1).
    pub region: AtlasRegionInfo,
    /// `ats_region_to_segment_mapping(xAId)` (AV2 § 5.9.2.2).
    pub mapping: AtlasRegionToSegmentMapping,
}

/// `ats_region_info(xAId)` (AV2 v1.0.0 § 5.9.2.1).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct AtlasRegionInfo {
    /// `ats_num_region_columns_minus_1[xAId]` (`uvlc()`).
    pub num_region_columns_minus_1: u32,
    /// `ats_num_region_rows_minus_1[xAId]` (`uvlc()`).
    pub num_region_rows_minus_1: u32,
    /// `ats_uniform_spacing_flag[xAId]` (`f(1)`).
    pub uniform_spacing: bool,
    /// `ats_column_width_minus_1[xAId][]` (`uvlc()`), present when not uniform.
    pub column_widths_minus_1: Vec<u32>,
    /// `ats_row_height_minus_1[xAId][]` (`uvlc()`), present when not uniform.
    pub row_heights_minus_1: Vec<u32>,
    /// `ats_region_width_minus_1[xAId]` (`uvlc()`), present when uniform.
    pub region_width_minus_1: Option<u32>,
    /// `ats_region_height_minus_1[xAId]` (`uvlc()`), present when uniform.
    pub region_height_minus_1: Option<u32>,
    /// `NumRegionsInAtlas[xAId]` (derived).
    pub num_regions_in_atlas: u32,
}

/// `ats_region_to_segment_mapping(xAId)` (AV2 v1.0.0 § 5.9.2.2).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct AtlasRegionToSegmentMapping {
    /// `ats_single_region_per_atlas_segment_flag[xAId]` (`f(1)`).
    pub single_region_per_atlas_segment: bool,
    /// `ats_num_atlas_segments_minus_1[xAId]` (coded, or derived when single-region).
    pub num_atlas_segments_minus_1: u32,
    /// One entry per atlas segment, present when not single-region-per-segment.
    pub segments: Vec<AtlasSegmentRegion>,
}

/// One atlas segment's region rectangle in `ats_region_to_segment_mapping()` (AV2 v1.0.0 § 5.9.2.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtlasSegmentRegion {
    /// `ats_top_left_region_column[xAId][i]` (`uvlc()`).
    pub top_left_region_column: u32,
    /// `ats_top_left_region_row[xAId][i]` (`uvlc()`).
    pub top_left_region_row: u32,
    /// `ats_bottom_right_region_column_off[xAId][i]` (`uvlc()`).
    pub bottom_right_region_column_off: u32,
    /// `ats_bottom_right_region_row_off[xAId][i]` (`uvlc()`).
    pub bottom_right_region_row_off: u32,
}

/// `ats_basic_info(xAId)` (AV2 v1.0.0 § 5.9.5).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct AtlasBasicInfo {
    /// `ats_stream_id_present[xAId]` (`f(1)`).
    pub stream_id_present: bool,
    /// `ats_width[xAId]` (`uvlc()`).
    pub width: u32,
    /// `ats_height[xAId]` (`uvlc()`).
    pub height: u32,
    /// `ats_num_atlas_segments_minus_1[xAId]` (`uvlc()`).
    pub num_atlas_segments_minus_1: u32,
    /// One entry per atlas segment.
    pub segments: Vec<AtlasBasicSegment>,
}

/// One segment of `ats_basic_info()` (AV2 v1.0.0 § 5.9.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtlasBasicSegment {
    /// `ats_input_stream_id[xAId][i]` (`f(5)`), present when `ats_stream_id_present`.
    pub input_stream_id: Option<u8>,
    /// `ats_segment_top_left_pos_x[xAId][i]` (`uvlc()`).
    pub top_left_pos_x: u32,
    /// `ats_segment_top_left_pos_y[xAId][i]` (`uvlc()`).
    pub top_left_pos_y: u32,
    /// `ats_segment_width[xAId][i]` (`uvlc()`).
    pub width: u32,
    /// `ats_segment_height[xAId][i]` (`uvlc()`).
    pub height: u32,
}

/// `ats_multistream_info()` / `ats_multistream_with_alpha_info()` (AV2 v1.0.0 § 5.9.3 / § 5.9.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtlasMultistreamInfo {
    /// `ats_msi_width[xlayerId][xAId]` (`uvlc()`).
    pub width: u32,
    /// `ats_msi_height[xlayerId][xAId]` (`uvlc()`).
    pub height: u32,
    /// `ats_msi_num_atlas_segments_minus_1[xlayerId][xAId]` (`uvlc()`).
    pub num_atlas_segments_minus_1: u32,
    /// `ats_msi_alpha_segments_present_flag` (`f(1)`); `Some` only for the alpha variant (AV2 § 5.9.4).
    pub alpha_segments_present: Option<bool>,
    /// `(ats_msi_background_red_value, _green_value, _blue_value)` (`f(8)` each), present when `ats_msi_background_info_present_flag`.
    pub background: Option<(u8, u8, u8)>,
    /// One entry per atlas segment.
    pub segments: Vec<AtlasMultistreamSegment>,
}

/// One segment of `ats_multistream_info()` (AV2 v1.0.0 § 5.9.3 / § 5.9.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtlasMultistreamSegment {
    /// `ats_msi_input_stream_id[xlayerId][xAId][i]` (`f(5)`).
    pub input_stream_id: u8,
    /// `ats_msi_segment_top_left_pos_x[xlayerId][xAId][i]` (`uvlc()`).
    pub top_left_pos_x: u32,
    /// `ats_msi_segment_top_left_pos_y[xlayerId][xAId][i]` (`uvlc()`).
    pub top_left_pos_y: u32,
    /// `ats_msi_segment_width[xlayerId][xAId][i]` (`uvlc()`).
    pub width: u32,
    /// `ats_msi_segment_height[xlayerId][xAId][i]` (`uvlc()`).
    pub height: u32,
    /// `ats_msi_alpha_segment_flag[xlayerId][xAId][i]` (`f(1)`); inferred `false` when not present (AV2 § 6.9.5).
    pub alpha_segment_flag: bool,
}

/// `ats_label_segment_info(xlayerId, xAId, numSegments)` (AV2 v1.0.0 § 5.9.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtlasLabelSegmentInfo {
    /// `ats_signaled_atlas_segment_ids_flag[xlayerId][xAId]` (`f(1)`).
    pub signaled_atlas_segment_ids: bool,
    /// `AtlasSegmentIndexToID[xlayerId][xAId][i]`: the explicit `ats_atlas_segment_id` values when signaled, otherwise the segment indices.
    pub segment_ids: Vec<u8>,
}

/// Parses `atlas_segment_info_obu()` (AV2 v1.0.0 § 5.9).
///
/// # Errors
/// Returns descriptor errors (`uvlc`), [`Error::InvalidAtlasSegment`] for an invalid mode, segment or region count, or duplicate input stream ID. Returns [`Error::UnexpectedEof`] if the payload ends mid-field.
pub fn parse_atlas_segment(reader: &mut BitReader<'_>) -> Result<AtlasSegment> {
    SyntaxReader::with_noop(reader, |sr| parse_atlas_segment_with_reader(sr, None))
}

/// Parses an atlas payload and checks its mode against the OBU extended layer ID.
///
/// # Errors
/// Returns the errors from [`parse_atlas_segment`] or [`Error::InvalidAtlasSegment`] if a multistream mode uses local scope.
pub fn parse_scoped_atlas_segment(
    reader: &mut BitReader<'_>,
    xlayer: ExtendedLayerId,
) -> Result<AtlasSegment> {
    SyntaxReader::with_noop(reader, |sr| {
        parse_atlas_segment_with_reader(sr, Some(xlayer))
    })
}

fn invalid_atlas(
    offset: crate::span::ByteOffset,
    bit_offset: crate::span::BitOffset,
    kind: AtlasSegmentErrorKind,
) -> Error {
    Error::InvalidAtlasSegment {
        offset,
        bit_offset,
        kind,
    }
}

fn read_segment_count_minus_1<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    field: &'static str,
) -> Result<u32> {
    sr.read_checked_uvlc(
        field,
        |v| (v < MAX_NUM_ATLAS_SEGMENTS).then_some(v),
        |o, b| invalid_atlas(o, b, AtlasSegmentErrorKind::SegmentCountOutOfRange),
    )
}

pub(crate) fn parse_atlas_segment_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    xlayer: Option<ExtendedLayerId>,
) -> Result<AtlasSegment> {
    sr.in_struct("atlas_segment_info_obu", Some("5.9"), |sr| {
        let atlas_segment_id = sr.read_bits_u8("ats_atlas_segment_id", 3)?;
        let pos = sr.pos();
        let mode_idc = sr.read_uvlc("ats_atlas_segment_mode_idc")?;
        let mode = match AtlasSegmentMode::from_idc(mode_idc) {
            Some(mode)
                if mode.requires_global_scope() && xlayer.is_some_and(|id| !id.is_global()) =>
            {
                return sr.fail_at(pos, Some("ats_atlas_segment_mode_idc"), |o, b| {
                    invalid_atlas(o, b, AtlasSegmentErrorKind::MultistreamRequiresGlobalXlayer)
                });
            }
            Some(mode) => mode,
            None => {
                return sr.fail_at(pos, Some("ats_atlas_segment_mode_idc"), |o, b| {
                    invalid_atlas(o, b, AtlasSegmentErrorKind::ModeOutOfRange)
                });
            }
        };
        let (mode_info, num_segments) = match mode {
            AtlasSegmentMode::Enhanced => {
                let (info, num) = parse_ats_enhanced_atlas_info(sr)?;
                (AtlasModeInfo::Enhanced(info), num)
            }
            AtlasSegmentMode::Basic => {
                let (info, num) = parse_ats_basic_info(sr)?;
                (AtlasModeInfo::Basic(info), num)
            }
            AtlasSegmentMode::Single => (
                AtlasModeInfo::Single(AtlasSingleInfo {
                    nominal_width_minus_1: sr.read_uvlc("ats_nominal_width_minus_1")?,
                    nominal_height_minus_1: sr.read_uvlc("ats_nominal_height_minus_1")?,
                }),
                1,
            ),
            AtlasSegmentMode::Multistream => {
                let (info, num) = parse_ats_multistream_info(sr, false)?;
                (AtlasModeInfo::Multistream(info), num)
            }
            AtlasSegmentMode::MultistreamAlpha => {
                let (info, num) = parse_ats_multistream_info(sr, true)?;
                (AtlasModeInfo::MultistreamAlpha(info), num)
            }
        };
        if num_segments > MAX_NUM_ATLAS_SEGMENTS {
            let err = invalid_atlas(
                sr.byte_offset(),
                sr.bit_offset(),
                AtlasSegmentErrorKind::SegmentCountOutOfRange,
            );
            return sr.fail_here(None, err);
        }
        let label = parse_ats_label_segment_info(sr, num_segments)?;
        Ok(AtlasSegment {
            atlas_segment_id,
            mode,
            num_segments,
            mode_info,
            label,
        })
    })
}

fn parse_ats_label_segment_info<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    num_segments: u32,
) -> Result<AtlasLabelSegmentInfo> {
    sr.in_struct("ats_label_segment_info", Some("5.9.1"), |sr| {
        let signaled_atlas_segment_ids = sr.read_flag("ats_signaled_atlas_segment_ids")?;
        let segment_ids = sr.read_loop_vec("i", num_segments as usize, |sr, i| {
            sr.read_bits_u8_or(
                signaled_atlas_segment_ids,
                "ats_segment_id",
                8,
                "!ats_signaled_atlas_segment_ids",
                u8::try_from(i).unwrap_or(u8::MAX),
            )
        })?;
        Ok(AtlasLabelSegmentInfo {
            signaled_atlas_segment_ids,
            segment_ids,
        })
    })
}

fn parse_ats_enhanced_atlas_info<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<(AtlasEnhancedInfo, u32)> {
    sr.in_struct("ats_enhanced_atlas_info", Some("5.9.2"), |sr| {
        let region = parse_ats_region_info(sr)?;
        let mapping = parse_ats_region_to_segment_mapping(sr, region.num_regions_in_atlas)?;
        let num_segments = mapping.num_atlas_segments_minus_1.saturating_add(1);
        Ok((AtlasEnhancedInfo { region, mapping }, num_segments))
    })
}

fn parse_ats_region_info<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<AtlasRegionInfo> {
    sr.in_struct("ats_region_info", Some("5.9.2.1"), |sr| {
        let pos = sr.pos();
        let num_region_columns_minus_1 = sr.read_uvlc("ats_num_region_columns_minus_1")?;
        let num_region_rows_minus_1 = sr.read_uvlc("ats_num_region_rows_minus_1")?;
        if num_region_columns_minus_1 >= MAX_ATLAS_COLS || num_region_rows_minus_1 >= MAX_ATLAS_ROWS
        {
            return sr.fail_at(pos, Some("ats_num_region_columns_minus_1"), |o, b| {
                invalid_atlas(o, b, AtlasSegmentErrorKind::RegionDimensionOutOfRange)
            });
        }
        let uniform_spacing = sr.read_flag("ats_uniform_spacing_flag")?;
        let (
            column_widths_minus_1,
            row_heights_minus_1,
            region_width_minus_1,
            region_height_minus_1,
        ) = if uniform_spacing {
            (
                Vec::new(),
                Vec::new(),
                Some(sr.read_uvlc("ats_region_width_minus_1")?),
                Some(sr.read_uvlc("ats_region_height_minus_1")?),
            )
        } else {
            (
                sr.read_loop_vec("col", (num_region_columns_minus_1 + 1) as usize, |sr, _| {
                    sr.read_uvlc("ats_column_width_minus_1")
                })?,
                sr.read_loop_vec("row", (num_region_rows_minus_1 + 1) as usize, |sr, _| {
                    sr.read_uvlc("ats_row_height_minus_1")
                })?,
                None,
                None,
            )
        };
        let num_regions_in_atlas =
            (num_region_columns_minus_1 + 1).saturating_mul(num_region_rows_minus_1 + 1);
        Ok(AtlasRegionInfo {
            num_region_columns_minus_1,
            num_region_rows_minus_1,
            uniform_spacing,
            column_widths_minus_1,
            row_heights_minus_1,
            region_width_minus_1,
            region_height_minus_1,
            num_regions_in_atlas,
        })
    })
}

fn parse_ats_region_to_segment_mapping<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    num_regions_in_atlas: u32,
) -> Result<AtlasRegionToSegmentMapping> {
    sr.in_struct("ats_region_to_segment_mapping", Some("5.9.2.2"), |sr| {
        let single_region_per_atlas_segment =
            sr.read_flag("ats_single_region_per_atlas_segment_flag")?;
        let (num_atlas_segments_minus_1, segments) = if single_region_per_atlas_segment {
            if num_regions_in_atlas > MAX_NUM_ATLAS_SEGMENTS {
                let err = invalid_atlas(
                    sr.byte_offset(),
                    sr.bit_offset(),
                    AtlasSegmentErrorKind::SegmentCountOutOfRange,
                );
                return sr.fail_here(None, err);
            }
            let inferred = num_regions_in_atlas.saturating_sub(1);
            sr.inferred_u64(
                "ats_num_atlas_segments_minus_1",
                "ats_single_region_per_atlas_segment_flag",
                u64::from(inferred),
            );
            (inferred, Vec::new())
        } else {
            let minus_1 = read_segment_count_minus_1(sr, "ats_num_atlas_segments_minus_1")?;
            let segments = sr.read_loop_vec("i", (minus_1 + 1) as usize, |sr, _| {
                Ok(AtlasSegmentRegion {
                    top_left_region_column: sr.read_uvlc("ats_top_left_region_column")?,
                    top_left_region_row: sr.read_uvlc("ats_top_left_region_row")?,
                    bottom_right_region_column_off: sr
                        .read_uvlc("ats_bottom_right_region_column_off")?,
                    bottom_right_region_row_off: sr.read_uvlc("ats_bottom_right_region_row_off")?,
                })
            })?;
            (minus_1, segments)
        };
        Ok(AtlasRegionToSegmentMapping {
            single_region_per_atlas_segment,
            num_atlas_segments_minus_1,
            segments,
        })
    })
}

fn parse_ats_basic_info<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<(AtlasBasicInfo, u32)> {
    sr.in_struct("ats_basic_info", Some("5.9.5"), |sr| {
        let stream_id_present = sr.read_flag("ats_basic_stream_id_present_flag")?;
        let width = sr.read_uvlc("ats_basic_width")?;
        let height = sr.read_uvlc("ats_basic_height")?;
        let num_atlas_segments_minus_1 =
            read_segment_count_minus_1(sr, "ats_num_atlas_segments_minus_1")?;
        let mut seen_stream_ids = 0;
        let segments =
            sr.read_loop_vec("i", (num_atlas_segments_minus_1 + 1) as usize, |sr, _| {
                let input_stream_id = if stream_id_present {
                    Some(read_input_stream_id(
                        sr,
                        "ats_input_stream_id",
                        &mut seen_stream_ids,
                    )?)
                } else {
                    sr.absent("ats_input_stream_id", "!ats_basic_stream_id_present_flag");
                    None
                };
                Ok(AtlasBasicSegment {
                    input_stream_id,
                    top_left_pos_x: sr.read_uvlc("ats_top_left_pos_x")?,
                    top_left_pos_y: sr.read_uvlc("ats_top_left_pos_y")?,
                    width: sr.read_uvlc("ats_width")?,
                    height: sr.read_uvlc("ats_height")?,
                })
            })?;
        Ok((
            AtlasBasicInfo {
                stream_id_present,
                width,
                height,
                num_atlas_segments_minus_1,
                segments,
            },
            num_atlas_segments_minus_1 + 1,
        ))
    })
}

fn parse_ats_multistream_info<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    with_alpha: bool,
) -> Result<(AtlasMultistreamInfo, u32)> {
    let (struct_name, section) = if with_alpha {
        ("ats_multistream_with_alpha_info", "5.9.4")
    } else {
        ("ats_multistream_info", "5.9.3")
    };
    sr.in_struct(struct_name, Some(section), |sr| {
        let width = sr.read_uvlc("ats_msi_width")?;
        let height = sr.read_uvlc("ats_msi_height")?;
        let num_atlas_segments_minus_1 =
            read_segment_count_minus_1(sr, "ats_msi_num_atlas_segments_minus_1")?;
        let alpha_segments_present = sr.read_if(with_alpha, |sr| {
            sr.read_flag("ats_msi_alpha_segments_present_flag")
        })?;
        let background_info_present = sr.read_flag("ats_msi_background_info_present_flag")?;
        let background = sr.read_rgb_u8(
            background_info_present,
            "!ats_msi_background_info_present_flag",
            [
                "ats_msi_background_r",
                "ats_msi_background_g",
                "ats_msi_background_b",
            ],
        )?;
        let mut seen_stream_ids = 0;
        let segments =
            sr.read_loop_vec("i", (num_atlas_segments_minus_1 + 1) as usize, |sr, i| {
                Ok(AtlasMultistreamSegment {
                    input_stream_id: read_input_stream_id(
                        sr,
                        "ats_msi_input_stream_id",
                        &mut seen_stream_ids,
                    )?,
                    top_left_pos_x: sr.read_uvlc("ats_msi_top_left_pos_x")?,
                    top_left_pos_y: sr.read_uvlc("ats_msi_top_left_pos_y")?,
                    width: sr.read_uvlc("ats_msi_segment_width")?,
                    height: sr.read_uvlc("ats_msi_segment_height")?,
                    alpha_segment_flag: if alpha_segments_present == Some(true)
                        && i != num_atlas_segments_minus_1 as usize
                    {
                        sr.read_flag("ats_msi_alpha_segment_flag")?
                    } else {
                        if with_alpha {
                            sr.inferred_bool(
                                "ats_msi_alpha_segment_flag",
                                "!ats_msi_alpha_segments_present_flag || last_segment",
                                false,
                            );
                        }
                        false
                    },
                })
            })?;
        Ok((
            AtlasMultistreamInfo {
                width,
                height,
                num_atlas_segments_minus_1,
                alpha_segments_present,
                background,
                segments,
            },
            num_atlas_segments_minus_1 + 1,
        ))
    })
}

fn read_input_stream_id<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    field: &'static str,
    seen: &mut u32,
) -> Result<u8> {
    let pos = sr.pos();
    let id = sr.read_bits_u8(field, 5)?;
    if !insert_atlas_input_stream_id(seen, id) {
        return sr.fail_at(pos, Some(field), |o, b| {
            invalid_atlas(o, b, AtlasSegmentErrorKind::DuplicateInputStreamId)
        });
    }
    Ok(id)
}

pub(crate) fn insert_atlas_input_stream_id(seen: &mut u32, id: u8) -> bool {
    let bit = 1 << id;
    let new = *seen & bit == 0;
    *seen |= bit;
    new
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::obu::{
        dispatch_obu_payload, dispatch_obu_payload_observed, read_obu_header_from_slice,
    };
    use crate::span::ByteOffset;
    use crate::syntax::SyntaxRecorder;
    use crate::test_bits::{Bits, bits_bytes, parse_bits, reader_at_zero, tbits};

    fn parse_ats(f: impl FnOnce(&mut Bits)) -> Result<AtlasSegment> {
        parse_bits(f, parse_atlas_segment)
    }

    #[test]
    fn rejects_segment_count_out_of_range() {
        assert!(matches!(
            parse_ats(|b| {
                tbits! { b; f(0, 3), uvlc(1), bit(0), uvlc(10), uvlc(10), uvlc(MAX_NUM_ATLAS_SEGMENTS) }
            }),
            Err(Error::InvalidAtlasSegment {
                kind: AtlasSegmentErrorKind::SegmentCountOutOfRange,
                ..
            })
        ));
    }

    #[test]
    fn rejects_region_dimension_out_of_range() {
        assert!(matches!(
            parse_ats(|b| {
                tbits! { b; f(0, 3), uvlc(0), uvlc(MAX_ATLAS_COLS), uvlc(0) }
            }),
            Err(Error::InvalidAtlasSegment {
                kind: AtlasSegmentErrorKind::RegionDimensionOutOfRange,
                ..
            })
        ));
    }

    #[test]
    fn atlas_modes_scope_and_truncation_cases() {
        for (bytes, xlayer) in [([0xc4, 0x1f], 31), ([0xc4, 0x03], 3)] {
            let header = read_obu_header_from_slice(&bytes, ByteOffset::new(0)).unwrap();
            assert_eq!(
                (
                    header.obu_type,
                    header.extended_layer_id.get(),
                    header.embedded_layer_id.get(),
                    header.temporal_layer_id.get()
                ),
                (crate::types::ObuType::AtlasSegment, xlayer, 0, 0)
            );
            for mode in [3, 4] {
                let err = dispatch_obu_payload(
                    header,
                    &bits_bytes(|b| {
                        tbits! { b; f(0, 3), uvlc(mode) }
                    }),
                    ByteOffset::new(2),
                )
                .unwrap_err();
                if xlayer == 31 {
                    assert!(matches!(err, Error::UnexpectedEof { .. }));
                } else {
                    assert!(matches!(
                        err,
                        Error::InvalidAtlasSegment {
                            kind: AtlasSegmentErrorKind::MultistreamRequiresGlobalXlayer,
                            ..
                        }
                    ));
                }
            }
        }

        let r = parse_ats(|b| {
            tbits! { b; f(3, 3), uvlc(2), uvlc(1919), uvlc(1079), bit(0) }
        })
        .unwrap();
        let AtlasModeInfo::Single(s) = r.mode_info else {
            panic!("single")
        };
        assert_eq!(
            (
                r.atlas_segment_id,
                r.mode,
                r.num_segments,
                s.nominal_width_minus_1,
                s.nominal_height_minus_1,
                r.label.signaled_atlas_segment_ids
            ),
            (3, AtlasSegmentMode::Single, 1, 1919, 1079, false)
        );
        assert_eq!(r.label.segment_ids, vec![0]);

        let r = parse_ats(|b| {
            tbits! { b; f(0, 3), uvlc(1), bit(1), uvlc(640), uvlc(480), uvlc(1) }
            for id in [5, 9] {
                tbits! { b; f(id, 5), uvlc(0), uvlc(0), uvlc(100), uvlc(100) }
            }
            tbits! { b; bit(1), f(10, 8), f(20, 8) }
        })
        .unwrap();
        let AtlasModeInfo::Basic(basic) = &r.mode_info else {
            panic!("basic")
        };
        assert_eq!(
            (
                r.mode,
                r.num_segments,
                basic.stream_id_present,
                basic.segments.len(),
                basic.segments[0].input_stream_id,
                r.label.signaled_atlas_segment_ids
            ),
            (AtlasSegmentMode::Basic, 2, true, 2, Some(5), true)
        );
        assert_eq!(r.label.segment_ids, vec![10, 20]);

        let r = parse_ats(|b| {
            tbits! { b; f(1, 3), uvlc(0), uvlc(0), uvlc(0), bit(1), uvlc(63), uvlc(63), raw("10") }
        })
        .unwrap();
        let AtlasModeInfo::Enhanced(e) = &r.mode_info else {
            panic!("enhanced")
        };
        assert_eq!(
            (
                r.mode,
                r.num_segments,
                e.region.num_regions_in_atlas,
                e.region.uniform_spacing,
                e.mapping.single_region_per_atlas_segment,
                e.mapping.num_atlas_segments_minus_1
            ),
            (AtlasSegmentMode::Enhanced, 1, 1, true, true, 0)
        );

        let r = parse_ats(|b| { tbits! { b; f(2, 3), uvlc(3), uvlc(3840), uvlc(2160), uvlc(0), bit(0), f(1, 5), uvlc(0), uvlc(0), uvlc(1920), uvlc(1080), bit(0) } }).unwrap();
        let AtlasModeInfo::Multistream(m) = &r.mode_info else {
            panic!("msi")
        };
        assert_eq!(
            (
                r.mode,
                r.num_segments,
                m.width,
                m.alpha_segments_present,
                m.segments.len(),
                m.segments[0].input_stream_id,
                m.segments[0].alpha_segment_flag
            ),
            (AtlasSegmentMode::Multistream, 1, 3840, None, 1, 1, false)
        );

        let msi_alpha = bits_bytes(|b| {
            tbits! { b; f(0, 3), uvlc(4), uvlc(100), uvlc(100), uvlc(1), raw("11"), f(255, 8), f(0, 8), f(0, 8), f(0, 5), uvlc(0), uvlc(0), uvlc(50), uvlc(50), bit(1), f(1, 5), uvlc(50), uvlc(0), uvlc(50), uvlc(50), bit(0) }
        });
        assert!(matches!(
            parse_atlas_segment(&mut reader_at_zero(&msi_alpha[..msi_alpha.len() - 2])),
            Err(Error::UnexpectedEof { .. })
        ));
        let r = parse_atlas_segment(&mut reader_at_zero(&msi_alpha)).unwrap();
        let AtlasModeInfo::MultistreamAlpha(ma) = &r.mode_info else {
            panic!("msi_alpha")
        };
        assert_eq!(
            (
                r.mode,
                r.num_segments,
                ma.alpha_segments_present,
                ma.background,
                ma.segments[0].alpha_segment_flag,
                ma.segments[1].alpha_segment_flag
            ),
            (
                AtlasSegmentMode::MultistreamAlpha,
                2,
                Some(true),
                Some((255, 0, 0)),
                true,
                false
            )
        );
        assert_eq!(r.label.segment_ids, vec![0, 1]);

        assert!(matches!(
            parse_ats(|b| {
                tbits! { b; f(0, 3), uvlc(5) }
            }),
            Err(Error::InvalidAtlasSegment {
                kind: AtlasSegmentErrorKind::ModeOutOfRange,
                ..
            })
        ));
        assert!(matches!(
            parse_ats(|b| {
                tbits! { b; f(0, 3), uvlc(2) }
            }),
            Err(Error::UnexpectedEof { .. })
        ));
        assert!(matches!(
            parse_atlas_segment(&mut reader_at_zero(&[])),
            Err(Error::UnexpectedEof { .. })
        ));

        let header = read_obu_header_from_slice(&[0xc4, 0x1f], ByteOffset::new(97)).unwrap();
        let payload_start = ByteOffset::new(99);
        for (bytes, field) in [
            (&[0x05, 0x00][..], "ats_msi_width"),
            (&[0x05, 0x40], "ats_msi_height"),
            (&[0x1f, 0xbc], "ats_bottom_right_region_row_off"),
            (&[0x05, 0x49, 0x40, 0xd2], "ats_msi_alpha_segment_flag"),
        ] {
            let mut rec = SyntaxRecorder::with_default_limits();
            let err =
                dispatch_obu_payload_observed(header, bytes, payload_start, &mut rec).unwrap_err();
            assert!(
                matches!(err, Error::UnexpectedEof { offset, needed: 1 } if offset == payload_start.saturating_add(bytes.len() as u64))
            );
            assert_eq!(rec.finish().error.unwrap().field.as_deref(), Some(field));
        }
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use crate::test_bits::reader_at_zero;
    use proptest::prelude::*;
    proptest! {
        #[test]
        fn atlas_segment_parser_never_panics(data in proptest::collection::vec(any::<u8>(), 0..256)) {
            let _ = parse_atlas_segment(&mut reader_at_zero(&data));
        }
    }
}
