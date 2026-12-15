// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 frame-header loop-filter writers (§ 5.18.5.2 / § 5.18.7.9 / § 5.18.7.10, `ENC-BITSTREAM-WRITER`).

use crate::write::guard::{WriteError, WriteResult, reject_fh};
use splot_core::headers::frame::{
    CdefParams, DeblockingFilterParams, GdfGeometry, GdfParams, MAX_CDEF_STRENGTH_SETS,
    gdf_per_block_is_coded,
};
use splot_core::headers::sequence::{CdefOnSkipTxfm, SequenceHeader};
use splot_core::hls::MultiFrameHeaderRecord;
use splot_core::write::BitWriter;

const CDEF_DAMPING_MIN: u8 = 3;
const CDEF_DAMPING_MAX: u8 = 6;
const CDEF_STRENGTHS_MIN: u8 = 1;
const CDEF_PRI_STRENGTH_MAX_PLUS_1: u8 = 16;
const GDF_IDX_MAX_PLUS_1: u8 = 4;

/// Writes `deblocking_filter_params()` (AV2 v1.0.0 § 5.18.5.2), the inverse of [`splot_core::headers::frame::parse_deblocking_filter_params`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_deblocking_filter_params(
    writer: &mut BitWriter,
    params: &DeblockingFilterParams,
    coded_lossless: bool,
    num_planes: u8,
    df_par_bits_minus_2: u8,
    write_allow_df_sub_pu: bool,
    mfh: Option<&MultiFrameHeaderRecord>,
) -> WriteResult<()> {
    writer.draft(|w| {
        reject_fh(
            params.allow_df_sub_pu && (coded_lossless || !write_allow_df_sub_pu),
            "allow_df_sub_pu",
        )?;
        if coded_lossless {
            return reject_fh(
                params.apply_deblocking_filter != [false; 4]
                    || params.df_delta_q_present != [false; 4]
                    || params.df_delta_q != [0; 4],
                "deblocking_coded_lossless",
            );
        }
        let df_par_bits = u32::from(df_par_bits_minus_2) + 2;
        if df_par_bits > 32 {
            return Err(WriteError::BitWidthTooLarge {
                requested: df_par_bits,
                max: 32,
            });
        }
        let half = 1i64 << (df_par_bits - 1);
        let max = (1i64 << df_par_bits) - 1;
        if write_allow_df_sub_pu {
            w.write_flag(params.allow_df_sub_pu)?;
        }
        let apply = params.apply_deblocking_filter;
        let chroma_pair_coded = num_planes > 1 && (apply[0] || apply[1]);
        if let Some(view) = mfh.filter(|v| v.mfh_deblocking_filter_update) {
            let mut derived = [
                view.mfh_apply_deblocking_filter[0],
                view.mfh_apply_deblocking_filter[1],
                false,
                false,
            ];
            if num_planes > 1 && (derived[0] || derived[1]) {
                derived[2] = view.mfh_apply_deblocking_filter[2];
                derived[3] = view.mfh_apply_deblocking_filter[3];
            }
            reject_fh(apply != derived, "apply_deblocking_filter")?;
        } else {
            w.write_flag(apply[0])?;
            w.write_flag(apply[1])?;
            if chroma_pair_coded {
                w.write_flag(apply[2])?;
                w.write_flag(apply[3])?;
            } else {
                reject_fh(apply[2] || apply[3], "apply_deblocking_filter_chroma")?;
            }
        }
        for (i, &on) in apply.iter().enumerate() {
            if !on {
                reject_fh(
                    params.df_delta_q_present[i] || params.df_delta_q[i] != 0,
                    "df_delta_q",
                )?;
                continue;
            }
            w.write_flag(params.df_delta_q_present[i])?;
            if params.df_delta_q_present[i] {
                let raw = i64::from(params.df_delta_q[i]) + half;
                reject_fh(raw < 0 || raw > max, "df_delta_q")?;
                w.write_bits(raw as u32, df_par_bits)?;
            } else {
                let inferred = if i == 1 { params.df_delta_q[0] } else { 0 };
                reject_fh(params.df_delta_q[i] != inferred, "df_delta_q")?;
            }
        }
        Ok(())
    })
}

/// Writes `gdf_params()` (AV2 v1.0.0 § 5.18.7.9), the inverse of [`splot_core::headers::frame::parse_gdf_params`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_gdf_params(
    writer: &mut BitWriter,
    params: &GdfParams,
    coded_lossless: bool,
    seq: &SequenceHeader,
    geometry: GdfGeometry<'_>,
) -> WriteResult<()> {
    writer.draft(|w| {
        let filter = seq
            .filter
            .as_ref()
            .ok_or(WriteError::UnwritableSequenceHeader {
                feature: "AV2-5.4.10-SEQUENCE-FILTER-CONFIG",
            })?;
        if coded_lossless || !filter.enable_gdf {
            return reject_fh(
                params.gdf_frame_enable
                    || params.gdf_per_block.is_some()
                    || params.gdf_pic_qc_idx.is_some()
                    || params.gdf_pic_scale_idx.is_some(),
                "gdf_disabled",
            );
        }
        if seq.general.single_picture_header_flag {
            reject_fh(!params.gdf_frame_enable, "gdf_frame_enable")?;
        } else {
            w.write_flag(params.gdf_frame_enable)?;
        }
        if !params.gdf_frame_enable {
            return reject_fh(
                params.gdf_per_block.is_some()
                    || params.gdf_pic_qc_idx.is_some()
                    || params.gdf_pic_scale_idx.is_some(),
                "gdf_frame_disabled",
            );
        }
        let (Some(per_block), Some(qc_idx), Some(scale_idx)) = (
            params.gdf_per_block,
            params.gdf_pic_qc_idx,
            params.gdf_pic_scale_idx,
        ) else {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "gdf_frame_enabled",
            });
        };
        if gdf_per_block_is_coded(filter, geometry) {
            w.write_flag(per_block)?;
        } else {
            reject_fh(per_block, "gdf_per_block")?;
        }
        reject_fh(qc_idx >= GDF_IDX_MAX_PLUS_1, "gdf_pic_qc_idx")?;
        reject_fh(scale_idx >= GDF_IDX_MAX_PLUS_1, "gdf_pic_scale_idx")?;
        w.write_bits_u8(qc_idx, 2)?;
        w.write_bits_u8(scale_idx, 2)
    })
}

