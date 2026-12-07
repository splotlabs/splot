// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Frame-header loop-filter parameters: `deblocking_filter_params()` (§ 5.18.5.2),
//! `gdf_params()` (§ 5.18.7.9), and `cdef_params()` (§ 5.18.7.10).

use crate::bitio::BitReader;
use crate::error::{Error, Result};
use crate::headers::sequence::{
    CdefOnSkipTxfm, SequenceFilterConfig, SequenceHeader, SuperblockSize,
};
use crate::hls::MultiFrameHeaderRecord;
use crate::syntax::{NoopObserver, SyntaxObserver, SyntaxReader};

const GDF_MIN_SIZE: u32 = 128;
const MI_SIZE: u32 = 4;

/// Maximum number of CDEF strength sets in one frame (AV2 v1.0.0 § 5.18.7.10).
pub const MAX_CDEF_STRENGTH_SETS: usize = 8;

const fn block_width(sb_size: SuperblockSize) -> u32 {
    match sb_size {
        SuperblockSize::Block64x64 => 64,
        SuperblockSize::Block128x128 => 128,
        SuperblockSize::Block256x256 => 256,
    }
}

/// Parsed `deblocking_filter_params()` (AV2 v1.0.0 § 5.18.5.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct DeblockingFilterParams {
    /// `allow_df_sub_pu`: enables prediction-subunit edges in the deblocking process
    /// (§ 5.18.5.2 / § 7.17.2). Inferred `false` when the syntax gate is closed.
    pub allow_df_sub_pu: bool,
    /// `apply_deblocking_filter[0..4]`: luma vertical/horizontal and chroma
    /// vertical/horizontal enable flags (§ 5.18.5.2).
    pub apply_deblocking_filter: [bool; 4],
    /// `df_delta_q_present[0..4]`: whether each `df_delta_q[i]` was signalled.
    pub df_delta_q_present: [bool; 4],
    /// `DfDeltaQ[0..4]`: the derived deblocking delta-Q offsets (§ 5.18.5.2). When `apply_deblocking_filter[i]` is `0` the offset is `0`; when present it is `df_delta_q[i] - (1 << (dfParBits - 1))`; when absent it is `DfDeltaQ[0]` for `i == 1`, else `0`.
    pub df_delta_q: [i32; 4],
}

impl DeblockingFilterParams {
    /// Creates parsed deblocking-filter parameters from already-derived fields.
    pub const fn new(
        apply_deblocking_filter: [bool; 4],
        df_delta_q_present: [bool; 4],
        df_delta_q: [i32; 4],
    ) -> Self {
        Self {
            allow_df_sub_pu: false,
            apply_deblocking_filter,
            df_delta_q_present,
            df_delta_q,
        }
    }
}

/// Parsed `gdf_params()` (AV2 v1.0.0 § 5.18.7.9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct GdfParams {
    /// `gdf_frame_enable`: `0` when `CodedLossless || !enable_gdf`, inferred `1` for a
    /// single picture, else read (§ 5.18.7.9).
    pub gdf_frame_enable: bool,
    /// `gdf_per_block`: read only when the frame exceeds `gdfBlkSize` or loop-filtering across tiles is disabled in a multi-tile frame, else inferred `0` (§ 5.18.7.9). `None` when GDF is not frame-enabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gdf_per_block: Option<bool>,
    /// `gdf_pic_qc_idx` (`f(2)`), present only when GDF is frame-enabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gdf_pic_qc_idx: Option<u8>,
    /// `gdf_pic_scale_idx` (`f(2)`), present only when GDF is frame-enabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gdf_pic_scale_idx: Option<u8>,
}

/// One `(i)` strength set parsed in `cdef_params()` (AV2 v1.0.0 § 5.18.7.10).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct CdefStrengthSet {
    /// Primary luma strength derived from the packed AVM CDEF strength value.
    pub y_pri_strength: u8,
    /// Secondary luma strength derived from the packed AVM CDEF strength value, with the
    /// `3 -> 4` remap applied.
    pub y_sec_strength: u8,
    /// Primary chroma strength derived from the packed AVM CDEF strength value.
    pub uv_pri_strength: u8,
    /// Secondary chroma strength derived from the packed AVM CDEF strength value, with the
    /// `3 -> 4` remap applied.
    pub uv_sec_strength: u8,
}

/// Fixed storage for the active CDEF strength-set prefix (AV2 v1.0.0 § 5.18.7.10).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct CdefStrengthSets {
    values: [CdefStrengthSet; MAX_CDEF_STRENGTH_SETS],
    len: u8,
}

impl CdefStrengthSets {
    /// Creates empty CDEF strength-set storage for a disabled frame.
    pub const fn empty() -> Self {
        Self {
            values: [CdefStrengthSet {
                y_pri_strength: 0,
                y_sec_strength: 0,
                uv_pri_strength: 0,
                uv_sec_strength: 0,
            }; MAX_CDEF_STRENGTH_SETS],
            len: 0,
        }
    }

    /// Copies a validated active prefix into fixed CDEF strength-set storage.
    pub fn from_slice(values: &[CdefStrengthSet]) -> Option<Self> {
        if values.len() > MAX_CDEF_STRENGTH_SETS {
            return None;
        }
        let mut storage = Self::empty();
        storage.values[..values.len()].copy_from_slice(values);
        storage.len = values.len() as u8;
        Some(storage)
    }

    /// Returns the validated active prefix.
    pub fn as_slice(&self) -> &[CdefStrengthSet] {
        &self.values[..usize::from(self.len)]
    }

    /// Returns the active strength-set count.
    pub const fn len(&self) -> usize {
        self.len as usize
    }

    /// Returns whether the active prefix is empty.
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Iterates over the active strength-set prefix.
    pub fn iter(&self) -> core::slice::Iter<'_, CdefStrengthSet> {
        self.as_slice().iter()
    }
}

impl core::fmt::Debug for CdefStrengthSets {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.debug_list().entries(self.as_slice()).finish()
    }
}

impl Default for CdefStrengthSets {
    fn default() -> Self {
        Self::empty()
    }
}

