// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Read-only access to the atlas snapshot of a decoded picture.

use core::ffi::c_int;
use core::ptr;

use splot_core::headers::atlas_segment::{AtlasModeInfo, AtlasSegment, AtlasSegmentMode};
use splot_core::span::ByteOffset;
use splot_decode::{AtlasAssociation, AtlasLayout, ExternalAtlases};

use crate::{
    SPLOT_EDECODE, SPLOT_EINVAL, SplotDecoder, SplotPicture, SplotSettings, borrowed_slice,
    open_decoder, ranges_overlap, slice_overlaps, write_picture_view,
};

/// One caller-supplied Annex B atlas OBU, including its length prefix.
#[repr(C)]
pub struct SplotAtlasInput {
    /// Bytes of exactly one framed atlas OBU.
    pub data: *const u8,
    /// Length of `data` in bytes.
    pub size: usize,
    /// Offset of the length prefix in the caller's source.
    pub source_offset: u64,
}

/// Open a decoder with external atlas metadata for random access. The
/// decoder owns the parsed layouts. It retains no caller pointers.
/// The final input for each scope and atlas ID takes precedence.
/// A flush restores these layouts.
///
/// `*out` is an owning output slot and must be initialized to `NULL`. If `out`
/// is null, unaligned, overlaps `settings` or `inputs`, or already holds a
/// non-null handle, this returns `SPLOT_EINVAL` and leaves `*out` unchanged.
///
/// Returns `SPLOT_EINVAL` for invalid pointers, an occupied `*out`, array
/// lengths or settings. Returns `SPLOT_EDECODE` for invalid atlas data or a
/// decoder initialization failure. On error with a valid null-initialized
/// `*out`, `*out` remains `NULL`, so no `SplotDecoder` is produced and only
/// `splot_strerror` status text is available.
///
/// # Safety
/// Supply writable, aligned storage initialized to `NULL` (or an existing
/// handle, which is rejected unchanged) in `out`. Supply initialized, readable
/// settings. Each nonempty input array must occupy one live allocation.
/// Supply `count` aligned, initialized descriptors and `size` readable bytes
/// for each descriptor. Keep all input storage immutable during the call.
/// Output storage must not overlap any input. A zero count accepts null `inputs`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn splot_open_with_atlases(
    out: *mut *mut SplotDecoder,
    settings: *const SplotSettings,
    inputs: *const SplotAtlasInput,
    count: usize,
) -> c_int {
    if out.is_null()
        || !out.is_aligned()
        || !(unsafe { *out }).is_null()
        || settings.is_null()
        || !settings.is_aligned()
        || ranges_overlap(out, settings)
    {
        return SPLOT_EINVAL;
    }
    if slice_overlaps(out, inputs, count) {
        return SPLOT_EINVAL;
    }
    // SAFETY: The caller supplies an immutable descriptor array for this call.
    let Some(inputs) = (unsafe { borrowed_slice(inputs, count) }) else {
        return SPLOT_EINVAL;
    };
    let mut atlases = ExternalAtlases::default();
    for input in inputs {
        if slice_overlaps(out, input.data, input.size) {
            return SPLOT_EINVAL;
        }
        // SAFETY: The caller keeps each descriptor's byte array readable for this call.
        let Some(data) = (unsafe { borrowed_slice(input.data, input.size) }) else {
            return SPLOT_EINVAL;
        };
        if atlases
            .insert(data, ByteOffset::new(input.source_offset))
            .is_err()
        {
            return SPLOT_EDECODE;
        }
    }
    let out = unsafe { &mut *out };
    let settings = unsafe { &*settings };
    open_decoder(out, settings, atlases)
}

/// Atlas segment mode (`ats_atlas_segment_mode_idc`, AV2 Table 6.11).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SplotAtlasMode {
    /// `ENHANCED_ATLAS` (0): region grid plus region-to-segment mapping.
    #[default]
    Enhanced = 0,
    /// `BASIC_ATLAS` (1): explicit per-segment rectangles.
    Basic = 1,
    /// `SINGLE_ATLAS` (2): one segment with nominal dimensions.
    Single = 2,
    /// `MULTISTREAM_ATLAS` (3): per-segment input-stream composition.
    Multistream = 3,
    /// `MULTISTREAM_ALPHA_ATLAS` (4): multistream plus per-segment alpha flags.
    MultistreamAlpha = 4,
}

