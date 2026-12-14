// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 frame-header loop-restoration and CCSO writers (§ 5.18.7.11–12, `ENC-BITSTREAM-WRITER`).

use crate::write::guard::{WriteError, WriteResult, reject_fh};
use splot_core::headers::frame::{
    CCSO_INPUT_INTERVAL, CcsoParams, CcsoPlaneParams, DECODE_NUM_FILTER_CLASSES,
    FrameRestorationType, LrGeometry, LrParams, LrPlaneParams, RESTORATION_TILESIZE_MAX,
    ccso_quant_step, default_restoration_size, lr_plane_tool_table, write_frame_wiener_ns_filter,
};
use splot_core::headers::sequence::{SequenceFilterConfig, SequenceHeader, SuperblockSize};
use splot_core::write::BitWriter;

const CCSO_SCALE_IDX_MAX_PLUS_1: u8 = 4;
const CCSO_QUANT_IDX_MAX_PLUS_1: u8 = 4;
const CCSO_EXT_FILTER_MAX_PLUS_1: u8 = 8;
const CCSO_OFFSET_IDX_MAX: u8 = 7;

/// Writes `lr_params()` (AV2 v1.0.0 § 5.18.7.11), the inverse of [`splot_core::headers::frame::parse_lr_params`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_lr_params(
    writer: &mut BitWriter,
    params: &LrParams,
    coded_lossless: bool,
    num_planes: u8,
    filter: &SequenceFilterConfig,
    geometry: LrGeometry,
) -> WriteResult<()> {
    write_lr_params_for_inter(
        writer,
        params,
        (coded_lossless, num_planes),
        filter,
        geometry,
        LrReferenceFilters::default(),
    )
}

/// The reference state inter `lr_params()` reads (§ 5.18.7.11).
#[derive(Clone, Copy, Debug, Default)]
pub struct LrReferenceFilters<'a> {
    /// `numRefFrames` of § 5.18.7.11.
    pub num_ref_frames: u32,
    /// `numRefFilters` per plane before the § 5.20.10.6 cap.
    pub counts: [usize; 3],
    /// The retained taps of each entry.
    pub taps: [&'a [Option<&'a [i16]>]; 3],
}

/// [`write_lr_params`] for a frame whose references are `refs`, the inverse of [`splot_core::headers::frame::parse_lr_params_for_inter`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_lr_params_for_inter(
    writer: &mut BitWriter,
    params: &LrParams,
    (coded_lossless, num_planes): (bool, u8),
    filter: &SequenceFilterConfig,
    geometry: LrGeometry,
    refs: LrReferenceFilters<'_>,
) -> WriteResult<()> {
    writer.draft(|w| {
        for (plane, p) in params.planes.iter().enumerate() {
            let codes_filters = matches!(
                p.restoration_type,
                FrameRestorationType::WienerNonsep | FrameRestorationType::Switchable
            );
            reject_fh(
                (p.frame_filters_on && !codes_filters)
                    || (!p.frame_filters_on && p.rst_ref_pic_idx.is_some()),
                "lr_frame_filters_on",
            )?;
            reject_fh(
                (p.frame_filters_on && p.rst_ref_pic_idx.is_none())
                    != p.frame_filter_bank.is_some(),
                "lr_frame_filter_bank",
            )?;
            reject_fh(
                p.num_filter_classes.is_some() && !(plane == 0 && p.frame_filters_on),
                "lr_num_filter_classes",
            )?;
        }
        reject_fh(
            geometry.subsampling_x > 1 || geometry.subsampling_y > 1,
            "lr_size",
        )?;
        if coded_lossless || !filter.enable_restoration {
            return reject_fh(
                params.uses_lr
                    || !params.planes.is_empty()
                    || params.loop_restoration_size != default_restoration_size(geometry),
                "lr_disabled",
            );
        }
        reject_fh(
            params.planes.len() != usize::from(num_planes),
            "lr_num_planes",
        )?;
        let (mut uses_luma_lr, mut uses_chroma_lr) = (false, false);
        for (plane, p) in params.planes.iter().enumerate() {
            let (index_to_tool, n) = lr_plane_tool_table(filter, plane > 0);
            let tool = p.restoration_type.to_tool();
            let tool_index = index_to_tool
                .iter()
                .position(|&t| t == tool)
                .filter(|&idx| (idx as u32) < n)
                .ok_or(WriteError::NonCanonicalFrameHeader {
                    what: "lr_tool_index",
                })?;
            if p.restoration_type != FrameRestorationType::None {
                if plane == 0 {
                    uses_luma_lr = true;
                } else {
                    uses_chroma_lr = true;
                }
            }
            w.write_ns(tool_index as u32, n)?;
            if matches!(
                p.restoration_type,
                FrameRestorationType::WienerNonsep | FrameRestorationType::Switchable
            ) {
                w.write_flag(p.frame_filters_on)?;
                if p.frame_filters_on {
                    write_frame_filter_source(w, plane, p, refs.num_ref_frames)?;
                }
            }
        }
        reject_fh(
            params.uses_lr != (uses_luma_lr || uses_chroma_lr),
            "lr_uses_lr",
        )?;
        let max_sub = u32::from(geometry.subsampling_x.max(geometry.subsampling_y));
        if uses_luma_lr {
            let shift = lr_size_to_shift(
                params.loop_restoration_size[0],
                RESTORATION_TILESIZE_MAX,
                geometry.sb_size,
            )?;
            write_lr_size_shift(w, shift, geometry.sb_size)?;
        } else {
            reject_fh(
                params.loop_restoration_size[0] != RESTORATION_TILESIZE_MAX >> 3,
                "lr_size",
            )?;
        }
        if uses_chroma_lr {
            let shift = lr_size_to_shift(
                params.loop_restoration_size[1],
                RESTORATION_TILESIZE_MAX >> max_sub,
                geometry.sb_size,
            )?;
            write_lr_size_shift(w, shift, geometry.sb_size)?;
        } else {
            reject_fh(
                params.loop_restoration_size[1] != RESTORATION_TILESIZE_MAX >> (3 + max_sub),
                "lr_size",
            )?;
        }
        reject_fh(
            params.loop_restoration_size[2] != params.loop_restoration_size[1],
            "lr_size",
        )?;
        for (plane, p) in params.planes.iter().enumerate() {
            if let (true, None, Some(bank)) = (
                p.frame_filters_on,
                p.rst_ref_pic_idx,
                p.frame_filter_bank.as_ref(),
            ) {
                write_frame_wiener_ns_filter(
                    w,
                    plane,
                    (refs.counts[plane], refs.taps[plane]),
                    filter,
                    bank,
                )?;
            }
        }
        Ok(())
    })
}

