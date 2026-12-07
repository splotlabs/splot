// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 frame-header **loop-filter** writers (`ENC-BITSTREAM-WRITER`) — the inverses of the
//! § 5.18.5.2 / § 5.18.7.9 / § 5.18.7.10 loop-filter parsers in
//! [`crate::headers::frame`]:

use crate::headers::frame::{
    CdefParams, DeblockingFilterParams, GdfGeometry, GdfParams, MAX_CDEF_STRENGTH_SETS,
    gdf_per_block_is_coded,
};
use crate::headers::sequence::{CdefOnSkipTxfm, SequenceHeader};
use crate::hls::MultiFrameHeaderRecord;
use crate::write::bit_writer::BitWriter;
use crate::write::error::{WriteError, WriteResult};

const CDEF_DAMPING_MIN: u8 = 3;
const CDEF_DAMPING_MAX: u8 = 6;
const CDEF_STRENGTHS_MIN: u8 = 1;
const CDEF_PRI_STRENGTH_MAX_PLUS_1: u8 = 16;
const GDF_IDX_MAX_PLUS_1: u8 = 4;

/// Writes `deblocking_filter_params()` (AV2 v1.0.0 § 5.18.5.2, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18-5-2`), the inverse of [`crate::headers::frame::parse_deblocking_filter_params`].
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
    if params.allow_df_sub_pu && (coded_lossless || !write_allow_df_sub_pu) {
        return Err(WriteError::NonCanonicalFrameHeader {
            what: "allow_df_sub_pu",
        });
    }
    let plan =
        check_deblocking_encodable(params, coded_lossless, num_planes, df_par_bits_minus_2, mfh)?;
    if coded_lossless {
        return Ok(());
    }
    if write_allow_df_sub_pu {
        writer.write_flag(params.allow_df_sub_pu)?;
    }

    if !plan.use_mfh_update {
        writer.write_flag(params.apply_deblocking_filter[0])?;
        writer.write_flag(params.apply_deblocking_filter[1])?;
        if plan.chroma_pair_coded {
            writer.write_flag(params.apply_deblocking_filter[2])?;
            writer.write_flag(params.apply_deblocking_filter[3])?;
        }
    }

    for (i, &apply) in params.apply_deblocking_filter.iter().enumerate() {
        if apply {
            writer.write_flag(params.df_delta_q_present[i])?;
            if params.df_delta_q_present[i] {
                let raw = (i64::from(params.df_delta_q[i]) + plan.half) as u32;
                writer.write_bits(raw, plan.df_par_bits)?;
            }
        }
    }
    Ok(())
}

struct DeblockingPlan {
    /// `mfh.is_some_and(|v| v.mfh_deblocking_filter_update)`: on the MFH-update arm the apply
    /// flags are copied with no bits read.
    use_mfh_update: bool,
    /// `num_planes > 1 && (apply[0] || apply[1])`: whether the chroma `apply` pair is coded
    /// (direct arm only).
    chroma_pair_coded: bool,
    /// `dfParBits = df_par_bits_minus_2 + 2` (the `f(dfParBits)` width).
    df_par_bits: u32,
    /// `1 << (dfParBits - 1)`, the `DfDeltaQ` offset, computed in `i64`.
    half: i64,
}