impl From<AtlasSegmentMode> for SplotAtlasMode {
    fn from(mode: AtlasSegmentMode) -> Self {
        match mode {
            AtlasSegmentMode::Enhanced => Self::Enhanced,
            AtlasSegmentMode::Basic => Self::Basic,
            AtlasSegmentMode::Single => Self::Single,
            AtlasSegmentMode::Multistream => Self::Multistream,
            AtlasSegmentMode::MultistreamAlpha => Self::MultistreamAlpha,
        }
    }
}

/// An optional eight-bit atlas field. Read `value` only when `present` is true.
///
/// Every value `0..=255` is valid when `present` is true (`255` is a valid
/// segment ID or index in a 256-segment layout, not an absence sentinel).
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, Eq, PartialEq)]
pub struct SplotAtlasByte {
    /// True when the association or layout specifies this field.
    pub present: bool,
    /// The field value (`0..=255` when `present` is true).
    pub value: u8,
}

impl From<Option<u8>> for SplotAtlasByte {
    fn from(value: Option<u8>) -> Self {
        Self {
            present: value.is_some(),
            value: value.unwrap_or(0),
        }
    }
}

/// Enhanced-mode (`SPLOT_ATLAS_MODE_ENHANCED`) region grid metadata.
///
/// Meaningful only when `SplotAtlasInfo.has_layout` is true and
/// `SplotAtlasLayoutInfo.mode == SPLOT_ATLAS_MODE_ENHANCED`; zeroed otherwise.
/// Array pointers borrow the picture until `splot_picture_unref`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SplotAtlasEnhancedInfo {
    /// Number of region columns in the grid.
    pub region_columns: u32,
    /// Number of region rows in the grid.
    pub region_rows: u32,
    /// True when all regions share the same width and height.
    pub uniform_spacing: bool,
    /// True when each segment maps implicitly to one region in raster order.
    pub single_region_per_segment: bool,
    /// Region widths minus one. Uniform spacing has one entry; otherwise
    /// `region_columns` entries. Null when not in enhanced mode.
    pub column_widths_minus_1: *const u32,
    /// Region heights minus one. Uniform spacing has one entry; otherwise
    /// `region_rows` entries. Null when not in enhanced mode.
    pub row_heights_minus_1: *const u32,
}

impl Default for SplotAtlasEnhancedInfo {
    fn default() -> Self {
        Self {
            region_columns: 0,
            region_rows: 0,
            uniform_spacing: false,
            single_region_per_segment: false,
            column_widths_minus_1: ptr::null(),
            row_heights_minus_1: ptr::null(),
        }
    }
}

/// Layout metadata for an atlas association.
///
/// Meaningful only when `SplotAtlasInfo.has_layout` is true; zeroed otherwise.
/// Array pointers borrow the picture's immutable metadata until
/// `splot_picture_unref`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SplotAtlasLayoutInfo {
    /// True when the layout comes from caller-supplied external metadata.
    pub external: bool,
    /// Source byte offset of the atlas OBU.
    pub atlas_offset: u64,
    /// Atlas segment mode from AV2 Table 6.11.
    pub mode: SplotAtlasMode,
    /// True when the atlas signals explicit segment IDs; false when IDs are
    /// inferred as `0..segment_count`.
    pub explicit_segment_ids: bool,
    /// Segment IDs in atlas index order (`segment_count` entries, up to 256).
    pub segment_ids: *const u8,
    /// Number of segments in the layout (`1..=256` when `has_layout` is true).
    pub segment_count: usize,
    /// Canvas width for `Basic`, `Multistream`, and `MultistreamAlpha`;
    /// nominal width for `Single`; zero for `Enhanced`.
    pub width: u64,
    /// Canvas height for `Basic`, `Multistream`, and `MultistreamAlpha`;
    /// nominal height for `Single`; zero for `Enhanced`.
    pub height: u64,
    /// True when the layout specifies a background color.
    pub has_background: bool,
    /// Background red, green, and blue values, in order.
    pub background_rgb: [u8; 3],
    /// True when `SPLOT_ATLAS_MODE_MULTISTREAM_ALPHA` signals alpha segments.
    pub alpha_segments_present: bool,
    /// Region grid metadata when `mode == SPLOT_ATLAS_MODE_ENHANCED`;
    /// zeroed for all other modes.
    pub enhanced: SplotAtlasEnhancedInfo,
}