impl<'a> IntoIterator for &'a CdefStrengthSets {
    type Item = &'a CdefStrengthSet;
    type IntoIter = core::slice::Iter<'a, CdefStrengthSet>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl serde::Serialize for CdefStrengthSets {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> core::result::Result<S::Ok, S::Error> {
        serializer.collect_seq(self.as_slice())
    }
}

/// Parsed `cdef_params()` (AV2 v1.0.0 § 5.18.7.10).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct CdefParams {
    /// `cdef_frame_enable`: `0` when `CodedLossless || !enable_cdef`, inferred `1` for
    /// a single picture, else read (§ 5.18.7.10).
    pub cdef_frame_enable: bool,
    /// `CdefDamping = cdef_damping_minus_3 + 3`, present only when CDEF is
    /// frame-enabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cdef_damping: Option<u8>,
    /// `CdefStrengths = cdef_strengths_minus_1 + 1`, present only when CDEF is
    /// frame-enabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cdef_strengths: Option<u8>,
    /// `cdef_on_skip_txfm_frame_enable`, present only when CDEF is frame-enabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cdef_on_skip_txfm_frame_enable: Option<bool>,
    /// The `CdefStrengths` parsed strength sets, present only when CDEF is
    /// frame-enabled.
    #[serde(skip_serializing_if = "CdefStrengthSets::is_empty")]
    pub strengths: CdefStrengthSets,
}

/// Parses `deblocking_filter_params()` (AV2 v1.0.0 § 5.18.5.2).
///
/// # Errors
/// Returns [`Error::UnexpectedEof`] or [`Error::BitWidthTooLarge`].
pub fn parse_deblocking_filter_params(
    reader: &mut BitReader<'_>,
    coded_lossless: bool,
    num_planes: u8,
    df_par_bits_minus_2: u8,
    read_allow_df_sub_pu: bool,
    mfh: Option<&MultiFrameHeaderRecord>,
) -> Result<DeblockingFilterParams> {
    SyntaxReader::with_noop(reader, |sr| {
        parse_deblocking_filter_params_with_reader(
            sr,
            coded_lossless,
            num_planes,
            df_par_bits_minus_2,
            read_allow_df_sub_pu,
            mfh,
        )
    })
}

pub(crate) fn parse_deblocking_filter_params_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    coded_lossless: bool,
    num_planes: u8,
    df_par_bits_minus_2: u8,
    read_allow_df_sub_pu: bool,
    mfh: Option<&MultiFrameHeaderRecord>,
) -> Result<DeblockingFilterParams> {
    sr.in_struct("deblocking_filter_params", Some("5.18.7.5"), |sr| {
        if coded_lossless {
            sr.inferred_bool("allow_df_sub_pu", "CodedLossless", false);
            return Ok(DeblockingFilterParams {
                allow_df_sub_pu: false,
                apply_deblocking_filter: [false; 4],
                df_delta_q_present: [false; 4],
                df_delta_q: [0; 4],
            });
        }

        let allow_df_sub_pu = if read_allow_df_sub_pu {
            sr.read_flag("allow_df_sub_pu")?
        } else {
            sr.inferred_bool("allow_df_sub_pu", "!read_allow_df_sub_pu", false);
            false
        };

        let mut apply_deblocking_filter = [false; 4];
        if let Some(view) = mfh.filter(|view| view.mfh_deblocking_filter_update) {
            apply_deblocking_filter[0] = view.mfh_apply_deblocking_filter[0];
            apply_deblocking_filter[1] = view.mfh_apply_deblocking_filter[1];
            sr.inferred_bool(
                "apply_deblocking_filter[0]",
                "mfh_deblocking_filter_update",
                apply_deblocking_filter[0],
            );
            sr.inferred_bool(
                "apply_deblocking_filter[1]",
                "mfh_deblocking_filter_update",
                apply_deblocking_filter[1],
            );
            if num_planes > 1 && (apply_deblocking_filter[0] || apply_deblocking_filter[1]) {
                apply_deblocking_filter[2] = view.mfh_apply_deblocking_filter[2];
                apply_deblocking_filter[3] = view.mfh_apply_deblocking_filter[3];
            }
        } else {
            apply_deblocking_filter[0] = sr.read_flag("apply_deblocking_filter[0]")?;
            apply_deblocking_filter[1] = sr.read_flag("apply_deblocking_filter[1]")?;
            if num_planes > 1 && (apply_deblocking_filter[0] || apply_deblocking_filter[1]) {
                apply_deblocking_filter[2] = sr.read_flag("apply_deblocking_filter[2]")?;
                apply_deblocking_filter[3] = sr.read_flag("apply_deblocking_filter[3]")?;
            }
        }

        let df_par_bits = u32::from(df_par_bits_minus_2) + 2;
        if df_par_bits > 32 {
            let err = Error::BitWidthTooLarge {
                requested: df_par_bits,
                max: 32,
            };
            return sr.fail(sr.rel_bit(), Some("df_delta_q"), err);
        }
        let half = 1u32 << (df_par_bits - 1);

        let mut df_delta_q_present = [false; 4];
        let mut df_delta_q = [0i32; 4];
        for i in 0..4 {
            if apply_deblocking_filter[i] {
                sr.in_loop_item("i", i, |sr| {
                    df_delta_q_present[i] = sr.read_flag("df_delta_q_present")?;
                    if df_delta_q_present[i] {
                        let raw = sr.read_bits("df_delta_q", df_par_bits)?;
                        df_delta_q[i] = raw.wrapping_sub(half) as i32;
                    } else {
                        df_delta_q[i] = if i == 1 { df_delta_q[0] } else { 0 };
                        sr.inferred_i64(
                            "df_delta_q",
                            "!df_delta_q_present",
                            i64::from(df_delta_q[i]),
                        );
                    }
                    Ok(())
                })?;
            } else {
                df_delta_q[i] = 0;
            }
        }

        Ok(DeblockingFilterParams {
            allow_df_sub_pu,
            apply_deblocking_filter,
            df_delta_q_present,
            df_delta_q,
        })
    })
}