fn check_deblocking_encodable(
    params: &DeblockingFilterParams,
    coded_lossless: bool,
    num_planes: u8,
    df_par_bits_minus_2: u8,
    mfh: Option<&MultiFrameHeaderRecord>,
) -> WriteResult<DeblockingPlan> {
    if coded_lossless {
        if params.apply_deblocking_filter != [false; 4]
            || params.df_delta_q_present != [false; 4]
            || params.df_delta_q != [0; 4]
        {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "deblocking_coded_lossless",
            });
        }
        return Ok(DeblockingPlan {
            use_mfh_update: false,
            chroma_pair_coded: false,
            df_par_bits: 0,
            half: 0,
        });
    }

    let df_par_bits = u32::from(df_par_bits_minus_2) + 2;
    if df_par_bits > 32 {
        return Err(WriteError::BitWidthTooLarge {
            requested: df_par_bits,
            max: 32,
        });
    }
    let half = 1i64 << (df_par_bits - 1);

    let use_mfh_update = mfh.is_some_and(|view| view.mfh_deblocking_filter_update);
    let chroma_pair_coded =
        num_planes > 1 && (params.apply_deblocking_filter[0] || params.apply_deblocking_filter[1]);
    if let Some(view) = mfh.filter(|view| view.mfh_deblocking_filter_update) {
        let mut derived = [false; 4];
        derived[0] = view.mfh_apply_deblocking_filter[0];
        derived[1] = view.mfh_apply_deblocking_filter[1];
        if num_planes > 1 && (derived[0] || derived[1]) {
            derived[2] = view.mfh_apply_deblocking_filter[2];
            derived[3] = view.mfh_apply_deblocking_filter[3];
        }
        if params.apply_deblocking_filter != derived {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "apply_deblocking_filter",
            });
        }
    } else if !chroma_pair_coded
        && (params.apply_deblocking_filter[2] || params.apply_deblocking_filter[3])
    {
        // Direct arm: when the chroma pair is not coded the parser leaves apply[2]/apply[3]
        // at their inferred 0; a stored `true` could not have been produced.
        return Err(WriteError::NonCanonicalFrameHeader {
            what: "apply_deblocking_filter_chroma",
        });
    }

    for (i, &apply) in params.apply_deblocking_filter.iter().enumerate() {
        if apply {
            if params.df_delta_q_present[i] {
                let raw = i64::from(params.df_delta_q[i]) + half;
                let max = (1i64 << df_par_bits) - 1;
                if raw < 0 || raw > max {
                    return Err(WriteError::NonCanonicalFrameHeader { what: "df_delta_q" });
                }
            } else {
                let inferred = if i == 1 { params.df_delta_q[0] } else { 0 };
                if params.df_delta_q[i] != inferred {
                    return Err(WriteError::NonCanonicalFrameHeader { what: "df_delta_q" });
                }
            }
        } else if params.df_delta_q_present[i] || params.df_delta_q[i] != 0 {
            return Err(WriteError::NonCanonicalFrameHeader { what: "df_delta_q" });
        }
    }

    Ok(DeblockingPlan {
        use_mfh_update,
        chroma_pair_coded,
        df_par_bits,
        half,
    })
}

/// Writes `gdf_params()` (AV2 v1.0.0 § 5.18.7.9, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18-7-9`), the inverse of [`crate::headers::frame::parse_gdf_params`].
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
    let filter = seq
        .filter
        .as_ref()
        .ok_or(WriteError::UnwritableSequenceHeader {
            feature: "AV2-5.4.10-SEQUENCE-FILTER-CONFIG",
        })?;
    let per_block_coded = check_gdf_encodable(*params, coded_lossless, seq, geometry)?;

    if coded_lossless || !filter.enable_gdf {
        return Ok(());
    }

    if !seq.general.single_picture_header_flag {
        writer.write_flag(params.gdf_frame_enable)?;
    }
    if !params.gdf_frame_enable {
        return Ok(());
    }

    if let (true, Some(per_block)) = (per_block_coded, params.gdf_per_block) {
        writer.write_flag(per_block)?;
    }
    if let Some(qc_idx) = params.gdf_pic_qc_idx {
        writer.write_bits_u8(qc_idx, 2)?;
    }
    if let Some(scale_idx) = params.gdf_pic_scale_idx {
        writer.write_bits_u8(scale_idx, 2)?;
    }
    Ok(())
}