impl Default for SplotAtlasLayoutInfo {
    fn default() -> Self {
        Self {
            external: false,
            atlas_offset: 0,
            mode: SplotAtlasMode::Enhanced,
            explicit_segment_ids: false,
            segment_ids: ptr::null(),
            segment_count: 0,
            width: 0,
            height: 0,
            has_background: false,
            background_rgb: [0; 3],
            alpha_segments_present: false,
            enhanced: SplotAtlasEnhancedInfo::default(),
        }
    }
}

/// One atlas association for a decoded picture.
///
/// Returned by `splot_picture_atlas_info`. Top-level association fields are
/// populated on `SPLOT_OK`. Read `layout` only when `has_layout` is true (an
/// association referencing an omitted optional global layout is valid and sets
/// `has_layout = false` with `layout` zeroed). Borrowed array pointers inside
/// `layout` remain valid until `splot_picture_unref`.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, Eq, PartialEq)]
pub struct SplotAtlasInfo {
    /// The extended layer ID of the atlas. The global scope has ID 31.
    pub scope_xlayer_id: u8,
    /// The referenced atlas ID.
    pub atlas_id: u8,
    /// True when an LCR supplies this association.
    pub has_lcr_offset: bool,
    /// Source byte offset of the LCR when `has_lcr_offset` is true.
    pub lcr_offset: u64,
    /// The segment ID associated with this picture.
    pub segment_id: SplotAtlasByte,
    /// The resolved segment index (`0..=255`) when a layout is available and
    /// matches `segment_id`.
    pub segment_index: SplotAtlasByte,
    /// The LCR priority order for this association.
    pub priority_order: SplotAtlasByte,
    /// The LCR rendering method for this association.
    pub rendering_method: SplotAtlasByte,
    /// True when `layout` is populated; false when the bitstream omits an
    /// optional global layout.
    pub has_layout: bool,
    /// Layout metadata when `has_layout` is true; zeroed otherwise.
    pub layout: SplotAtlasLayoutInfo,
}

/// Mode-dependent geometry and source of one indexed segment.
///
/// Returned by `splot_picture_atlas_segment`. Populated fields depend on
/// `SplotAtlasLayoutInfo.mode`:
/// - `SPLOT_ATLAS_MODE_BASIC`, `SPLOT_ATLAS_MODE_MULTISTREAM`, and
///   `SPLOT_ATLAS_MODE_MULTISTREAM_ALPHA`: pixel rectangle (`x`, `y`, `width`,
///   `height`), `input_stream_id`, and `alpha` (for `MultistreamAlpha`).
/// - `SPLOT_ATLAS_MODE_ENHANCED` with `!enhanced.single_region_per_segment`:
///   explicit region coordinates (`top_left_region_column`,
///   `top_left_region_row`, `bottom_right_region_column_off`,
///   `bottom_right_region_row_off`).
/// - `SPLOT_ATLAS_MODE_SINGLE` and implicit `SPLOT_ATLAS_MODE_ENHANCED`
///   (`enhanced.single_region_per_segment == true`): validly return `SPLOT_OK`
///   with all geometry fields zeroed.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, Eq, PartialEq)]
pub struct SplotAtlasSegment {
    /// The extended layer ID of the input stream, when signaled.
    pub input_stream_id: SplotAtlasByte,
    /// Horizontal position in the canvas for `Basic`, `Multistream`, and `MultistreamAlpha`.
    pub x: u32,
    /// Vertical position in the canvas for `Basic`, `Multistream`, and `MultistreamAlpha`.
    pub y: u32,
    /// Segment width for `Basic`, `Multistream`, and `MultistreamAlpha`.
    pub width: u32,
    /// Segment height for `Basic`, `Multistream`, and `MultistreamAlpha`.
    pub height: u32,
    /// True for an alpha segment in `MultistreamAlpha`.
    pub alpha: bool,
    /// First region column for an explicit `Enhanced` region mapping.
    pub top_left_region_column: u32,
    /// First region row for an explicit `Enhanced` region mapping.
    pub top_left_region_row: u32,
    /// Last region column relative to `top_left_region_column` (`Enhanced`).
    pub bottom_right_region_column_off: u32,
    /// Last region row relative to `top_left_region_row` (`Enhanced`).
    pub bottom_right_region_row_off: u32,
}

