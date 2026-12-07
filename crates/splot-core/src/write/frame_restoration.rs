// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 frame-header **loop-restoration** and **CCSO** writers (`ENC-BITSTREAM-WRITER`) — the
//! inverses of the § 5.18.7.11 / § 5.18.7.12 parsers in [`crate::headers::frame`]:

use crate::headers::frame::{
    CCSO_INPUT_INTERVAL, CcsoParams, DECODE_NUM_FILTER_CLASSES, FrameRestorationType, LrGeometry,
    LrParams, LrPlaneParams, RESTORATION_TILESIZE_MAX, ccso_quant_step, default_restoration_size,
    lr_plane_tool_table, write_frame_wiener_ns_filter,
};
use crate::headers::sequence::{SequenceFilterConfig, SequenceHeader, SuperblockSize};
use crate::write::bit_writer::BitWriter;
use crate::write::error::{WriteError, WriteResult};

const CCSO_SCALE_IDX_MAX_PLUS_1: u8 = 4;
const CCSO_QUANT_IDX_MAX_PLUS_1: u8 = 4;
const CCSO_EXT_FILTER_MAX_PLUS_1: u8 = 8;
const CCSO_OFFSET_IDX_MAX: u8 = 7;

/// Writes `lr_params()` (AV2 v1.0.0 § 5.18.7.11, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18-7-11`), the inverse of [`crate::headers::frame::parse_lr_params`].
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

/// The reference state the inter `lr_params()` reads (§ 5.18.7.11): `NumTotalRefs` (`0` for an intra or switch frame) and, per plane, the count and retained taps of the § 5.20.10.6 `search_frame_filters` entries in order.
#[derive(Clone, Copy, Debug, Default)]
pub struct LrReferenceFilters<'a> {
    /// `numRefFrames` of § 5.18.7.11.
    pub num_ref_frames: u32,
    /// `numRefFilters` per plane before the § 5.20.10.6 cap.
    pub counts: [usize; 3],
    /// The retained taps of each entry, as the parser takes them.
    pub taps: [&'a [Option<&'a [i16]>]; 3],
}

/// [`write_lr_params`] for a frame whose references are `refs`, the inverse of
/// [`crate::headers::frame::parse_lr_params_for_inter`].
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
    let plan = check_lr_encodable(params, coded_lossless, num_planes, filter, geometry)?;

    if plan.disabled {
        return Ok(());
    }

    let mut w = BitWriter::new();
    for (plane, plane_params) in params.planes.iter().enumerate() {
        let is_chroma = plane > 0;
        let (index_to_tool, n) = lr_plane_tool_table(filter, is_chroma);
        let tool = plane_params.restoration_type.to_tool();
        let tool_index = index_to_tool
            .iter()
            .position(|&t| t == tool)
            .map_or(0u32, |idx| idx as u32);
        w.write_ns(tool_index, n)?;

        if matches!(
            plane_params.restoration_type,
            FrameRestorationType::WienerNonsep | FrameRestorationType::Switchable
        ) {
            w.write_flag(plane_params.frame_filters_on)?;
            if plane_params.frame_filters_on {
                write_frame_filter_source(&mut w, plane, plane_params, refs.num_ref_frames)?;
            }
        }
    }

    if plan.uses_luma_lr {
        write_lr_size_shift(&mut w, plan.luma_shift, geometry.sb_size)?;
    }
    if plan.uses_chroma_lr {
        write_lr_size_shift(&mut w, plan.chroma_shift, geometry.sb_size)?;
    }
    for (plane, plane_params) in params.planes.iter().enumerate() {
        if let (true, None, Some(bank)) = (
            plane_params.frame_filters_on,
            plane_params.rst_ref_pic_idx,
            plane_params.frame_filter_bank.as_ref(),
        ) {
            write_frame_wiener_ns_filter(
                &mut w,
                plane,
                (refs.counts[plane], refs.taps[plane]),
                filter,
                bank,
            )?;
        }
    }
    writer.append(&w)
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
            .position(|&count| count == classes)
            .ok_or(WriteError::NonCanonicalFrameHeader {
                what: "lr_num_filter_classes",
            })?;
        w.write_bits(index as u32, 3)?;
    }
    Ok(())
}

