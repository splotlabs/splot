// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Frame-header loop-filter parameters: deblocking (§ 5.18.5.2), GDF (§ 5.18.7.9), CDEF (§ 5.18.7.10).

use crate::error::{Error, Result};
use crate::headers::sequence::{
    CdefOnSkipTxfm, SequenceFilterConfig, SequenceHeader, SuperblockSize,
};
use crate::hls::MultiFrameHeaderRecord;
use crate::syntax::{SyntaxObserver, SyntaxReader};
const GDF_MIN_SIZE: u32 = 128;
const MI_SIZE: u32 = 4;
/// Maximum number of CDEF strength sets in one frame (AV2 § 5.18.7.10).
pub const MAX_CDEF_STRENGTH_SETS: usize = 8;
const fn block_width(sb_size: SuperblockSize) -> u32 {
    match sb_size {
        SuperblockSize::Block64x64 => 64,
        SuperblockSize::Block128x128 => 128,
        SuperblockSize::Block256x256 => 256,
    }
}
pub_structs! {
    /// Parsed `deblocking_filter_params()` (AV2 § 5.18.5.2).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[expect(missing_docs, reason = "the fields are syntax elements of § 5.18.5.2")]
    pub struct DeblockingFilterParams {
        pub allow_df_sub_pu: bool, pub apply_deblocking_filter: [bool; 4],
        pub df_delta_q_present: [bool; 4], pub df_delta_q: [i32; 4],
    }
    /// Parsed `gdf_params()` (AV2 § 5.18.7.9).
    #[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
    #[expect(missing_docs, reason = "the fields are syntax elements of § 5.18.7.9")]
    pub struct GdfParams {
        pub gdf_frame_enable: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub gdf_per_block: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub gdf_pic_qc_idx: Option<u8>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub gdf_pic_scale_idx: Option<u8>,
    }
    /// One strength set parsed in `cdef_params()` (AV2 § 5.18.7.10).
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
    pub struct CdefStrengthSet {
        /// `cdef_y_pri_strength`, 0 to 15.
        pub y_pri_strength: u8,
        /// `cdef_y_sec_strength`: 0, 1, 2 or 4.
        pub y_sec_strength: u8,
        /// `cdef_uv_pri_strength`, 0 to 15; 0 without chroma.
        pub uv_pri_strength: u8,
        /// `cdef_uv_sec_strength`: 0, 1, 2 or 4; 0 without chroma.
        pub uv_sec_strength: u8,
    }
    /// Parsed `cdef_params()` (AV2 § 5.18.7.10).
    #[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
    #[expect(missing_docs, reason = "the other fields are syntax elements of § 5.18.7.10")]
    pub struct CdefParams {
        pub cdef_frame_enable: bool,
        /// `cdef_damping_minus_3 + 3`.
        #[serde(skip_serializing_if = "Option::is_none")]
        pub cdef_damping: Option<u8>,
        /// `cdef_strengths_minus_1 + 1`: number of entries in `strengths`.
        #[serde(skip_serializing_if = "Option::is_none")]
        pub cdef_strengths: Option<u8>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub cdef_on_skip_txfm_frame_enable: Option<bool>,
        /// Strength sets that the blocks select from.
        #[serde(skip_serializing_if = "CdefStrengthSets::is_empty")]
        pub strengths: CdefStrengthSets,
    }
    /// Geometry inputs for `gdf_params()` (AV2 § 5.18.7.9).
    #[derive(Debug, Clone, Copy)]
    pub struct GdfGeometry<'a> {
        /// Superblock size of the frame.
        pub sb_size: SuperblockSize,
        /// `MiCols`: frame width in units of 4x4 luma samples.
        pub mi_cols: u32,
        /// `MiRows`: frame height in units of 4x4 luma samples.
        pub mi_rows: u32,
        /// Number of tile columns; `mi_col_starts` can have more entries.
        pub tile_cols: u32,
        /// Number of tile rows; `mi_row_starts` can have more entries.
        pub tile_rows: u32,
        /// `MiColStarts`: first column of each tile column.
        pub mi_col_starts: &'a [u32],
        /// `MiRowStarts`: first row of each tile row.
        pub mi_row_starts: &'a [u32],
    }
}
pub_enums! {
    /// Frame-level interpolation filter selected by `read_interpolation_filter()` (AV2 § 5.18.5.1).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[non_exhaustive]
    #[expect(
        missing_docs,
        reason = "the variants are the values of `interpolation_filter` in § 5.18.5.1"
    )]
    pub enum InterpolationFilter { Eighttap, EighttapSmooth, EighttapSharp, Bilinear, Switchable }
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
const ZERO_CDEF_SET: CdefStrengthSet = CdefStrengthSet {
    y_pri_strength: 0,
    y_sec_strength: 0,
    uv_pri_strength: 0,
    uv_sec_strength: 0,
};
/// Fixed storage for the active CDEF strength-set prefix (AV2 § 5.18.7.10).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct CdefStrengthSets(crate::tile::InlineVec<CdefStrengthSet, MAX_CDEF_STRENGTH_SETS>);
impl CdefStrengthSets {
    /// Creates empty CDEF strength-set storage.
    pub const fn empty() -> Self {
        Self(crate::tile::InlineVec::empty(ZERO_CDEF_SET))
    }
    /// Copies a validated active prefix into fixed CDEF strength-set storage.
    pub fn from_slice(values: &[CdefStrengthSet]) -> Option<Self> {
        crate::tile::InlineVec::from_iter_checked(values.iter().copied()).map(Self)
    }
    /// Returns the validated active prefix.
    pub fn as_slice(&self) -> &[CdefStrengthSet] {
        &self.0
    }
    /// Returns the active strength-set count.
    pub const fn len(&self) -> usize {
        self.0.as_array().1
    }
    /// Returns whether the active prefix is empty.
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Iterates over the active strength-set prefix.
    pub fn iter(&self) -> core::slice::Iter<'_, CdefStrengthSet> {
        self.as_slice().iter()
    }
}
impl core::fmt::Debug for CdefStrengthSets {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_list().entries(self.as_slice()).finish()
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
    fn serialize<S: serde::Serializer>(&self, s: S) -> core::result::Result<S::Ok, S::Error> {
        s.collect_seq(self.as_slice())
    }
}
enum_labels! {
    /// Returns a stable snake-case label.
    InterpolationFilter.label {
        Self::Eighttap => "eighttap", Self::EighttapSmooth => "eighttap_smooth",
        Self::EighttapSharp => "eighttap_sharp", Self::Bilinear => "bilinear", Self::Switchable => "switchable",
    }
}
impl InterpolationFilter {
    const fn from_fixed_code(code: u32) -> Self {
        [
            Self::Eighttap,
            Self::EighttapSmooth,
            Self::EighttapSharp,
            Self::Bilinear,
        ][(code & 0x3) as usize]
    }
}
noop_parsers! {
    /// Parses `read_interpolation_filter()` (AV2 § 5.18.5.1).
    read_interpolation_filter() -> InterpolationFilter => read_interpolation_filter_with_reader;
    /// Parses `deblocking_filter_params()` (AV2 § 5.18.5.2).
    parse_deblocking_filter_params<'a>(
        coded_lossless: bool, num_planes: u8, df_par_bits_minus_2: u8,
        read_allow_df_sub_pu: bool, mfh: Option<&'a MultiFrameHeaderRecord>,
    ) -> DeblockingFilterParams => parse_deblocking_filter_params_with_reader;
    /// Parses `gdf_params()` (AV2 § 5.18.7.9).
    parse_gdf_params<'a>(coded_lossless: bool, seq: &'a SequenceHeader, geometry: GdfGeometry<'a>) -> GdfParams => parse_gdf_params_with_reader;
    /// Parses `cdef_params()` (AV2 § 5.18.7.10).
    parse_cdef_params<'a>(coded_lossless: bool, seq: &'a SequenceHeader) -> CdefParams => parse_cdef_params_with_reader;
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
            return Ok(DeblockingFilterParams::new([false; 4], [false; 4], [0; 4]));
        }
        let allow_df_sub_pu = sr.read_flag_or(
            read_allow_df_sub_pu,
            "allow_df_sub_pu",
            "!read_allow_df_sub_pu",
            false,
        )?;
        let mut apply = [false; 4];
        if let Some(view) = mfh.filter(|v| v.mfh_deblocking_filter_update) {
            apply[..2].copy_from_slice(&view.mfh_apply_deblocking_filter[..2]);
            sr.inferred_bools(
                "mfh_deblocking_filter_update",
                &[
                    ("apply_deblocking_filter[0]", apply[0]),
                    ("apply_deblocking_filter[1]", apply[1]),
                ],
            );
            if num_planes > 1 && (apply[0] || apply[1]) {
                apply[2..].copy_from_slice(&view.mfh_apply_deblocking_filter[2..]);
            }
        } else {
            apply[0] = sr.read_flag("apply_deblocking_filter[0]")?;
            apply[1] = sr.read_flag("apply_deblocking_filter[1]")?;
            if num_planes > 1 && (apply[0] || apply[1]) {
                apply[2] = sr.read_flag("apply_deblocking_filter[2]")?;
                apply[3] = sr.read_flag("apply_deblocking_filter[3]")?;
            }
        }
        let df_par_bits = u32::from(df_par_bits_minus_2) + 2;
        if df_par_bits > 32 {
            return sr.fail(
                sr.rel_bit(),
                Some("df_delta_q"),
                Error::BitWidthTooLarge {
                    requested: df_par_bits,
                    max: 32,
                },
            );
        }
        let half = 1u32 << (df_par_bits - 1);
        let (mut present, mut delta) = ([false; 4], [0i32; 4]);
        for i in 0..4 {
            if apply[i] {
                sr.in_loop_item("i", i, |sr| {
                    present[i] = sr.read_flag("df_delta_q_present")?;
                    if present[i] {
                        delta[i] =
                            sr.read_bits("df_delta_q", df_par_bits)?.wrapping_sub(half) as i32;
                    } else {
                        delta[i] = if i == 1 { delta[0] } else { 0 };
                        sr.inferred_i64("df_delta_q", "!df_delta_q_present", i64::from(delta[i]));
                    }
                    Ok(())
                })?;
            }
        }
        Ok(DeblockingFilterParams {
            allow_df_sub_pu,
            apply_deblocking_filter: apply,
            df_delta_q_present: present,
            df_delta_q: delta,
        })
    })
}
pub(crate) fn read_interpolation_filter_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<InterpolationFilter> {
    sr.in_struct("read_interpolation_filter", Some("5.18.5.1"), |sr| {
        if sr.read_flag("is_filter_switchable")? {
            sr.absent("interpolation_filter", "is_filter_switchable");
            Ok(InterpolationFilter::Switchable)
        } else {
            Ok(InterpolationFilter::from_fixed_code(
                sr.read_bits("interpolation_filter", 2)?,
            ))
        }
    })
}
/// Derives `GdfBlkSize` from `gdf_params()` (AV2 § 5.18.7.9).
pub fn gdf_block_size(gdf_unit_matches_sb_size: bool, geometry: GdfGeometry<'_>) -> u32 {
    let w = block_width(geometry.sb_size);
    if gdf_unit_matches_sb_size {
        w
    } else if geometry.sb_size == SuperblockSize::Block64x64
        && geometry
            .mi_col_starts
            .iter()
            .take(geometry.tile_cols as usize)
            .chain(
                geometry
                    .mi_row_starts
                    .iter()
                    .take(geometry.tile_rows as usize),
            )
            .fold(0u32, |a, &s| a | s)
            & 16
            != 0
    {
        64
    } else {
        w.max(GDF_MIN_SIZE)
    }
}
/// Whether `gdf_per_block` is coded in `gdf_params()` (AV2 § 5.18.7.9).
#[inline]
pub fn gdf_per_block_is_coded(filter: &SequenceFilterConfig, geometry: GdfGeometry<'_>) -> bool {
    let blk = gdf_block_size(filter.gdf_unit_matches_sb_size, geometry);
    geometry.mi_cols.saturating_mul(MI_SIZE) > blk
        || geometry.mi_rows.saturating_mul(MI_SIZE) > blk
        || (filter.disable_loopfilters_across_tiles
            && (geometry.tile_rows > 1 || geometry.tile_cols > 1))
}
fn read_filter_frame_enable<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    disabled: bool,
    disabled_reason: &'static str,
    single_picture: bool,
    name: &'static str,
) -> Result<bool> {
    if disabled {
        sr.inferred_bool(name, disabled_reason, false);
        Ok(false)
    } else {
        sr.read_flag_or(!single_picture, name, "single_picture_header_flag", true)
    }
}
pub(crate) fn parse_gdf_params_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    coded_lossless: bool,
    seq: &SequenceHeader,
    geometry: GdfGeometry<'_>,
) -> Result<GdfParams> {
    let filter = &seq.filter;
    sr.in_struct("gdf_params", Some("5.18.7.9"), |sr| {
        if !read_filter_frame_enable(
            sr,
            coded_lossless || !filter.enable_gdf,
            "CodedLossless || !enable_gdf",
            seq.general.single_picture_header_flag,
            "gdf_frame_enable",
        )? {
            return Ok(GdfParams {
                gdf_frame_enable: false,
                gdf_per_block: None,
                gdf_pic_qc_idx: None,
                gdf_pic_scale_idx: None,
            });
        }
        Ok(GdfParams {
            gdf_frame_enable: true,
            gdf_per_block: Some(sr.read_flag_or(
                gdf_per_block_is_coded(filter, geometry),
                "gdf_per_block",
                "!gdf_per_block_is_coded",
                false,
            )?),
            gdf_pic_qc_idx: Some(sr.read_bits_u8("gdf_pic_qc_idx", 2)?),
            gdf_pic_scale_idx: Some(sr.read_bits_u8("gdf_pic_scale_idx", 2)?),
        })
    })
}
pub(crate) fn parse_cdef_params_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    coded_lossless: bool,
    seq: &SequenceHeader,
) -> Result<CdefParams> {
    let filter = &seq.filter;
    let num_planes = seq.num_planes();
    sr.in_struct("cdef_params", Some("5.18.7.10"), |sr| {
        if !read_filter_frame_enable(
            sr,
            coded_lossless || !filter.enable_cdef,
            "CodedLossless || !enable_cdef",
            seq.general.single_picture_header_flag,
            "cdef_frame_enable",
        )? {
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
        let skip = match filter.cdef_on_skip_txfm {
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
        let mut strengths = CdefStrengthSets::empty();
        for i in 0..usize::from(cdef_strengths) {
            let set = sr.in_loop_item("i", i, |sr| {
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
            let _ = strengths.0.push(set);
        }
        Ok(CdefParams {
            cdef_frame_enable: true,
            cdef_damping: Some(cdef_damping),
            cdef_strengths: Some(cdef_strengths),
            cdef_on_skip_txfm_frame_enable: Some(skip),
            strengths,
        })
    })
}
fn read_cdef_strength<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    pri_zero: &'static str,
    pri_name: &'static str,
    sec_name: &'static str,
) -> Result<(u8, u8)> {
    let zero = sr.read_flag(pri_zero)?;
    let pri = sr.read_bits_u8_or(!zero, pri_name, 4, "pri_strength_zero", 0)?;
    let sec = sr.read_bits_u8(sec_name, 2)?;
    Ok((pri, if sec == 3 { 4 } else { sec }))
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::headers::sequence::{ChromaFormatIdc, SequenceHeaderId};
    use crate::hls::{MfhId, MultiFrameHeaderRecord};
    use crate::test_bits::{bits_bytes, parse_bits, reader_at_zero, tbits};
    use crate::test_support::{base_geometry, base_seq};
    fn base_filter() -> SequenceHeader {
        let mut seq = base_seq();
        let f = &mut seq.filter;
        (f.enable_cdef, f.enable_gdf, f.cdef_on_skip_txfm) = (true, true, CdefOnSkipTxfm::Adaptive);
        seq
    }
    fn mfh_deblock(update: bool, apply: [bool; 4]) -> MultiFrameHeaderRecord {
        let mut rec = MultiFrameHeaderRecord::minimal(MfhId::from_raw(1), SequenceHeaderId::ZERO);
        (
            rec.mfh_deblocking_filter_update,
            rec.mfh_apply_deblocking_filter,
        ) = (update, apply);
        rec
    }
    #[test]
    fn deblocking_inter_reads_allow_df_sub_pu_before_apply() {
        let d = bits_bytes(|b| b.raw("110000"));
        let mut r = reader_at_zero(&d);
        let p = parse_deblocking_filter_params(&mut r, false, 3, 0, true, None).unwrap();
        assert_eq!(
            (
                p.allow_df_sub_pu,
                p.apply_deblocking_filter,
                r.consumed_bits()
            ),
            (true, [true, false, false, false], 6)
        );
    }
    #[test]
    fn deblocking_intra_skips_allow_df_sub_pu() {
        let d = bits_bytes(|b| b.raw("10000"));
        let mut r = reader_at_zero(&d);
        let p = parse_deblocking_filter_params(&mut r, false, 3, 0, false, None).unwrap();
        assert_eq!(
            (
                p.allow_df_sub_pu,
                p.apply_deblocking_filter,
                r.consumed_bits()
            ),
            (false, [true, false, false, false], 5)
        );
    }
    #[test]
    fn deblocking_oversized_df_par_bits_is_structured_error_not_panic() {
        for v in [31u8, 32, 200, u8::MAX] {
            assert!(matches!(
                parse_deblocking_filter_params(
                    &mut reader_at_zero(&[0xFF; 16]),
                    false,
                    1,
                    v,
                    false,
                    None
                ),
                Err(Error::BitWidthTooLarge { .. })
            ));
        }
    }
    #[test]
    fn deblocking_direct_mfh_mono_width_and_eof_cases() {
        let mut r = reader_at_zero(&[]);
        let p = parse_deblocking_filter_params(&mut r, true, 3, 0, false, None).unwrap();
        assert_eq!(
            (p.apply_deblocking_filter, p.df_delta_q, r.consumed_bits()),
            ([false; 4], [0; 4], 0)
        );
        let p = parse_bits(
            |b| tbits! { b; raw("10101"), f(3, 2), bit(1), f(0, 2) },
            |r| parse_deblocking_filter_params(r, false, 3, 0, false, None),
        )
        .unwrap();
        assert_eq!(
            (
                p.apply_deblocking_filter,
                p.df_delta_q_present,
                p.df_delta_q
            ),
            (
                [true, false, true, false],
                [true, false, true, false],
                [1, 0, -2, 0]
            )
        );
        let p = parse_bits(
            |b| tbits! { b; raw("111"), f(3, 2), bit(0) },
            |r| parse_deblocking_filter_params(r, false, 1, 0, false, None),
        )
        .unwrap();
        assert_eq!(
            (
                p.apply_deblocking_filter,
                p.df_delta_q_present,
                p.df_delta_q
            ),
            (
                [true, true, false, false],
                [true, false, false, false],
                [1, 1, 0, 0]
            )
        );
        let p = parse_bits(
            |b| b.raw("1100"),
            |r| parse_deblocking_filter_params(r, false, 1, 0, false, None),
        )
        .unwrap();
        assert_eq!(
            (p.apply_deblocking_filter, p.df_delta_q),
            ([true, true, false, false], [0; 4])
        );
        let m1 = mfh_deblock(true, [true, false, true, true]);
        let d1 = bits_bytes(|b| b.raw("000"));
        let mut r1 = reader_at_zero(&d1);
        let p = parse_deblocking_filter_params(&mut r1, false, 3, 0, false, Some(&m1)).unwrap();
        assert_eq!(
            (p.apply_deblocking_filter, p.df_delta_q, r1.consumed_bits()),
            ([true, false, true, true], [0; 4], 3)
        );
        let m2 = mfh_deblock(false, [true; 4]);
        let d2 = bits_bytes(|b| b.raw("00"));
        let mut r2 = reader_at_zero(&d2);
        let p = parse_deblocking_filter_params(&mut r2, false, 3, 0, false, Some(&m2)).unwrap();
        assert_eq!(
            (p.apply_deblocking_filter, r2.consumed_bits()),
            ([false; 4], 2)
        );
        for sub in [false, true] {
            assert!(matches!(
                parse_deblocking_filter_params(&mut reader_at_zero(&[]), false, 3, 0, sub, None),
                Err(Error::UnexpectedEof { .. })
            ));
        }
        assert_eq!(
            parse_bits(
                |b| tbits! { b; raw("101"), f(20, 5) },
                |r| parse_deblocking_filter_params(r, false, 1, 3, false, None)
            )
            .unwrap()
            .df_delta_q[0],
            4
        );
        assert_eq!(
            parse_bits(
                |b| tbits! { b; raw("101"), f(1, 32) },
                |r| parse_deblocking_filter_params(r, false, 1, 30, false, None)
            )
            .unwrap()
            .df_delta_q[0],
            (1i64 - (1i64 << 31)) as i32
        );
    }
    #[test]
    fn interpolation_filter_switchable_reads_one_bit() {
        let d = bits_bytes(|b| b.bit(1));
        let mut r = reader_at_zero(&d);
        assert_eq!(
            (
                read_interpolation_filter(&mut r).unwrap(),
                r.consumed_bits()
            ),
            (InterpolationFilter::Switchable, 1)
        );
    }
    #[test]
    fn interpolation_filter_fixed_reads_two_bit_code() {
        for (code, exp) in [
            (0u32, InterpolationFilter::Eighttap),
            (1, InterpolationFilter::EighttapSmooth),
            (2, InterpolationFilter::EighttapSharp),
            (3, InterpolationFilter::Bilinear),
        ] {
            let d = bits_bytes(|b| tbits! { b; bit(0), f(code, 2) });
            let mut r = reader_at_zero(&d);
            assert_eq!(
                (
                    read_interpolation_filter(&mut r).unwrap(),
                    r.consumed_bits()
                ),
                (exp, 3)
            );
        }
    }
    #[test]
    fn interpolation_filter_eof_is_structured_error() {
        assert!(matches!(
            read_interpolation_filter(&mut reader_at_zero(&[])),
            Err(Error::UnexpectedEof { .. })
        ));
    }
    #[test]
    fn gdf_params_and_cdef_cases() {
        assert!(
            !parse_gdf_params(
                &mut reader_at_zero(&[]),
                true,
                &base_filter(),
                base_geometry()
            )
            .unwrap()
            .gdf_frame_enable
        );
        let mut no_gdf = base_filter();
        no_gdf.filter.enable_gdf = false;
        assert!(
            !parse_gdf_params(&mut reader_at_zero(&[]), false, &no_gdf, base_geometry())
                .unwrap()
                .gdf_frame_enable
        );
        let mut seq_sp = base_filter();
        seq_sp.general.single_picture_header_flag = true;
        let g = parse_bits(
            |b| tbits! { b; bit(1), f(2, 2), f(1, 2) },
            |r| parse_gdf_params(r, false, &seq_sp, base_geometry()),
        )
        .unwrap();
        assert_eq!(
            (
                g.gdf_frame_enable,
                g.gdf_per_block,
                g.gdf_pic_qc_idx,
                g.gdf_pic_scale_idx
            ),
            (true, Some(true), Some(2), Some(1))
        );
        let g0 = parse_bits(
            |b| b.bit(0),
            |r| parse_gdf_params(r, false, &base_filter(), base_geometry()),
        )
        .unwrap();
        assert!(!g0.gdf_frame_enable && g0.gdf_per_block.is_none());
        let small = GdfGeometry {
            mi_cols: 32,
            mi_rows: 32,
            ..base_geometry()
        };
        let d = bits_bytes(|b| tbits! { b; bit(1), f(0, 2), f(0, 2) });
        let mut rd = reader_at_zero(&d);
        assert_eq!(
            (
                parse_gdf_params(&mut rd, false, &base_filter(), small)
                    .unwrap()
                    .gdf_per_block,
                rd.consumed_bits()
            ),
            (Some(false), 5)
        );
        assert!(matches!(
            parse_gdf_params(
                &mut reader_at_zero(&[]),
                false,
                &base_filter(),
                base_geometry()
            ),
            Err(Error::UnexpectedEof { .. })
        ));
        assert!(
            !parse_cdef_params(&mut reader_at_zero(&[]), true, &base_filter())
                .unwrap()
                .cdef_frame_enable
        );
        let mut no_cdef = base_filter();
        no_cdef.filter.enable_cdef = false;
        assert!(
            !parse_cdef_params(&mut reader_at_zero(&[]), false, &no_cdef)
                .unwrap()
                .cdef_frame_enable
        );
        let cdef = parse_bits(|b| tbits! { b; bit(1), f(1, 2), f(1, 3), raw("10"), f(9, 4), f(3, 2), bit(1), f(2, 2), bit(1), f(1, 2), bit(0), f(5, 4), f(3, 2) }, |r| parse_cdef_params(r, false, &base_filter())).unwrap();
        let s = cdef.strengths.as_slice();
        assert_eq!(
            (
                cdef.cdef_damping,
                cdef.cdef_strengths,
                cdef.cdef_on_skip_txfm_frame_enable,
                s.len()
            ),
            (Some(4), Some(2), Some(true), 2)
        );
        assert_eq!(
            (
                s[0].y_pri_strength,
                s[0].y_sec_strength,
                s[0].uv_pri_strength,
                s[0].uv_sec_strength,
                s[1].y_pri_strength,
                s[1].y_sec_strength,
                s[1].uv_pri_strength,
                s[1].uv_sec_strength
            ),
            (9, 4, 0, 2, 0, 1, 5, 4)
        );
        let cdef = parse_bits(
            |b| {
                tbits! { b; f(0, 2), f(7, 3), bit(1) }
                for _ in 0..MAX_CDEF_STRENGTH_SETS {
                    tbits! { b; bit(1), f(0, 2), bit(1), f(0, 2) }
                }
            },
            |r| parse_cdef_params(r, false, &seq_sp),
        )
        .unwrap();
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
        let mut mono = base_filter();
        mono.general.chroma_format_idc = ChromaFormatIdc::Monochrome;
        let cm = parse_bits(
            |b| tbits! { b; bit(1), f(0, 2), f(0, 3), raw("10"), f(7, 4), f(1, 2) },
            |r| parse_cdef_params(r, false, &mono),
        )
        .unwrap();
        assert_eq!(
            (
                cm.strengths.as_slice()[0].y_pri_strength,
                cm.strengths.as_slice()[0].uv_pri_strength
            ),
            (7, 0)
        );
        let skip_data = bits_bytes(
            |b| tbits! { b; bit(1), f(0, 2), f(0, 3), bit(1), f(0, 2), bit(1), f(0, 2) },
        );
        for (mode, exp) in [
            (CdefOnSkipTxfm::AlwaysOn, true),
            (CdefOnSkipTxfm::Disabled, false),
        ] {
            let mut seq = base_filter();
            seq.filter.cdef_on_skip_txfm = mode;
            assert_eq!(
                parse_cdef_params(&mut reader_at_zero(&skip_data), false, &seq)
                    .unwrap()
                    .cdef_on_skip_txfm_frame_enable,
                Some(exp)
            );
        }
        let csp = parse_bits(
            |b| tbits! { b; f(0, 2), f(0, 3), raw("11"), f(0, 2), bit(1), f(0, 2) },
            |r| parse_cdef_params(r, false, &seq_sp),
        )
        .unwrap();
        assert!(csp.cdef_frame_enable && csp.cdef_strengths == Some(1));
        assert!(matches!(
            parse_cdef_params(&mut reader_at_zero(&[]), false, &base_filter()),
            Err(Error::UnexpectedEof { .. })
        ));
        assert!(matches!(
            parse_bits(
                |b| tbits! { b; bit(1), f(0, 2), f(7, 3), raw("11") },
                |r| parse_cdef_params(r, false, &base_filter())
            ),
            Err(Error::UnexpectedEof { .. })
        ));
    }
}
#[cfg(test)]
mod proptests {
    use super::*;
    use crate::headers::sequence::{CdefOnSkipTxfm, ChromaFormatIdc, SequenceHeaderId};
    use crate::hls::{MfhId, MultiFrameHeaderRecord};
    use crate::test_bits::reader_at_zero;
    use crate::test_support::base_seq;
    use proptest::prelude::*;
    proptest! {
        #[test]
        fn filtering_parsers_never_panic(
            data in proptest::collection::vec(any::<u8>(), 0..48),
            flags in any::<(bool, bool, bool, bool, bool, bool, bool)>(),
            num_planes in prop_oneof![Just(1u8), Just(3u8)],
            df_par in any::<u8>(),
            mfh in proptest::option::of((any::<bool>(), any::<[bool; 4]>())),
            sb_size in prop_oneof![Just(SuperblockSize::Block64x64), Just(SuperblockSize::Block128x128), Just(SuperblockSize::Block256x256)],
            skip_txfm in prop_oneof![Just(CdefOnSkipTxfm::Adaptive), Just(CdefOnSkipTxfm::AlwaysOn), Just(CdefOnSkipTxfm::Disabled)],
            dims in (0u32..=65536, 0u32..=65536, 1u32..=64, 1u32..=64),
            starts in (proptest::collection::vec(0u32..=65536, 0..=64), proptest::collection::vec(0u32..=65536, 0..=64)),
        ) {
            let (lossless, enable_gdf, gdf_sb, dis_lf, sp, read_sub_pu, mono) = flags;
            let rec = mfh.map(|(u, a)| {
                let mut m = MultiFrameHeaderRecord::minimal(MfhId::from_raw(1), SequenceHeaderId::ZERO);
                (m.mfh_deblocking_filter_update, m.mfh_apply_deblocking_filter) = (u, a);
                m
            });
            let _ = parse_deblocking_filter_params(&mut reader_at_zero(&data), lossless, num_planes, df_par, read_sub_pu, rec.as_ref());
            let mut seq = base_seq();
            seq.general.single_picture_header_flag = sp;
            seq.general.chroma_format_idc = if mono { ChromaFormatIdc::Monochrome } else { ChromaFormatIdc::Yuv420 };
            let f = &mut seq.filter;
            (f.enable_cdef, f.enable_gdf, f.gdf_unit_matches_sb_size, f.disable_loopfilters_across_tiles, f.cdef_on_skip_txfm) =
                (enable_gdf, enable_gdf, gdf_sb, dis_lf, skip_txfm);
            let geom = GdfGeometry { sb_size, mi_cols: dims.0, mi_rows: dims.1, tile_cols: dims.2, tile_rows: dims.3, mi_col_starts: &starts.0, mi_row_starts: &starts.1 };
            let _ = parse_gdf_params(&mut reader_at_zero(&data), lossless, &seq, geom);
            let _ = parse_cdef_params(&mut reader_at_zero(&data), lossless, &seq);
        }
    }
}