/// Read association `index` from a live picture's immutable atlas snapshot.
///
/// `*out` is a plain borrowed view output (no ownership transfer and no release
/// required); writable, aligned, uninitialized storage is permitted. Success
/// writes the full view. Array pointers in `out->layout` borrow `picture`'s
/// immutable metadata and remain valid until the caller releases that picture
/// reference with `splot_picture_unref` (including after in-band layout
/// replacement, `splot_flush`, and `splot_close`).
///
/// Returns `SPLOT_EINVAL` for a null, unaligned, or overlapping `out` (leaving
/// overlapping storage untouched), or for a null, unaligned, or empty `picture`
/// or an `index` outside the picture's associations (zeroing a valid
/// non-overlapping `*out`).
///
/// # Safety
/// `picture` is null or points to a live or empty `SplotPicture` that stays
/// alive and is not concurrently released during this call. `out` is null or
/// points to writable, aligned storage for one `SplotAtlasInfo` that does not
/// overlap `picture`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn splot_picture_atlas_info(
    picture: *const SplotPicture,
    index: usize,
    out: *mut SplotAtlasInfo,
) -> c_int {
    unsafe {
        write_picture_view(picture, out, SplotAtlasInfo::default(), |picture| {
            picture
                .atlas_associations()
                .get(index)
                .map(SplotAtlasInfo::from)
        })
    }
}

impl From<&AtlasLayout> for SplotAtlasLayoutInfo {
    fn from(layout: &AtlasLayout) -> Self {
        let atlas = &layout.atlas;
        let mut out = Self {
            external: layout.external,
            atlas_offset: layout.offset.get(),
            mode: atlas.mode.into(),
            explicit_segment_ids: atlas.label.signaled_atlas_segment_ids,
            segment_ids: atlas.label.segment_ids.as_ptr(),
            segment_count: atlas.label.segment_ids.len(),
            ..Self::default()
        };
        match &atlas.mode_info {
            AtlasModeInfo::Single(single) => {
                out.width = u64::from(single.nominal_width_minus_1) + 1;
                out.height = u64::from(single.nominal_height_minus_1) + 1;
            }
            AtlasModeInfo::Basic(basic) => {
                out.width = u64::from(basic.width);
                out.height = u64::from(basic.height);
            }
            AtlasModeInfo::Multistream(multi) | AtlasModeInfo::MultistreamAlpha(multi) => {
                out.width = u64::from(multi.width);
                out.height = u64::from(multi.height);
                out.alpha_segments_present = multi.alpha_segments_present == Some(true);
                if let Some((r, g, b)) = multi.background {
                    out.has_background = true;
                    out.background_rgb = [r, g, b];
                }
            }
            AtlasModeInfo::Enhanced(enhanced) => {
                let region = &enhanced.region;
                out.enhanced = SplotAtlasEnhancedInfo {
                    region_columns: region.num_region_columns_minus_1 + 1,
                    region_rows: region.num_region_rows_minus_1 + 1,
                    uniform_spacing: region.uniform_spacing,
                    single_region_per_segment: enhanced.mapping.single_region_per_atlas_segment,
                    column_widths_minus_1: region
                        .region_width_minus_1
                        .as_ref()
                        .map_or_else(|| region.column_widths_minus_1.as_ptr(), ptr::from_ref),
                    row_heights_minus_1: region
                        .region_height_minus_1
                        .as_ref()
                        .map_or_else(|| region.row_heights_minus_1.as_ptr(), ptr::from_ref),
                };
            }
            _ => {}
        }
        out
    }
}