/// The frame-level interpolation filter selected by `read_interpolation_filter()`
/// (AV2 v1.0.0 § 5.18.5.1, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18-5-1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum InterpolationFilter {
    /// `EIGHTTAP` (`interpolation_filter == 0`).
    Eighttap,
    /// `EIGHTTAP_SMOOTH` (`interpolation_filter == 1`).
    EighttapSmooth,
    /// `EIGHTTAP_SHARP` (`interpolation_filter == 2`).
    EighttapSharp,
    /// `BILINEAR` (`interpolation_filter == 3`).
    Bilinear,
    /// `SWITCHABLE` (`is_filter_switchable == 1`).
    Switchable,
}

impl InterpolationFilter {
    /// Returns a stable snake-case label for tools and JSON output.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Eighttap => "eighttap",
            Self::EighttapSmooth => "eighttap_smooth",
            Self::EighttapSharp => "eighttap_sharp",
            Self::Bilinear => "bilinear",
            Self::Switchable => "switchable",
        }
    }

    /// Maps the explicit `interpolation_filter` `f(2)` value (`0..3`) to its fixed
    /// filter (AV2 § 5.18.5.1).
    const fn from_fixed_code(code: u32) -> Self {
        match code & 0x3 {
            0 => Self::Eighttap,
            1 => Self::EighttapSmooth,
            2 => Self::EighttapSharp,
            _ => Self::Bilinear,
        }
    }
}

/// Parses `read_interpolation_filter()` (AV2 v1.0.0 § 5.18.5.1,
/// `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18-5-1`).
///
/// ```text
/// read_interpolation_filter( ) {
///     is_filter_switchable                         f(1)
///     if ( is_filter_switchable == 1 ) {
///         interpolation_filter = SWITCHABLE
///     } else {
///         interpolation_filter                     f(2)
///     }
/// }
/// ```
///
/// No reference-frame state gates this read, so it parses on the inter path once
/// reached.
///
/// # Errors
/// Returns [`Error::UnexpectedEof`](crate::error::Error::UnexpectedEof) if the payload
/// ends before the `is_filter_switchable` bit or the `interpolation_filter` `f(2)` value.
pub fn read_interpolation_filter(reader: &mut BitReader<'_>) -> Result<InterpolationFilter> {
    let mut noop = NoopObserver;
    let mut sr = SyntaxReader::new(reader, &mut noop);
    read_interpolation_filter_with_reader(&mut sr)
}

pub(crate) fn read_interpolation_filter_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<InterpolationFilter> {
    sr.in_struct("read_interpolation_filter", Some("5.18.5.1"), |sr| {
        let is_filter_switchable = sr.read_flag("is_filter_switchable")?;
        if is_filter_switchable {
            sr.absent("interpolation_filter", "is_filter_switchable");
            Ok(InterpolationFilter::Switchable)
        } else {
            let code = sr.read_bits("interpolation_filter", 2)?;
            Ok(InterpolationFilter::from_fixed_code(code))
        }
    })
}

/// Geometry inputs for the `gdf_per_block` gate of `gdf_params()` (AV2 v1.0.0
/// § 5.18.7.9), derived from the parsed `tile_info()` and frame `SbSize`.
#[derive(Debug, Clone, Copy)]
pub struct GdfGeometry<'a> {
    /// The frame `SbSize` (§ 5.18.2): selects `Block_Width[SbSize]` for `gdfBlkSize`.
    pub sb_size: SuperblockSize,
    /// `MiCols` (`MiColStarts[TileCols]`, § 5.18.4.4).
    pub mi_cols: u32,
    /// `MiRows` (`MiRowStarts[TileRows]`, § 5.18.4.4).
    pub mi_rows: u32,
    /// `TileCols`.
    pub tile_cols: u32,
    /// `TileRows`.
    pub tile_rows: u32,
    /// `MiColStarts[0..TileCols]` (the non-sentinel entries the alignment scan reads).
    pub mi_col_starts: &'a [u32],
    /// `MiRowStarts[0..TileRows]` (the non-sentinel entries the alignment scan reads).
    pub mi_row_starts: &'a [u32],
}

/// Derives `GdfBlkSize` from `gdf_params()` (AV2 v1.0.0 § 5.18.7.9,
/// `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18-7-9`).
#[must_use]
pub fn gdf_block_size(gdf_unit_matches_sb_size: bool, geometry: GdfGeometry<'_>) -> u32 {
    let sb_block_width = block_width(geometry.sb_size);
    let mut gdf_blk_size = sb_block_width.max(GDF_MIN_SIZE);
    if gdf_unit_matches_sb_size {
        gdf_blk_size = sb_block_width;
    } else if geometry.sb_size == SuperblockSize::Block64x64 {
        let mut a = 0u32;
        for &start in geometry
            .mi_col_starts
            .iter()
            .take(geometry.tile_cols as usize)
        {
            a |= start;
        }
        for &start in geometry
            .mi_row_starts
            .iter()
            .take(geometry.tile_rows as usize)
        {
            a |= start;
        }
        if a & 16 != 0 {
            gdf_blk_size = 64;
        }
    }
    gdf_blk_size
}

/// Whether the `gdf_per_block` bit is coded in `gdf_params()` (AV2 v1.0.0 § 5.18.7.9).
#[inline]
pub fn gdf_per_block_is_coded(filter: &SequenceFilterConfig, geometry: GdfGeometry<'_>) -> bool {
    let gdf_blk_size = gdf_block_size(filter.gdf_unit_matches_sb_size, geometry);

    let frame_exceeds_block = geometry.mi_cols.saturating_mul(MI_SIZE) > gdf_blk_size
        || geometry.mi_rows.saturating_mul(MI_SIZE) > gdf_blk_size;
    let multi_tile = geometry.tile_rows > 1 || geometry.tile_cols > 1;
    frame_exceeds_block || (filter.disable_loopfilters_across_tiles && multi_tile)
}