struct LrPlan {
    /// `coded_lossless || !enable_restoration`: the no-bits disabled arm.
    disabled: bool,
    /// `usesLumaLr`: plane 0 restoration != RESTORE_NONE (luma size flags coded).
    uses_luma_lr: bool,
    /// `usesChromaLr`: any plane > 0 restoration != RESTORE_NONE (chroma size flags coded).
    uses_chroma_lr: bool,
    /// The luma size shift (`LoopRestorationSize[0] == RESTORATION_TILESIZE_MAX >> shift`);
    /// `0` when `!uses_luma_lr` (unused).
    luma_shift: u32,
    /// The chroma size shift (`LoopRestorationSize[1] == base >> shift`); `0` when
    /// `!uses_chroma_lr` (unused).
    chroma_shift: u32,
}

fn check_lr_encodable(
    params: &LrParams,
    coded_lossless: bool,
    num_planes: u8,
    filter: &SequenceFilterConfig,
    geometry: LrGeometry,
) -> WriteResult<LrPlan> {
    for (plane, p) in params.planes.iter().enumerate() {
        let codes_filters = matches!(
            p.restoration_type,
            FrameRestorationType::WienerNonsep | FrameRestorationType::Switchable
        );
        if p.frame_filters_on && !codes_filters
            || !p.frame_filters_on && p.rst_ref_pic_idx.is_some()
        {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "lr_frame_filters_on",
            });
        }
        let coded_bank = p.frame_filters_on && p.rst_ref_pic_idx.is_none();
        if coded_bank != p.frame_filter_bank.is_some() {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "lr_frame_filter_bank",
            });
        }
        if p.num_filter_classes.is_some() && !(plane == 0 && p.frame_filters_on) {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "lr_num_filter_classes",
            });
        }
    }

    if geometry.subsampling_x > 1 || geometry.subsampling_y > 1 {
        return Err(WriteError::NonCanonicalFrameHeader { what: "lr_size" });
    }

    if coded_lossless || !filter.enable_restoration {
        if params.uses_lr
            || !params.planes.is_empty()
            || params.loop_restoration_size != default_restoration_size(geometry)
        {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "lr_disabled",
            });
        }
        return Ok(LrPlan {
            disabled: true,
            uses_luma_lr: false,
            uses_chroma_lr: false,
            luma_shift: 0,
            chroma_shift: 0,
        });
    }

    if params.planes.len() != usize::from(num_planes) {
        return Err(WriteError::NonCanonicalFrameHeader {
            what: "lr_num_planes",
        });
    }

    let mut uses_luma_lr = false;
    let mut uses_chroma_lr = false;
    for (plane, plane_params) in params.planes.iter().enumerate() {
        let is_chroma = plane > 0;
        let (index_to_tool, n) = lr_plane_tool_table(filter, is_chroma);
        let tool = plane_params.restoration_type.to_tool();
        match index_to_tool.iter().position(|&t| t == tool) {
            Some(idx) if (idx as u32) < n => {}
            _ => {
                return Err(WriteError::NonCanonicalFrameHeader {
                    what: "lr_tool_index",
                });
            }
        }

        if plane_params.restoration_type != FrameRestorationType::None {
            if plane == 0 {
                uses_luma_lr = true;
            } else {
                uses_chroma_lr = true;
            }
        }
    }

    if params.uses_lr != (uses_luma_lr || uses_chroma_lr) {
        return Err(WriteError::NonCanonicalFrameHeader { what: "lr_uses_lr" });
    }

    let max_subsampling = u32::from(geometry.subsampling_x.max(geometry.subsampling_y));

    // § 5.18.7.11: LoopRestorationSize[0]. When usesLumaLr the size is signaled (derive its
    // shift); otherwise it stays at its inferred default RESTORATION_TILESIZE_MAX >> 3.
    let luma_shift = if uses_luma_lr {
        lr_size_to_shift(
            params.loop_restoration_size[0],
            RESTORATION_TILESIZE_MAX,
            geometry.sb_size,
        )?
    } else {
        if params.loop_restoration_size[0] != RESTORATION_TILESIZE_MAX >> 3 {
            return Err(WriteError::NonCanonicalFrameHeader { what: "lr_size" });
        }
        0
    };

    let chroma_base = RESTORATION_TILESIZE_MAX >> max_subsampling;
    let chroma_shift = if uses_chroma_lr {
        lr_size_to_shift(
            params.loop_restoration_size[1],
            chroma_base,
            geometry.sb_size,
        )?
    } else {
        if params.loop_restoration_size[1] != RESTORATION_TILESIZE_MAX >> (3 + max_subsampling) {
            return Err(WriteError::NonCanonicalFrameHeader { what: "lr_size" });
        }
        0
    };

    if params.loop_restoration_size[2] != params.loop_restoration_size[1] {
        return Err(WriteError::NonCanonicalFrameHeader { what: "lr_size" });
    }

    Ok(LrPlan {
        disabled: false,
        uses_luma_lr,
        uses_chroma_lr,
        luma_shift,
        chroma_shift,
    })
}