fn check_gdf_encodable(
    params: GdfParams,
    coded_lossless: bool,
    seq: &SequenceHeader,
    geometry: GdfGeometry<'_>,
) -> WriteResult<bool> {
    let filter = seq
        .filter
        .as_ref()
        .ok_or(WriteError::UnwritableSequenceHeader {
            feature: "AV2-5.4.10-SEQUENCE-FILTER-CONFIG",
        })?;
    if coded_lossless || !filter.enable_gdf {
        if params.gdf_frame_enable
            || params.gdf_per_block.is_some()
            || params.gdf_pic_qc_idx.is_some()
            || params.gdf_pic_scale_idx.is_some()
        {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "gdf_disabled",
            });
        }
        return Ok(false);
    }

    if seq.general.single_picture_header_flag && !params.gdf_frame_enable {
        return Err(WriteError::NonCanonicalFrameHeader {
            what: "gdf_frame_enable",
        });
    }

    if !params.gdf_frame_enable {
        if params.gdf_per_block.is_some()
            || params.gdf_pic_qc_idx.is_some()
            || params.gdf_pic_scale_idx.is_some()
        {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "gdf_frame_disabled",
            });
        }
        return Ok(false);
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

    let per_block_coded = gdf_per_block_is_coded(filter, geometry);
    if !per_block_coded && per_block {
        return Err(WriteError::NonCanonicalFrameHeader {
            what: "gdf_per_block",
        });
    }
    if qc_idx >= GDF_IDX_MAX_PLUS_1 {
        return Err(WriteError::NonCanonicalFrameHeader {
            what: "gdf_pic_qc_idx",
        });
    }
    if scale_idx >= GDF_IDX_MAX_PLUS_1 {
        return Err(WriteError::NonCanonicalFrameHeader {
            what: "gdf_pic_scale_idx",
        });
    }
    Ok(per_block_coded)
}

/// Writes `cdef_params()` (AV2 v1.0.0 § 5.18.7.10).
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_cdef_params(
    writer: &mut BitWriter,
    params: &CdefParams,
    coded_lossless: bool,
    seq: &SequenceHeader,
) -> WriteResult<()> {
    let filter = seq
        .filter
        .as_ref()
        .ok_or(WriteError::UnwritableSequenceHeader {
            feature: "AV2-5.4.10-SEQUENCE-FILTER-CONFIG",
        })?;
    let num_planes = seq.num_planes();
    check_cdef_encodable(params, coded_lossless, seq)?;

    if coded_lossless || !filter.enable_cdef {
        return Ok(());
    }

    if !seq.general.single_picture_header_flag {
        writer.write_flag(params.cdef_frame_enable)?;
    }
    if !params.cdef_frame_enable {
        return Ok(());
    }

    if let Some(damping) = params.cdef_damping {
        writer.write_bits_u8(damping - CDEF_DAMPING_MIN, 2)?;
    }
    if let Some(strengths) = params.cdef_strengths {
        writer.write_bits_u8(strengths - CDEF_STRENGTHS_MIN, 3)?;
    }
    if let (CdefOnSkipTxfm::Adaptive, Some(on_skip)) = (
        filter.cdef_on_skip_txfm,
        params.cdef_on_skip_txfm_frame_enable,
    ) {
        writer.write_flag(on_skip)?;
    }

    for set in &params.strengths {
        write_cdef_pri_strength(writer, set.y_pri_strength)?;
        write_cdef_sec_strength(writer, set.y_sec_strength)?;
        if num_planes > 1 {
            write_cdef_pri_strength(writer, set.uv_pri_strength)?;
            write_cdef_sec_strength(writer, set.uv_sec_strength)?;
        }
    }
    Ok(())
}

fn write_cdef_pri_strength(writer: &mut BitWriter, strength: u8) -> WriteResult<()> {
    if strength == 0 {
        writer.write_bit(1)
    } else {
        writer.write_bit(0)?;
        writer.write_bits_u8(strength, 4)
    }
}

fn write_cdef_sec_strength(writer: &mut BitWriter, strength: u8) -> WriteResult<()> {
    let coded = if strength == 4 { 3 } else { strength };
    writer.write_bits_u8(coded, 2)
}