/// Parses `gdf_params()` (AV2 v1.0.0 § 5.18.7.9).
///
/// # Errors
/// Returns [`Error::UnexpectedEof`] if the payload ends mid-field.
pub fn parse_gdf_params(
    reader: &mut BitReader<'_>,
    coded_lossless: bool,
    seq: &SequenceHeader,
    geometry: GdfGeometry<'_>,
) -> Result<GdfParams> {
    let mut noop = NoopObserver;
    let mut sr = SyntaxReader::new(reader, &mut noop);
    parse_gdf_params_with_reader(&mut sr, coded_lossless, seq, geometry)
}

pub(crate) fn parse_gdf_params_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    coded_lossless: bool,
    seq: &SequenceHeader,
    geometry: GdfGeometry<'_>,
) -> Result<GdfParams> {
    let filter = seq.filter.as_ref().ok_or(Error::Unimplemented {
        feature: "AV2-5.4.10-SEQUENCE-FILTER-CONFIG",
    })?;
    sr.in_struct("gdf_params", Some("5.18.7.9"), |sr| {
        let gdf_frame_enable = if coded_lossless || !filter.enable_gdf {
            sr.inferred_bool("gdf_frame_enable", "CodedLossless || !enable_gdf", false);
            false
        } else if seq.general.single_picture_header_flag {
            sr.inferred_bool("gdf_frame_enable", "single_picture_header_flag", true);
            true
        } else {
            sr.read_flag("gdf_frame_enable")?
        };
        if !gdf_frame_enable {
            return Ok(GdfParams {
                gdf_frame_enable: false,
                gdf_per_block: None,
                gdf_pic_qc_idx: None,
                gdf_pic_scale_idx: None,
            });
        }

        let gdf_per_block = if gdf_per_block_is_coded(filter, geometry) {
            sr.read_flag("gdf_per_block")?
        } else {
            sr.inferred_bool("gdf_per_block", "!gdf_per_block_is_coded", false);
            false
        };

        let gdf_pic_qc_idx = sr.read_bits_u8("gdf_pic_qc_idx", 2)?;
        let gdf_pic_scale_idx = sr.read_bits_u8("gdf_pic_scale_idx", 2)?;

        Ok(GdfParams {
            gdf_frame_enable: true,
            gdf_per_block: Some(gdf_per_block),
            gdf_pic_qc_idx: Some(gdf_pic_qc_idx),
            gdf_pic_scale_idx: Some(gdf_pic_scale_idx),
        })
    })
}

/// Parses `cdef_params()` (AV2 v1.0.0 § 5.18.7.10).
///
/// # Errors
/// Returns [`Error::UnexpectedEof`] if the payload ends mid-field.
pub fn parse_cdef_params(
    reader: &mut BitReader<'_>,
    coded_lossless: bool,
    seq: &SequenceHeader,
) -> Result<CdefParams> {
    let mut noop = NoopObserver;
    let mut sr = SyntaxReader::new(reader, &mut noop);
    parse_cdef_params_with_reader(&mut sr, coded_lossless, seq)
}

pub(crate) fn parse_cdef_params_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    coded_lossless: bool,
    seq: &SequenceHeader,
) -> Result<CdefParams> {
    let filter = seq.filter.as_ref().ok_or(Error::Unimplemented {
        feature: "AV2-5.4.10-SEQUENCE-FILTER-CONFIG",
    })?;
    let num_planes = seq.num_planes();
    sr.in_struct("cdef_params", Some("5.18.7.10"), |sr| {
        let cdef_frame_enable = if coded_lossless || !filter.enable_cdef {
            sr.inferred_bool("cdef_frame_enable", "CodedLossless || !enable_cdef", false);
            false
        } else if seq.general.single_picture_header_flag {
            sr.inferred_bool("cdef_frame_enable", "single_picture_header_flag", true);
            true
        } else {
            sr.read_flag("cdef_frame_enable")?
        };
        if !cdef_frame_enable {
            return Ok(CdefParams {
                cdef_frame_enable: false,
                cdef_damping: None,
                cdef_strengths: None,
                cdef_on_skip_txfm_frame_enable: None,
                strengths: CdefStrengthSets::empty(),
            });
        }

        let cdef_damping = sr.read_bits_u8("cdef_damping_minus_3", 2)? + 3;
        let cdef_strengths = sr.read_bits_u8("cdef_strengths_minus_1", 3)? + 1;

        let cdef_on_skip_txfm_frame_enable = match filter.cdef_on_skip_txfm {
            CdefOnSkipTxfm::Adaptive => sr.read_flag("cdef_on_skip_txfm_frame_enable")?,
            CdefOnSkipTxfm::AlwaysOn => {
                sr.inferred_bool(
                    "cdef_on_skip_txfm_frame_enable",
                    "CdefOnSkipTxfm == ALWAYS_ON",
                    true,
                );
                true
            }
            CdefOnSkipTxfm::Disabled => {
                sr.inferred_bool(
                    "cdef_on_skip_txfm_frame_enable",
                    "CdefOnSkipTxfm == DISABLED",
                    false,
                );
                false
            }
        };

        let mut strength_values = [CdefStrengthSet::default(); MAX_CDEF_STRENGTH_SETS];
        for (i, slot) in strength_values
            .iter_mut()
            .take(usize::from(cdef_strengths))
            .enumerate()
        {
            *slot = sr.in_loop_item("i", i, |sr| {
                let (y_pri_strength, y_sec_strength) = read_cdef_strength(
                    sr,
                    "cdef_y_pri_strength_zero",
                    "cdef_y_pri_strength",
                    "cdef_y_sec_strength",
                )?;
                let (uv_pri_strength, uv_sec_strength) = if num_planes > 1 {
                    read_cdef_strength(
                        sr,
                        "cdef_uv_pri_strength_zero",
                        "cdef_uv_pri_strength",
                        "cdef_uv_sec_strength",
                    )?
                } else {
                    (0, 0)
                };
                Ok(CdefStrengthSet {
                    y_pri_strength,
                    y_sec_strength,
                    uv_pri_strength,
                    uv_sec_strength,
                })
            })?;
        }
        let strengths = CdefStrengthSets {
            values: strength_values,
            len: cdef_strengths,
        };

        Ok(CdefParams {
            cdef_frame_enable: true,
            cdef_damping: Some(cdef_damping),
            cdef_strengths: Some(cdef_strengths),
            cdef_on_skip_txfm_frame_enable: Some(cdef_on_skip_txfm_frame_enable),
            strengths,
        })
    })
}