/// Writes `cdef_params()` (AV2 v1.0.0 § 5.18.7.10), the inverse of [`splot_core::headers::frame::parse_cdef_params`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_cdef_params(
    writer: &mut BitWriter,
    params: &CdefParams,
    coded_lossless: bool,
    seq: &SequenceHeader,
) -> WriteResult<()> {
    writer.draft(|w| {
        let filter = seq
            .filter
            .as_ref()
            .ok_or(WriteError::UnwritableSequenceHeader {
                feature: "AV2-5.4.10-SEQUENCE-FILTER-CONFIG",
            })?;
        let num_planes = seq.num_planes();
        if coded_lossless || !filter.enable_cdef {
            return reject_fh(
                params.cdef_frame_enable
                    || params.cdef_damping.is_some()
                    || params.cdef_strengths.is_some()
                    || params.cdef_on_skip_txfm_frame_enable.is_some()
                    || !params.strengths.is_empty(),
                "cdef_disabled",
            );
        }
        if seq.general.single_picture_header_flag {
            reject_fh(!params.cdef_frame_enable, "cdef_frame_enable")?;
        } else {
            w.write_flag(params.cdef_frame_enable)?;
        }
        if !params.cdef_frame_enable {
            return reject_fh(
                params.cdef_damping.is_some()
                    || params.cdef_strengths.is_some()
                    || params.cdef_on_skip_txfm_frame_enable.is_some()
                    || !params.strengths.is_empty(),
                "cdef_frame_disabled",
            );
        }
        let (Some(damping), Some(strengths), Some(on_skip)) = (
            params.cdef_damping,
            params.cdef_strengths,
            params.cdef_on_skip_txfm_frame_enable,
        ) else {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "cdef_frame_enabled",
            });
        };
        reject_fh(
            !(CDEF_DAMPING_MIN..=CDEF_DAMPING_MAX).contains(&damping),
            "cdef_damping",
        )?;
        reject_fh(
            strengths < CDEF_STRENGTHS_MIN || usize::from(strengths) > MAX_CDEF_STRENGTH_SETS,
            "cdef_strengths",
        )?;
        reject_fh(
            params.strengths.len() != usize::from(strengths),
            "cdef_strengths_len",
        )?;
        w.write_bits_u8(damping - CDEF_DAMPING_MIN, 2)?;
        w.write_bits_u8(strengths - CDEF_STRENGTHS_MIN, 3)?;
        match filter.cdef_on_skip_txfm {
            CdefOnSkipTxfm::Adaptive => w.write_flag(on_skip)?,
            CdefOnSkipTxfm::AlwaysOn => reject_fh(!on_skip, "cdef_on_skip_txfm_frame_enable")?,
            CdefOnSkipTxfm::Disabled => reject_fh(on_skip, "cdef_on_skip_txfm_frame_enable")?,
        }
        for set in &params.strengths {
            write_cdef_pri_strength(w, set.y_pri_strength)?;
            write_cdef_sec_strength(w, set.y_sec_strength)?;
            if num_planes > 1 {
                write_cdef_pri_strength(w, set.uv_pri_strength)?;
                write_cdef_sec_strength(w, set.uv_sec_strength)?;
            } else {
                reject_fh(
                    set.uv_pri_strength != 0 || set.uv_sec_strength != 0,
                    "cdef_uv_monochrome",
                )?;
            }
        }
        Ok(())
    })
}

fn write_cdef_pri_strength(w: &mut BitWriter, s: u8) -> WriteResult<()> {
    reject_fh(s >= CDEF_PRI_STRENGTH_MAX_PLUS_1, "cdef_pri_strength")?;
    if s == 0 {
        w.write_bit(1)
    } else {
        w.write_bit(0)?;
        w.write_bits_u8(s, 4)
    }
}

fn write_cdef_sec_strength(w: &mut BitWriter, s: u8) -> WriteResult<()> {
    reject_fh(!matches!(s, 0 | 1 | 2 | 4), "cdef_sec_strength")?;
    w.write_bits_u8(if s == 4 { 3 } else { s }, 2)
}

#[cfg(test)]
#[path = "frame_filters_proptests.rs"]
mod proptests;
#[cfg(test)]
#[path = "frame_filters_tests.rs"]
mod tests;