fn check_cdef_encodable(
    params: &CdefParams,
    coded_lossless: bool,
    seq: &SequenceHeader,
) -> WriteResult<()> {
    let filter = seq
        .filter
        .as_ref()
        .ok_or(WriteError::UnwritableSequenceHeader {
            feature: "AV2-5.4.10-SEQUENCE-FILTER-CONFIG",
        })?;
    let num_planes = seq.num_planes();
    if coded_lossless || !filter.enable_cdef {
        if params.cdef_frame_enable
            || params.cdef_damping.is_some()
            || params.cdef_strengths.is_some()
            || params.cdef_on_skip_txfm_frame_enable.is_some()
            || !params.strengths.is_empty()
        {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "cdef_disabled",
            });
        }
        return Ok(());
    }

    if seq.general.single_picture_header_flag && !params.cdef_frame_enable {
        return Err(WriteError::NonCanonicalFrameHeader {
            what: "cdef_frame_enable",
        });
    }

    if !params.cdef_frame_enable {
        if params.cdef_damping.is_some()
            || params.cdef_strengths.is_some()
            || params.cdef_on_skip_txfm_frame_enable.is_some()
            || !params.strengths.is_empty()
        {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "cdef_frame_disabled",
            });
        }
        return Ok(());
    }

    let (Some(damping), Some(strengths), Some(_)) = (
        params.cdef_damping,
        params.cdef_strengths,
        params.cdef_on_skip_txfm_frame_enable,
    ) else {
        return Err(WriteError::NonCanonicalFrameHeader {
            what: "cdef_frame_enabled",
        });
    };

    if !(CDEF_DAMPING_MIN..=CDEF_DAMPING_MAX).contains(&damping) {
        return Err(WriteError::NonCanonicalFrameHeader {
            what: "cdef_damping",
        });
    }
    if strengths < CDEF_STRENGTHS_MIN || usize::from(strengths) > MAX_CDEF_STRENGTH_SETS {
        return Err(WriteError::NonCanonicalFrameHeader {
            what: "cdef_strengths",
        });
    }
    if params.strengths.len() != usize::from(strengths) {
        return Err(WriteError::NonCanonicalFrameHeader {
            what: "cdef_strengths_len",
        });
    }

    check_cdef_on_skip_txfm(
        params.cdef_on_skip_txfm_frame_enable,
        filter.cdef_on_skip_txfm,
    )?;

    for set in &params.strengths {
        check_cdef_pri_strength(set.y_pri_strength)?;
        check_cdef_sec_strength(set.y_sec_strength)?;
        if num_planes > 1 {
            check_cdef_pri_strength(set.uv_pri_strength)?;
            check_cdef_sec_strength(set.uv_sec_strength)?;
        } else if set.uv_pri_strength != 0 || set.uv_sec_strength != 0 {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "cdef_uv_monochrome",
            });
        }
    }
    Ok(())
}

fn check_cdef_on_skip_txfm(value: Option<bool>, arm: CdefOnSkipTxfm) -> WriteResult<()> {
    match (arm, value) {
        (CdefOnSkipTxfm::AlwaysOn, Some(false)) | (CdefOnSkipTxfm::Disabled, Some(true)) => {
            Err(WriteError::NonCanonicalFrameHeader {
                what: "cdef_on_skip_txfm_frame_enable",
            })
        }
        _ => Ok(()),
    }
}

fn check_cdef_pri_strength(strength: u8) -> WriteResult<()> {
    if strength >= CDEF_PRI_STRENGTH_MAX_PLUS_1 {
        return Err(WriteError::NonCanonicalFrameHeader {
            what: "cdef_pri_strength",
        });
    }
    Ok(())
}

fn check_cdef_sec_strength(strength: u8) -> WriteResult<()> {
    if matches!(strength, 0 | 1 | 2 | 4) {
        Ok(())
    } else {
        Err(WriteError::NonCanonicalFrameHeader {
            what: "cdef_sec_strength",
        })
    }
}

#[cfg(test)]
include!("frame_filters_tests.rs");
#[cfg(test)]
include!("frame_filters_proptests.rs");