fn write_frame_filter_source(
    w: &mut BitWriter,
    plane: usize,
    params: &LrPlaneParams,
    num_ref_frames: u32,
) -> WriteResult<()> {
    let filters_on = || WriteError::NonCanonicalFrameHeader {
        what: "lr_frame_filters_on",
    };
    if let Some(index) = params.rst_ref_pic_idx {
        if u32::from(index) >= num_ref_frames {
            return Err(filters_on());
        }
        w.write_flag(true)?;
        if num_ref_frames > 1 {
            w.write_bits(
                u32::from(index),
                u32::BITS - (num_ref_frames - 1).leading_zeros(),
            )?;
        }
        return Ok(());
    }
    if num_ref_frames > 0 {
        w.write_flag(false)?;
    }
    if plane == 0 {
        let classes = params.num_filter_classes.ok_or_else(filters_on)?;
        let index = DECODE_NUM_FILTER_CLASSES
            .iter()
            .position(|&c| c == classes)
            .ok_or(WriteError::NonCanonicalFrameHeader {
                what: "lr_num_filter_classes",
            })?;
        w.write_bits(index as u32, 3)?;
    }
    Ok(())
}

fn lr_size_to_shift(size: u32, base: u32, sb_size: SuperblockSize) -> WriteResult<u32> {
    reject_fh(size == 0 || base < size, "lr_size")?;
    let shift = (base / size).trailing_zeros();
    let max_shift = match sb_size {
        SuperblockSize::Block256x256 => 1,
        SuperblockSize::Block128x128 => 2,
        SuperblockSize::Block64x64 => 3,
    };
    reject_fh(size << shift != base || shift > max_shift, "lr_size")?;
    Ok(shift)
}

fn write_lr_size_shift(w: &mut BitWriter, shift: u32, sb_size: SuperblockSize) -> WriteResult<()> {
    if shift == 1 {
        return w.write_bit(1);
    }
    w.write_bit(0)?;
    if sb_size == SuperblockSize::Block256x256 {
        return Ok(());
    }
    if shift == 0 {
        return w.write_bit(1);
    }
    w.write_bit(0)?;
    if sb_size == SuperblockSize::Block128x128 {
        return Ok(());
    }
    w.write_flag(shift == 2)
}