fn read_cdef_strength<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    pri_zero_name: &'static str,
    pri_name: &'static str,
    sec_name: &'static str,
) -> Result<(u8, u8)> {
    let pri = if sr.read_flag(pri_zero_name)? {
        sr.inferred_u64(pri_name, "pri_strength_zero", 0);
        0
    } else {
        sr.read_bits_u8(pri_name, 4)?
    };
    let mut sec = sr.read_bits_u8(sec_name, 2)?;
    if sec == 3 {
        sec = 4;
    }
    Ok((pri, sec))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::headers::sequence::{ChromaFormatIdc, SequenceHeaderId};
    use crate::hls::{MfhId, MultiFrameHeaderRecord};
    use crate::span::ByteOffset;
    use crate::test_bits::Bits;
    use crate::test_support::{base_geometry, base_seq};

    fn reader(data: &[u8]) -> BitReader<'_> {
        BitReader::new(data, ByteOffset::new(0))
    }

    fn base_filter() -> SequenceHeader {
        let mut seq = base_seq();
        let f = seq.filter.as_mut().unwrap();
        f.enable_cdef = true;
        f.enable_gdf = true;
        f.cdef_on_skip_txfm = CdefOnSkipTxfm::Adaptive;
        seq
    }

    fn mfh_deblock(update: bool, apply: [bool; 4]) -> MultiFrameHeaderRecord {
        let mut rec = MultiFrameHeaderRecord::minimal(MfhId::from_raw(1), SequenceHeaderId::ZERO);
        rec.mfh_deblocking_filter_update = update;
        rec.mfh_apply_deblocking_filter = apply;
        rec
    }

    #[test]
    fn deblocking_coded_lossless_reads_no_bits() {
        let mut r = reader(&[]);
        let params = parse_deblocking_filter_params(&mut r, true, 3, 0, false, None).unwrap();
        assert_eq!(params.apply_deblocking_filter, [false; 4]);
        assert_eq!(params.df_delta_q, [0; 4]);
        assert_eq!(r.consumed_bits(), 0);
    }

    #[test]
    fn deblocking_direct_reads_apply_and_delta_q() {
        let mut bits = Bits::default();
        bits.bit(1); // apply_deblocking_filter[0]
        bits.bit(0); // apply_deblocking_filter[1]
        bits.bit(1); // apply_deblocking_filter[2]
        bits.bit(0); // apply_deblocking_filter[3]
        bits.bit(1); // df_delta_q_present[0]
        bits.f(3, 2); // df_delta_q[0]
        bits.bit(1); // df_delta_q_present[2]
        bits.f(0, 2); // df_delta_q[2]
        let data = bits.into_bytes();
        let mut r = reader(&data);
        let params = parse_deblocking_filter_params(&mut r, false, 3, 0, false, None).unwrap();
        assert_eq!(params.apply_deblocking_filter, [true, false, true, false]);
        assert_eq!(params.df_delta_q_present, [true, false, true, false]);
        assert_eq!(params.df_delta_q, [1, 0, -2, 0]);
    }

    #[test]
    fn deblocking_inter_reads_allow_df_sub_pu_before_apply() {
        let mut bits = Bits::default();
        bits.bit(1); // allow_df_sub_pu
        bits.bit(1); // apply_deblocking_filter[0]
        bits.bit(0); // apply_deblocking_filter[1]
        bits.bit(0); // apply_deblocking_filter[2]
        bits.bit(0); // apply_deblocking_filter[3]
        bits.bit(0); // df_delta_q_present[0]
        let data = bits.into_bytes();
        let mut r = reader(&data);
        let params = parse_deblocking_filter_params(&mut r, false, 3, 0, true, None).unwrap();
        assert!(params.allow_df_sub_pu);
        assert_eq!(params.apply_deblocking_filter, [true, false, false, false]);
        assert_eq!(r.consumed_bits(), 6);
    }

    #[test]
    fn deblocking_intra_skips_allow_df_sub_pu() {
        let mut bits = Bits::default();
        bits.bit(1); // apply_deblocking_filter[0]
        bits.bit(0); // apply_deblocking_filter[1]
        bits.bit(0); // apply_deblocking_filter[2]
        bits.bit(0); // apply_deblocking_filter[3]
        bits.bit(0); // df_delta_q_present[0]
        let data = bits.into_bytes();
        let mut r = reader(&data);
        let params = parse_deblocking_filter_params(&mut r, false, 3, 0, false, None).unwrap();
        assert!(!params.allow_df_sub_pu);
        assert_eq!(params.apply_deblocking_filter, [true, false, false, false]);
        assert_eq!(r.consumed_bits(), 5);
    }

    #[test]
    fn deblocking_index_one_absent_delta_inherits_index_zero() {
        let mut bits = Bits::default();
        bits.bit(1); // apply[0]
        bits.bit(1); // apply[1]
        bits.bit(1); // df_delta_q_present[0]
        bits.f(3, 2); // df_delta_q[0] f(2) == 3 -> 3 - 2 == 1
        bits.bit(0); // df_delta_q_present[1] == 0 -> DfDeltaQ[1] = DfDeltaQ[0] == 1
        let data = bits.into_bytes();
        let mut r = reader(&data);
        let params = parse_deblocking_filter_params(&mut r, false, 1, 0, false, None).unwrap();
        assert_eq!(params.apply_deblocking_filter, [true, true, false, false]);
        assert_eq!(params.df_delta_q_present, [true, false, false, false]);
        assert_eq!(params.df_delta_q, [1, 1, 0, 0]);
    }

    #[test]
    fn deblocking_monochrome_skips_chroma_pair() {
        let mut bits = Bits::default();
        bits.bit(1); // apply[0]
        bits.bit(1); // apply[1]
        bits.bit(0); // df_delta_q_present[0]
        bits.bit(0); // df_delta_q_present[1]
        let data = bits.into_bytes();
        let mut r = reader(&data);
        let params = parse_deblocking_filter_params(&mut r, false, 1, 0, false, None).unwrap();
        assert_eq!(params.apply_deblocking_filter, [true, true, false, false]);
        assert_eq!(params.df_delta_q, [0; 4]);
    }

    #[test]
    fn deblocking_mfh_update_copies_apply_no_bits() {
        let mfh = mfh_deblock(true, [true, false, true, true]);
        let mut bits = Bits::default();
        bits.bit(0); // df_delta_q_present[0]
        bits.bit(0); // df_delta_q_present[2]
        bits.bit(0); // df_delta_q_present[3]
        let data = bits.into_bytes();
        let mut r = reader(&data);
        let params =
            parse_deblocking_filter_params(&mut r, false, 3, 0, false, Some(&mfh)).unwrap();
        assert_eq!(params.apply_deblocking_filter, [true, false, true, true]);
        assert_eq!(params.df_delta_q, [0; 4]);
        assert_eq!(r.consumed_bits(), 3);
    }

    #[test]
    fn deblocking_mfh_update_zero_reads_apply_from_bitstream() {
        let mfh = mfh_deblock(false, [true, true, true, true]);
        let mut bits = Bits::default();
        bits.bit(0); // apply[0]
        bits.bit(0); // apply[1]
        let data = bits.into_bytes();
        let mut r = reader(&data);
        let params =
            parse_deblocking_filter_params(&mut r, false, 3, 0, false, Some(&mfh)).unwrap();
        assert_eq!(params.apply_deblocking_filter, [false; 4]);
        assert_eq!(r.consumed_bits(), 2);
    }

    #[test]
    fn deblocking_eof_is_structured_error() {
        let mut r = reader(&[]);
        assert!(matches!(
            parse_deblocking_filter_params(&mut r, false, 3, 0, false, None),
            Err(Error::UnexpectedEof { .. })
        ));
    }

    #[test]
    fn deblocking_eof_at_allow_df_sub_pu_is_structured_error() {
        let mut r = reader(&[]);
        assert!(matches!(
            parse_deblocking_filter_params(&mut r, false, 3, 0, true, None),
            Err(Error::UnexpectedEof { .. })
        ));
    }

    #[test]
    fn deblocking_df_par_bits_widens_delta_q_read() {
        let mut bits = Bits::default();
        bits.bit(1); // apply[0]
        bits.bit(0); // apply[1]
        bits.bit(1); // df_delta_q_present[0]
        bits.f(20, 5); // df_delta_q[0] == 20 -> 20 - 16 == 4
        let data = bits.into_bytes();
        let mut r = reader(&data);
        let params = parse_deblocking_filter_params(&mut r, false, 1, 3, false, None).unwrap();
        assert_eq!(params.df_delta_q[0], 4);
    }

    #[test]
    fn deblocking_oversized_df_par_bits_is_structured_error_not_panic() {
        let data = [0xFFu8; 16];
        for df_par_bits_minus_2 in [31u8, 32, 200, u8::MAX] {
            let mut r = reader(&data);
            let result =
                parse_deblocking_filter_params(&mut r, false, 1, df_par_bits_minus_2, false, None);
            assert!(
                matches!(result, Err(Error::BitWidthTooLarge { .. })),
                "df_par_bits_minus_2 == {df_par_bits_minus_2} must yield BitWidthTooLarge, got {result:?}"
            );
        }
    }

    #[test]
    fn deblocking_max_width_df_par_bits_reads_without_overflow_panic() {
        let mut bits = Bits::default();
        bits.bit(1); // apply[0]
        bits.bit(0); // apply[1]
        bits.bit(1); // df_delta_q_present[0]
        bits.f(1, 32); // df_delta_q[0] == 1 -> 1 - 2^31 == i32::MIN + 1
        let data = bits.into_bytes();
        let mut r = reader(&data);
        let params = parse_deblocking_filter_params(&mut r, false, 1, 30, false, None).unwrap();
        assert_eq!(params.df_delta_q[0], (1i64 - (1i64 << 31)) as i32);
    }

    #[test]
    fn interpolation_filter_switchable_reads_one_bit() {
        let mut bits = Bits::default();
        bits.bit(1); // is_filter_switchable
        let data = bits.into_bytes();
        let mut r = reader(&data);
        let filter = read_interpolation_filter(&mut r).unwrap();
        assert_eq!(filter, InterpolationFilter::Switchable);
        assert_eq!(r.consumed_bits(), 1);
    }

    #[test]
    fn interpolation_filter_fixed_reads_two_bit_code() {
        for (code, expected) in [
            (0u32, InterpolationFilter::Eighttap),
            (1, InterpolationFilter::EighttapSmooth),
            (2, InterpolationFilter::EighttapSharp),
            (3, InterpolationFilter::Bilinear),
        ] {
            let mut bits = Bits::default();
            bits.bit(0); // is_filter_switchable
            bits.f(code, 2); // interpolation_filter
            let data = bits.into_bytes();
            let mut r = reader(&data);
            let filter = read_interpolation_filter(&mut r).unwrap();
            assert_eq!(filter, expected, "code {code}");
            assert_eq!(r.consumed_bits(), 3);
        }
    }

    #[test]
    fn interpolation_filter_eof_is_structured_error() {
        let data: [u8; 0] = [];
        let mut r = reader(&data);
        assert!(matches!(
            read_interpolation_filter(&mut r),
            Err(Error::UnexpectedEof { .. })
        ));
    }

    #[test]
    fn gdf_and_cdef_cases() {
        // GDF: lossless, disabled, single-picture, frame_enable=0, small tile, EOF
        assert!(
            !parse_gdf_params(&mut reader(&[]), true, &base_filter(), base_geometry())
                .unwrap()
                .gdf_frame_enable
        );
        let mut seq_no_gdf = base_filter();
        seq_no_gdf.filter.as_mut().unwrap().enable_gdf = false;
        assert!(
            !parse_gdf_params(&mut reader(&[]), false, &seq_no_gdf, base_geometry())
                .unwrap()
                .gdf_frame_enable
        );

        let mut seq_sp = base_filter();
        seq_sp.general.single_picture_header_flag = true;
        let mut bits = Bits::default();
        bits.bit(1);
        bits.f(2, 2);
        bits.f(1, 2);
        let gdf = parse_gdf_params(
            &mut reader(&bits.into_bytes()),
            false,
            &seq_sp,
            base_geometry(),
        )
        .unwrap();
        assert_eq!(
            (
                gdf.gdf_frame_enable,
                gdf.gdf_per_block,
                gdf.gdf_pic_qc_idx,
                gdf.gdf_pic_scale_idx
            ),
            (true, Some(true), Some(2), Some(1))
        );

        let mut bits = Bits::default();
        bits.bit(0);
        let gdf = parse_gdf_params(
            &mut reader(&bits.into_bytes()),
            false,
            &base_filter(),
            base_geometry(),
        )
        .unwrap();
        assert!(!gdf.gdf_frame_enable && gdf.gdf_per_block.is_none());

        let small = GdfGeometry {
            sb_size: SuperblockSize::Block128x128,
            mi_cols: 32,
            mi_rows: 32,
            tile_cols: 1,
            tile_rows: 1,
            mi_col_starts: &[0],
            mi_row_starts: &[0],
        };
        let mut bits = Bits::default();
        bits.bit(1);
        bits.f(0, 2);
        bits.f(0, 2);
        let data = bits.into_bytes();
        let mut rd = reader(&data);
        assert_eq!(
            parse_gdf_params(&mut rd, false, &base_filter(), small)
                .unwrap()
                .gdf_per_block,
            Some(false)
        );
        assert_eq!(rd.consumed_bits(), 5);
        assert!(matches!(
            parse_gdf_params(&mut reader(&[]), false, &base_filter(), base_geometry()),
            Err(Error::UnexpectedEof { .. })
        ));

        // CDEF: lossless, disabled, strength sets, max strength, monochrome, skip_txfm modes, single-picture, EOF
        assert!(
            !parse_cdef_params(&mut reader(&[]), true, &base_filter())
                .unwrap()
                .cdef_frame_enable
        );
        let mut seq_no_cdef = base_filter();
        seq_no_cdef.filter.as_mut().unwrap().enable_cdef = false;
        assert!(
            !parse_cdef_params(&mut reader(&[]), false, &seq_no_cdef)
                .unwrap()
                .cdef_frame_enable
        );

        let mut bits = Bits::default();
        bits.bit(1);
        bits.f(1, 2);
        bits.f(1, 3);
        bits.bit(1);
        bits.bit(0);
        bits.f(9, 4);
        bits.f(3, 2);
        bits.bit(1);
        bits.f(2, 2);
        bits.bit(1);
        bits.f(1, 2);
        bits.bit(0);
        bits.f(5, 4);
        bits.f(3, 2);
        let cdef =
            parse_cdef_params(&mut reader(&bits.into_bytes()), false, &base_filter()).unwrap();
        assert_eq!(
            (
                cdef.cdef_damping,
                cdef.cdef_strengths,
                cdef.cdef_on_skip_txfm_frame_enable,
                cdef.strengths.len()
            ),
            (Some(4), Some(2), Some(true), 2)
        );
        let sets = cdef.strengths.as_slice();
        assert_eq!(
            (
                sets[0].y_pri_strength,
                sets[0].y_sec_strength,
                sets[0].uv_pri_strength,
                sets[0].uv_sec_strength
            ),
            (9, 4, 0, 2)
        );
        assert_eq!(
            (
                sets[1].y_pri_strength,
                sets[1].y_sec_strength,
                sets[1].uv_pri_strength,
                sets[1].uv_sec_strength
            ),
            (0, 1, 5, 4)
        );

        let mut bits = Bits::default();
        bits.f(0, 2);
        bits.f(7, 3);
        bits.bit(1);
        for _ in 0..MAX_CDEF_STRENGTH_SETS {
            bits.bit(1);
            bits.f(0, 2);
            bits.bit(1);
            bits.f(0, 2);
        }
        let cdef = parse_cdef_params(&mut reader(&bits.into_bytes()), false, &seq_sp).unwrap();
        assert_eq!(
            (cdef.cdef_strengths, cdef.strengths.len()),
            (Some(8), MAX_CDEF_STRENGTH_SETS)
        );
        assert!(
            CdefStrengthSets::from_slice(&[CdefStrengthSet::default(); MAX_CDEF_STRENGTH_SETS + 1])
                .is_none()
        );
        assert_eq!(format!("{:?}", CdefStrengthSets::empty()), "[]");
        assert_eq!(
            format!(
                "{:?}",
                CdefStrengthSets::from_slice(&[CdefStrengthSet {
                    y_pri_strength: 1,
                    y_sec_strength: 2,
                    uv_pri_strength: 3,
                    uv_sec_strength: 4
                }])
                .unwrap()
            ),
            "[CdefStrengthSet { y_pri_strength: 1, y_sec_strength: 2, uv_pri_strength: 3, uv_sec_strength: 4 }]"
        );

        let mut seq_mono = base_filter();
        seq_mono.general.chroma_format_idc = ChromaFormatIdc::Monochrome;
        let mut bits = Bits::default();
        bits.bit(1);
        bits.f(0, 2);
        bits.f(0, 3);
        bits.bit(1);
        bits.bit(0);
        bits.f(7, 4);
        bits.f(1, 2);
        let cdef = parse_cdef_params(&mut reader(&bits.into_bytes()), false, &seq_mono).unwrap();
        assert_eq!(
            (
                cdef.strengths.as_slice()[0].y_pri_strength,
                cdef.strengths.as_slice()[0].uv_pri_strength
            ),
            (7, 0)
        );

        let mut bits = Bits::default();
        bits.bit(1);
        bits.f(0, 2);
        bits.f(0, 3);
        bits.bit(1);
        bits.f(0, 2);
        bits.bit(1);
        bits.f(0, 2);
        let data = bits.into_bytes();
        for (mode, expected) in [
            (CdefOnSkipTxfm::AlwaysOn, true),
            (CdefOnSkipTxfm::Disabled, false),
        ] {
            let mut seq = base_filter();
            seq.filter.as_mut().unwrap().cdef_on_skip_txfm = mode;
            assert_eq!(
                parse_cdef_params(&mut reader(&data), false, &seq)
                    .unwrap()
                    .cdef_on_skip_txfm_frame_enable,
                Some(expected)
            );
        }

        let mut bits = Bits::default();
        bits.f(0, 2);
        bits.f(0, 3);
        bits.bit(1);
        bits.bit(1);
        bits.f(0, 2);
        bits.bit(1);
        bits.f(0, 2);
        let cdef = parse_cdef_params(&mut reader(&bits.into_bytes()), false, &seq_sp).unwrap();
        assert!(cdef.cdef_frame_enable && cdef.cdef_strengths == Some(1));
        assert!(matches!(
            parse_cdef_params(&mut reader(&[]), false, &base_filter()),
            Err(Error::UnexpectedEof { .. })
        ));

        let mut bits = Bits::default();
        bits.bit(1);
        bits.f(0, 2);
        bits.f(7, 3);
        bits.bit(1);
        bits.bit(1);
        assert!(matches!(
            parse_cdef_params(&mut reader(&bits.into_bytes()), false, &base_filter()),
            Err(Error::UnexpectedEof { .. })
        ));
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use crate::headers::sequence::{CdefOnSkipTxfm, ChromaFormatIdc, SequenceHeaderId};
    use crate::hls::{MfhId, MultiFrameHeaderRecord};
    use crate::span::ByteOffset;
    use crate::test_support::base_seq;
    use proptest::prelude::*;

    fn arbitrary_skip_txfm() -> impl Strategy<Value = CdefOnSkipTxfm> {
        prop_oneof![
            Just(CdefOnSkipTxfm::Adaptive),
            Just(CdefOnSkipTxfm::AlwaysOn),
            Just(CdefOnSkipTxfm::Disabled)
        ]
    }

    fn arbitrary_sb_size() -> impl Strategy<Value = SuperblockSize> {
        prop_oneof![
            Just(SuperblockSize::Block64x64),
            Just(SuperblockSize::Block128x128),
            Just(SuperblockSize::Block256x256)
        ]
    }

    proptest! {
        #[test]
        fn parse_deblocking_never_panics(
            data in proptest::collection::vec(any::<u8>(), 0..32),
            coded_lossless in any::<bool>(),
            num_planes in prop_oneof![Just(1u8), Just(3u8)],
            df_par_bits_minus_2 in any::<u8>(),
            read_allow_df_sub_pu in any::<bool>(),
            mfh in proptest::option::of((any::<bool>(), any::<[bool; 4]>())),
        ) {
            let rec = mfh.map(|(update, apply)| {
                let mut m = MultiFrameHeaderRecord::minimal(MfhId::from_raw(1), SequenceHeaderId::ZERO);
                m.mfh_deblocking_filter_update = update;
                m.mfh_apply_deblocking_filter = apply;
                m
            });
            let mut reader = BitReader::new(&data, ByteOffset::new(0));
            let _ = parse_deblocking_filter_params(&mut reader, coded_lossless, num_planes, df_par_bits_minus_2, read_allow_df_sub_pu, rec.as_ref());
        }

        #[test]
        fn parse_gdf_never_panics(
            data in proptest::collection::vec(any::<u8>(), 0..32),
            coded_lossless in any::<bool>(),
            enable_gdf in any::<bool>(),
            gdf_unit_matches_sb_size in any::<bool>(),
            disable_loopfilters_across_tiles in any::<bool>(),
            single_picture_header_flag in any::<bool>(),
            sb_size in arbitrary_sb_size(),
            mi_cols in 0u32..=65536,
            mi_rows in 0u32..=65536,
            tile_cols in 1u32..=64,
            tile_rows in 1u32..=64,
            col_starts in proptest::collection::vec(0u32..=65536, 0..=64),
            row_starts in proptest::collection::vec(0u32..=65536, 0..=64),
        ) {
            let mut seq = base_seq();
            seq.general.single_picture_header_flag = single_picture_header_flag;
            let f = seq.filter.as_mut().unwrap();
            f.enable_cdef = true;
            f.enable_gdf = enable_gdf;
            f.gdf_unit_matches_sb_size = gdf_unit_matches_sb_size;
            f.disable_loopfilters_across_tiles = disable_loopfilters_across_tiles;
            let geometry = GdfGeometry { sb_size, mi_cols, mi_rows, tile_cols, tile_rows, mi_col_starts: &col_starts, mi_row_starts: &row_starts };
            let mut reader = BitReader::new(&data, ByteOffset::new(0));
            let _ = parse_gdf_params(&mut reader, coded_lossless, &seq, geometry);
        }

        #[test]
        fn parse_cdef_never_panics(
            data in proptest::collection::vec(any::<u8>(), 0..48),
            coded_lossless in any::<bool>(),
            enable_cdef in any::<bool>(),
            mono in any::<bool>(),
            single_picture_header_flag in any::<bool>(),
            cdef_on_skip_txfm in arbitrary_skip_txfm(),
        ) {
            let mut seq = base_seq();
            seq.general.single_picture_header_flag = single_picture_header_flag;
            seq.general.chroma_format_idc = if mono { ChromaFormatIdc::Monochrome } else { ChromaFormatIdc::Yuv420 };
            let f = seq.filter.as_mut().unwrap();
            f.enable_cdef = enable_cdef;
            f.cdef_on_skip_txfm = cdef_on_skip_txfm;
            let mut reader = BitReader::new(&data, ByteOffset::new(0));
            let _ = parse_cdef_params(&mut reader, coded_lossless, &seq);
        }
    }
}