impl From<&AtlasAssociation> for SplotAtlasInfo {
    fn from(association: &AtlasAssociation) -> Self {
        Self {
            scope_xlayer_id: association.scope.get(),
            atlas_id: association.atlas_id,
            has_lcr_offset: association.lcr_offset.is_some(),
            lcr_offset: association.lcr_offset.map_or(0, ByteOffset::get),
            segment_id: association.segment_id.into(),
            segment_index: association
                .segment_index()
                .and_then(|index| u8::try_from(index).ok())
                .into(),
            priority_order: association.priority_order.into(),
            rendering_method: association.rendering_method.into(),
            has_layout: association.layout.is_some(),
            layout: association
                .layout
                .as_deref()
                .map_or_else(SplotAtlasLayoutInfo::default, SplotAtlasLayoutInfo::from),
        }
    }
}

/// Read one segment of association `index` from a live picture's immutable
/// atlas snapshot.
///
/// `*out` is a plain borrowed view output (no ownership transfer and no release
/// required); writable, aligned, uninitialized storage is permitted. Success
/// writes the full view. For `SPLOT_ATLAS_MODE_SINGLE` and implicit
/// `SPLOT_ATLAS_MODE_ENHANCED` (`enhanced.single_region_per_segment == true`),
/// this succeeds with `SPLOT_OK` and zeroed geometry fields.
///
/// Returns `SPLOT_EINVAL` for a null, unaligned, or overlapping `out` (leaving
/// overlapping storage untouched), or for a null, unaligned, or empty `picture`,
/// an unavailable layout, or an index outside either array (zeroing a valid
/// non-overlapping `*out`).
///
/// # Safety
/// `picture` is null or points to a live or empty `SplotPicture` that stays
/// alive and is not concurrently released during this call. `out` is null or
/// points to writable, aligned storage for one `SplotAtlasSegment` that does
/// not overlap `picture`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn splot_picture_atlas_segment(
    picture: *const SplotPicture,
    index: usize,
    segment_index: usize,
    out: *mut SplotAtlasSegment,
) -> c_int {
    unsafe {
        write_picture_view(picture, out, SplotAtlasSegment::default(), |picture| {
            let layout = picture.atlas_associations().get(index)?.layout.as_deref()?;
            segment_geometry(&layout.atlas, segment_index)
        })
    }
}

fn segment_geometry(atlas: &AtlasSegment, index: usize) -> Option<SplotAtlasSegment> {
    atlas.label.segment_ids.get(index)?;
    let mut out = SplotAtlasSegment::default();
    match &atlas.mode_info {
        AtlasModeInfo::Basic(basic) => {
            let segment = basic.segments.get(index)?;
            out.input_stream_id = segment.input_stream_id.into();
            out.x = segment.top_left_pos_x;
            out.y = segment.top_left_pos_y;
            out.width = segment.width;
            out.height = segment.height;
        }
        AtlasModeInfo::Multistream(multi) | AtlasModeInfo::MultistreamAlpha(multi) => {
            let segment = multi.segments.get(index)?;
            out.input_stream_id = Some(segment.input_stream_id).into();
            out.x = segment.top_left_pos_x;
            out.y = segment.top_left_pos_y;
            out.width = segment.width;
            out.height = segment.height;
            out.alpha = segment.alpha_segment_flag;
        }
        AtlasModeInfo::Enhanced(enhanced) if !enhanced.mapping.single_region_per_atlas_segment => {
            let region = enhanced.mapping.segments.get(index)?;
            out.top_left_region_column = region.top_left_region_column;
            out.top_left_region_row = region.top_left_region_row;
            out.bottom_right_region_column_off = region.bottom_right_region_column_off;
            out.bottom_right_region_row_off = region.bottom_right_region_row_off;
        }
        AtlasModeInfo::Single(_) | AtlasModeInfo::Enhanced(_) => {}
        _ => return None,
    }
    Some(out)
}