fn lr_size_to_shift(size: u32, base: u32, sb_size: SuperblockSize) -> WriteResult<u32> {
    if size == 0 || base < size {
        return Err(WriteError::NonCanonicalFrameHeader { what: "lr_size" });
    }
    let ratio = base / size;
    let shift = ratio.trailing_zeros();
    if size << shift != base {
        return Err(WriteError::NonCanonicalFrameHeader { what: "lr_size" });
    }
    lr_shift_is_reachable(shift, sb_size)?;
    Ok(shift)
}

fn lr_shift_is_reachable(shift: u32, sb_size: SuperblockSize) -> WriteResult<()> {
    let reachable = match sb_size {
        SuperblockSize::Block256x256 => shift <= 1,
        SuperblockSize::Block128x128 => shift <= 2,
        SuperblockSize::Block64x64 => shift <= 3,
    };
    if reachable {
        Ok(())
    } else {
        Err(WriteError::NonCanonicalFrameHeader { what: "lr_size" })
    }
}

fn write_lr_size_shift(
    writer: &mut BitWriter,
    shift: u32,
    sb_size: SuperblockSize,
) -> WriteResult<()> {
    if shift == 1 {
        return writer.write_bit(1);
    }
    writer.write_bit(0)?;
    if sb_size == SuperblockSize::Block256x256 {
        return Ok(());
    }
    if shift == 0 {
        return writer.write_bit(1);
    }
    writer.write_bit(0)?;
    if sb_size == SuperblockSize::Block128x128 {
        return Ok(());
    }
    writer.write_flag(shift == 2)
}

/// Writes `ccso_params()` (AV2 v1.0.0 § 5.18.7.12, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18-7-12`), the inverse of [`crate::headers::frame::parse_ccso_params`]. Byte-exact via the surfaced [`ccso_offset_idx`](crate::headers::frame::CcsoPlaneParams::ccso_offset_idx).
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_ccso_params(
    writer: &mut BitWriter,
    params: &CcsoParams,
    coded_lossless: bool,
    seq: &SequenceHeader,
) -> WriteResult<()> {
    let filter = seq
        .filter
        .as_ref()
        .ok_or(WriteError::UnwritableSequenceHeader {
            feature: "AV2-5.4.10-SEQUENCE-FILTER-CONFIG",
        })?;
    check_ccso_encodable(params, coded_lossless, seq)?;

    if coded_lossless || !filter.enable_ccso {
        return Ok(());
    }

    let Some(frame_flag) = params.ccso_frame_flag else {
        return Ok(());
    };
    if !seq.general.single_picture_header_flag {
        writer.write_flag(frame_flag)?;
    }
    if !frame_flag {
        return Ok(());
    }

    for plane in &params.planes {
        writer.write_flag(plane.ccso_planes)?;
        if plane.ccso_planes {
            write_ccso_plane_params(writer, plane)?;
        }
    }
    Ok(())
}

/// Writes the § 5.18.7.12 fields of one enabled plane after `ccso_planes` and
/// any reuse flags: `ccso_bo_only` through the `ccso_offset_idx` table.
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_ccso_plane_params(
    writer: &mut BitWriter,
    plane: &crate::headers::frame::CcsoPlaneParams,
) -> WriteResult<()> {
    check_ccso_plane_encodable(plane)?;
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
    writer.write_flag(bo_only)?;
    writer.write_bits_u8(scale_idx, 2)?;
    if !bo_only {
        writer.write_bits_u8(quant_idx, 2)?;
        writer.write_bits_u8(ext_filter, 3)?;
        if ccso_quant_step(scale_idx, quant_idx) != 0 {
            writer.write_flag(edge_clf)?;
        }
    }
    let band_bits = 2 + u32::from(bo_only);
    writer.write_bits_u8(max_band_log2, band_bits)?;
    for &offset in &plane.ccso_offset_idx {
        writer.write_tu(u32::from(offset), u32::from(CCSO_OFFSET_IDX_MAX))?;
    }
    Ok(())
}