/// Writes `ccso_params()` (AV2 v1.0.0 § 5.18.7.12), the inverse of [`splot_core::headers::frame::parse_ccso_params`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_ccso_params(
    writer: &mut BitWriter,
    params: &CcsoParams,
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
        if coded_lossless || !filter.enable_ccso {
            return reject_fh(
                params.ccso_frame_flag.is_some() || !params.planes.is_empty(),
                "ccso_disabled",
            );
        }
        let frame_flag = params
            .ccso_frame_flag
            .ok_or(WriteError::NonCanonicalFrameHeader {
                what: "ccso_frame_flag",
            })?;
        if seq.general.single_picture_header_flag {
            reject_fh(!frame_flag, "ccso_frame_flag")?;
        } else {
            w.write_flag(frame_flag)?;
        }
        if !frame_flag {
            return reject_fh(!params.planes.is_empty(), "ccso_frame_disabled");
        }
        reject_fh(
            params.planes.len() != usize::from(seq.num_planes()),
            "ccso_num_planes",
        )?;
        for plane in &params.planes {
            reject_fh(
                plane.reuse_ccso || plane.sb_reuse_ccso || plane.ccso_ref_idx.is_some(),
                "ccso_inter_reuse",
            )?;
            w.write_flag(plane.ccso_planes)?;
            if plane.ccso_planes {
                write_ccso_plane_params(w, plane)?;
            } else {
                reject_fh(
                    plane.ccso_bo_only.is_some()
                        || plane.ccso_scale_idx.is_some()
                        || plane.ccso_quant_idx.is_some()
                        || plane.ccso_ext_filter.is_some()
                        || plane.ccso_edge_clf.is_some()
                        || plane.ccso_max_band_log2.is_some()
                        || !plane.ccso_offset_idx.is_empty(),
                    "ccso_plane_fields",
                )?;
            }
        }
        Ok(())
    })
}

/// Writes the § 5.18.7.12 fields of one enabled plane after `ccso_planes` and any reuse flags.
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_ccso_plane_params(writer: &mut BitWriter, plane: &CcsoPlaneParams) -> WriteResult<()> {
    writer.draft(|w| {
        reject_fh(
            plane.reuse_ccso || plane.sb_reuse_ccso || plane.ccso_ref_idx.is_some(),
            "ccso_inter_reuse",
        )?;
        reject_fh(!plane.ccso_planes, "ccso_plane_fields")?;
        let (
            Some(bo_only),
            Some(scale_idx),
            Some(quant_idx),
            Some(ext_filter),
            Some(edge_clf),
            Some(max_band_log2),
        ) = (
            plane.ccso_bo_only,
            plane.ccso_scale_idx,
            plane.ccso_quant_idx,
            plane.ccso_ext_filter,
            plane.ccso_edge_clf,
            plane.ccso_max_band_log2,
        )
        else {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "ccso_plane_fields",
            });
        };
        reject_fh(scale_idx >= CCSO_SCALE_IDX_MAX_PLUS_1, "ccso_scale_idx")?;
        w.write_flag(bo_only)?;
        w.write_bits_u8(scale_idx, 2)?;
        if bo_only {
            reject_fh(
                quant_idx != 0 || ext_filter != 0 || edge_clf,
                "ccso_bo_only_fields",
            )?;
        } else {
            reject_fh(quant_idx >= CCSO_QUANT_IDX_MAX_PLUS_1, "ccso_quant_idx")?;
            reject_fh(ext_filter >= CCSO_EXT_FILTER_MAX_PLUS_1, "ccso_ext_filter")?;
            w.write_bits_u8(quant_idx, 2)?;
            w.write_bits_u8(ext_filter, 3)?;
            if ccso_quant_step(scale_idx, quant_idx) != 0 {
                w.write_flag(edge_clf)?;
            } else {
                reject_fh(edge_clf, "ccso_edge_clf")?;
            }
        }
        let band_bits = 2 + u32::from(bo_only);
        reject_fh(
            u32::from(max_band_log2) >= (1u32 << band_bits),
            "ccso_max_band_log2",
        )?;
        w.write_bits_u8(max_band_log2, band_bits)?;
        let max_edge = if bo_only {
            1u32
        } else {
            CCSO_INPUT_INTERVAL - u32::from(edge_clf)
        };
        let expected = (max_edge * max_edge * (1u32 << u32::from(max_band_log2))) as usize;
        reject_fh(
            plane.ccso_offset_idx.len() != expected,
            "ccso_offset_idx_len",
        )?;
        for &offset in &plane.ccso_offset_idx {
            reject_fh(offset > CCSO_OFFSET_IDX_MAX, "ccso_offset_idx")?;
            w.write_tu(u32::from(offset), u32::from(CCSO_OFFSET_IDX_MAX))?;
        }
        Ok(())
    })
}

#[cfg(test)]
#[path = "frame_restoration_proptests.rs"]
mod proptests;
#[cfg(test)]
#[path = "frame_restoration_tests.rs"]
mod tests;