fn check_ccso_encodable(
    params: &CcsoParams,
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
    if coded_lossless || !filter.enable_ccso {
        if params.ccso_frame_flag.is_some() || !params.planes.is_empty() {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "ccso_disabled",
            });
        }
        return Ok(());
    }

    if seq.general.single_picture_header_flag {
        if params.ccso_frame_flag != Some(true) {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "ccso_frame_flag",
            });
        }
    } else if params.ccso_frame_flag.is_none() {
        return Err(WriteError::NonCanonicalFrameHeader {
            what: "ccso_frame_flag",
        });
    }

    match params.ccso_frame_flag {
        Some(false) => {
            if !params.planes.is_empty() {
                return Err(WriteError::NonCanonicalFrameHeader {
                    what: "ccso_frame_disabled",
                });
            }
        }
        Some(true) => {
            if params.planes.len() != usize::from(num_planes) {
                return Err(WriteError::NonCanonicalFrameHeader {
                    what: "ccso_num_planes",
                });
            }
            for plane in &params.planes {
                check_ccso_plane_encodable(plane)?;
            }
        }
        None => {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "ccso_frame_flag",
            });
        }
    }
    Ok(())
}

fn check_ccso_plane_encodable(plane: &crate::headers::frame::CcsoPlaneParams) -> WriteResult<()> {
    if plane.reuse_ccso || plane.sb_reuse_ccso || plane.ccso_ref_idx.is_some() {
        return Err(WriteError::NonCanonicalFrameHeader {
            what: "ccso_inter_reuse",
        });
    }
    if !plane.ccso_planes {
        if plane.ccso_bo_only.is_some()
            || plane.ccso_scale_idx.is_some()
            || plane.ccso_quant_idx.is_some()
            || plane.ccso_ext_filter.is_some()
            || plane.ccso_edge_clf.is_some()
            || plane.ccso_max_band_log2.is_some()
            || !plane.ccso_offset_idx.is_empty()
        {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "ccso_plane_fields",
            });
        }
        return Ok(());
    }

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

    if scale_idx >= CCSO_SCALE_IDX_MAX_PLUS_1 {
        return Err(WriteError::NonCanonicalFrameHeader {
            what: "ccso_scale_idx",
        });
    }

    if bo_only {
        if quant_idx != 0 || ext_filter != 0 || edge_clf {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "ccso_bo_only_fields",
            });
        }
    } else {
        if quant_idx >= CCSO_QUANT_IDX_MAX_PLUS_1 {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "ccso_quant_idx",
            });
        }
        if ext_filter >= CCSO_EXT_FILTER_MAX_PLUS_1 {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "ccso_ext_filter",
            });
        }
        // quantStep == 0 infers ccso_edge_clf = 0 (no bit); a stored true is unproducible.
        if ccso_quant_step(scale_idx, quant_idx) == 0 && edge_clf {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "ccso_edge_clf",
            });
        }
    }

    let band_bits = 2 + u32::from(bo_only);
    if u32::from(max_band_log2) >= (1u32 << band_bits) {
        return Err(WriteError::NonCanonicalFrameHeader {
            what: "ccso_max_band_log2",
        });
    }

    let max_edge_interval = if bo_only {
        1u32
    } else {
        CCSO_INPUT_INTERVAL - u32::from(edge_clf)
    };
    let max_band = 1u32 << u32::from(max_band_log2);
    let expected = (max_edge_interval * max_edge_interval * max_band) as usize;
    if plane.ccso_offset_idx.len() != expected {
        return Err(WriteError::NonCanonicalFrameHeader {
            what: "ccso_offset_idx_len",
        });
    }
    if plane
        .ccso_offset_idx
        .iter()
        .any(|&v| v > CCSO_OFFSET_IDX_MAX)
    {
        return Err(WriteError::NonCanonicalFrameHeader {
            what: "ccso_offset_idx",
        });
    }
    Ok(())
}

#[cfg(test)]
include!("frame_restoration_tests.rs");
#[cfg(test)]
include!("frame_restoration_proptests.rs");
