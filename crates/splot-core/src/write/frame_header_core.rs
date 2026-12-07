// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Composing AV2 **intra frame-header** writer (`ENC-BITSTREAM-WRITER`) — the exact
//! inverse of [`parse_frame_header_core`](crate::headers::frame::parse_frame_header_core)
//! on the path that reaches
//! [`FrameHeaderParseStatus::IntraHeaderComplete`].

use crate::headers::frame::FrameTailInput;
use crate::headers::frame::{
    FrameHeaderCore, FrameHeaderParseStatus, FrameType, GdfGeometry, LrGeometry, ceil_log2,
};
use crate::headers::sequence::SequenceHeader;
use crate::hls::MultiFrameHeaderRecord;
use crate::types::ObuType;
use crate::write::bit_writer::BitWriter;
use crate::write::error::{WriteError, WriteResult};
use crate::write::frame_config::{
    write_frame_size, write_intrabc_params, write_screen_content_params,
};
use crate::write::frame_filters::{
    write_cdef_params, write_deblocking_filter_params, write_gdf_params,
};
use crate::write::frame_header::write_frame_header_prefix;
use crate::write::frame_quant::{
    write_delta_q_params, write_lossless_info, write_quantization_params, write_setup_qm_params,
};
use crate::write::frame_restoration::{write_ccso_params, write_lr_params};
use crate::write::frame_segmentation::write_segmentation_params;
use crate::write::frame_tail::write_intra_tail;
use crate::write::frame_tiling::write_tile_info;

fn reject<T>(what: &'static str) -> WriteResult<T> {
    Err(WriteError::NonCanonicalFrameHeader { what })
}

fn ensure(cond: bool, what: &'static str) -> WriteResult<()> {
    if cond { Ok(()) } else { reject(what) }
}

fn require<T>(value: Option<T>, what: &'static str) -> WriteResult<T> {
    value.ok_or(WriteError::NonCanonicalFrameHeader { what })
}

fn fits_in_f(value: u32, n: u32) -> bool {
    if n >= u32::BITS {
        true
    } else {
        value < (1u32 << n)
    }
}

fn all_frames_mask(num_ref_frames: u32) -> u32 {
    if num_ref_frames >= u32::BITS {
        u32::MAX
    } else {
        (1u32 << num_ref_frames).wrapping_sub(1)
    }
}

#[derive(Debug, Clone, Copy)]
enum RefreshFlagsArm {
    /// KEY closed-loop with `max_mlayer_id == 0`: `allFrames` inferred, no bit.
    InferredAllFrames,
    /// `frame_to_refresh` `f(CeilLog2(NumRefFrames))` such that
    /// `refresh_frame_flags == 1 << frame_to_refresh` (KEY short-refresh arm).
    ShortKey { frame_to_refresh: u32 },
    /// `has_refresh_frame_flags` `f(1)` then, when set, `frame_to_refresh`
    /// `f(CeilLog2(NumRefFrames))` (INTRA_ONLY short-refresh arm).
    ShortIntraOnly {
        has_flags: bool,
        frame_to_refresh: u32,
    },
    /// `refresh_frame_flags` `f(NumRefFrames)` direct (non-short arm).
    Direct,
}

fn refresh_flags_arm(
    seq: &SequenceHeader,
    obu_type: ObuType,
    frame_type: FrameType,
    refresh_frame_flags: u32,
) -> WriteResult<RefreshFlagsArm> {
    let inter = seq
        .inter
        .as_ref()
        .ok_or(WriteError::UnwritableSequenceHeader {
            feature: "AV2-5.4.6-SEQUENCE-INTER-CONFIG",
        })?;
    let num_ref_frames = u32::from(inter.num_ref_frames);
    let bits = ceil_log2(num_ref_frames);
    let single_bit_index = |flags: u32| -> Option<u32> {
        if flags == 0 || !flags.is_power_of_two() {
            return None;
        }
        let index = flags.trailing_zeros();
        if fits_in_f(index, bits) && 1u32.wrapping_shl(index) == flags {
            Some(index)
        } else {
            None
        }
    };

    if frame_type == FrameType::Key {
        if obu_type == ObuType::ClosedLoopKey && seq.general.max_mlayer_id.get() == 0 {
            if refresh_frame_flags != all_frames_mask(num_ref_frames) {
                return reject("refresh_frame_flags");
            }
            Ok(RefreshFlagsArm::InferredAllFrames)
        } else if inter.enable_short_refresh_frame_flags {
            match single_bit_index(refresh_frame_flags) {
                Some(frame_to_refresh) => Ok(RefreshFlagsArm::ShortKey { frame_to_refresh }),
                None => reject("refresh_frame_flags"),
            }
        } else if fits_in_f(refresh_frame_flags, num_ref_frames) {
            Ok(RefreshFlagsArm::Direct)
        } else {
            reject("refresh_frame_flags")
        }
    } else if inter.enable_short_refresh_frame_flags {
        if refresh_frame_flags == 0 {
            Ok(RefreshFlagsArm::ShortIntraOnly {
                has_flags: false,
                frame_to_refresh: 0,
            })
        } else {
            match single_bit_index(refresh_frame_flags) {
                Some(frame_to_refresh) => Ok(RefreshFlagsArm::ShortIntraOnly {
                    has_flags: true,
                    frame_to_refresh,
                }),
                None => reject("refresh_frame_flags"),
            }
        }
    } else if fits_in_f(refresh_frame_flags, num_ref_frames) {
        Ok(RefreshFlagsArm::Direct)
    } else {
        reject("refresh_frame_flags")
    }
}

fn write_refresh_frame_flags(
    writer: &mut BitWriter,
    seq: &SequenceHeader,
    arm: RefreshFlagsArm,
    refresh_frame_flags: u32,
) -> WriteResult<()> {
    let num_ref_frames = u32::from(
        seq.inter
            .as_ref()
            .ok_or(WriteError::UnwritableSequenceHeader {
                feature: "AV2-5.4.6-SEQUENCE-INTER-CONFIG",
            })?
            .num_ref_frames,
    );
    let bits = ceil_log2(num_ref_frames);
    match arm {
        RefreshFlagsArm::InferredAllFrames => Ok(()),
        RefreshFlagsArm::ShortKey { frame_to_refresh } => writer.write_bits(frame_to_refresh, bits),
        RefreshFlagsArm::ShortIntraOnly {
            has_flags,
            frame_to_refresh,
        } => {
            writer.write_flag(has_flags)?;
            if has_flags {
                writer.write_bits(frame_to_refresh, bits)?;
            }
            Ok(())
        }
        RefreshFlagsArm::Direct => writer.write_bits(refresh_frame_flags, num_ref_frames),
    }
}

struct IntraGlue {
    frame_type: FrameType,
    single_picture: bool,
    immediate_output_frame: bool,
    implicit_output_frame: bool,
    frame_size_override_flag: bool,
    order_hint_lsb: u32,
    refresh_frame_flags: u32,
    refresh_arm: RefreshFlagsArm,
    disable_cdf_update: bool,
    coded_lossless: bool,
}

fn check_frame_header_core_encodable(
    core: &FrameHeaderCore,
    seq: &SequenceHeader,
    mfh: Option<&MultiFrameHeaderRecord>,
    first_picture_in_tu: bool,
) -> WriteResult<IntraGlue> {
    if !seq.is_core_ready() {
        return Err(WriteError::UnwritableSequenceHeader {
            feature: "AV2-5.18.2-FRAME-HEADER-INFO",
        });
    }
    let inter = seq
        .inter
        .as_ref()
        .ok_or(WriteError::NonCanonicalFrameHeader { what: "sequence" })?;
    let num_ref_frames = u32::from(inter.num_ref_frames);
    let order_hint_bits = u32::from(inter.order_hint_bits);
    let long_term_frame_id_bits = u32::from(inter.long_term_frame_id_bits);
    ensure(
        core.status == FrameHeaderParseStatus::IntraHeaderComplete,
        "status",
    )?;
    ensure(
        core.starts_cvs == (core.obu_type == ObuType::ClosedLoopKey && first_picture_in_tu),
        "starts_cvs",
    )?;
    ensure(core.frame_is_intra == Some(true), "frame_is_intra")?;
    ensure(
        core.show_existing_frame == Some(false),
        "show_existing_frame",
    )?;
    let frame_type = require(core.frame_type, "frame_type")?;
    ensure(
        matches!(frame_type, FrameType::Key | FrameType::IntraOnly),
        "frame_type",
    )?;
    let (obu_type, single_picture) = (core.obu_type, seq.general.single_picture_header_flag);
    ensure(
        single_picture || (!obu_type.is_sef() && !obu_type.is_tip_frame()),
        "frame_type",
    )?;
    ensure(obu_type != ObuType::BridgeFrame, "bridge_unsupported")?;

    let expected_frame_type =
        if single_picture || obu_type == ObuType::ClosedLoopKey || obu_type == ObuType::OpenLoopKey
        {
            FrameType::Key
        } else {
            FrameType::IntraOnly
        };
    ensure(frame_type == expected_frame_type, "frame_type")?;

    let immediate_output_frame = require(core.immediate_output_frame, "immediate_output_frame")?;
    let implicit_output_frame = require(core.implicit_output_frame, "implicit_output_frame")?;
    let frame_size_override_flag =
        require(core.frame_size_override_flag, "frame_size_override_flag")?;
    let order_hint_lsb = require(core.order_hint_lsb, "order_hint_lsb")?;
    let refresh_frame_flags = require(core.refresh_frame_flags, "refresh_frame_flags")?;
    let disable_cdf_update = require(core.disable_cdf_update, "disable_cdf_update")?;
    for (present, what) in [
        (
            core.allow_screen_content_tools.is_some(),
            "allow_screen_content_tools",
        ),
        (core.force_integer_mv.is_some(), "force_integer_mv"),
        (core.allow_intrabc.is_some(), "allow_intrabc"),
        (core.intrabc.is_some(), "intrabc"),
        (core.frame_size.is_some(), "frame_size"),
        (core.tile_info.is_some(), "tile_info"),
        (core.quantization_params.is_some(), "quantization_params"),
        (core.segmentation_params.is_some(), "segmentation_params"),
        (core.setup_qm_params.is_some(), "setup_qm_params"),
        (core.delta_q_params.is_some(), "delta_q_params"),
        (
            core.deblocking_filter_params.is_some(),
            "deblocking_filter_params",
        ),
        (core.gdf_params.is_some(), "gdf_params"),
        (core.cdef_params.is_some(), "cdef_params"),
        (core.lr_params.is_some(), "lr_params"),
        (core.ccso_params.is_some(), "ccso_params"),
        (core.intra_tail.is_some(), "intra_tail"),
        (
            seq.film_grain_params_present.is_some(),
            "film_grain_params_present",
        ),
        (
            core.frame_to_show_map_idx.is_none(),
            "frame_to_show_map_idx",
        ),
        (core.inter.is_none(), "inter"),
        (core.sef_film_grain.is_none(), "sef_film_grain"),
        (core.sef_trailing_bits.is_none(), "sef_trailing_bits"),
        (
            !single_picture || immediate_output_frame,
            "immediate_output_frame",
        ),
        (
            !single_picture || !implicit_output_frame,
            "implicit_output_frame",
        ),
        (
            single_picture || obu_type != ObuType::OpenLoopKey || !immediate_output_frame,
            "immediate_output_frame",
        ),
        (
            !(immediate_output_frame || seq.general.monotonic_output_order_flag)
                || !implicit_output_frame,
            "implicit_output_frame",
        ),
        (
            !single_picture || !frame_size_override_flag,
            "frame_size_override_flag",
        ),
        (fits_in_f(order_hint_lsb, order_hint_bits), "order_hint_lsb"),
        (
            core.allow_intrabc == core.intrabc.as_ref().map(|i| i.allow_intrabc),
            "allow_intrabc",
        ),
        (
            core.restricted_prediction_switch.is_none(),
            "restricted_prediction_switch",
        ),
        (!core.reached_qm_reset, "reached_qm_reset"),
        (core.cur_mfh_id.is_zero() == mfh.is_none(), "mfh_record"),
    ] {
        ensure(present, what)?;
    }
    let lossless_info = require(core.lossless_info.as_ref(), "lossless_info")?;

    if single_picture {
        ensure(core.long_term_id.is_none(), "long_term_id")?;
    } else if frame_type == FrameType::Key {
        let plus_1 = require(
            core.long_term_id.and_then(|v| v.checked_add(1)),
            "long_term_id",
        )?;
        let plus_1_u32 = require(u32::try_from(plus_1).ok(), "long_term_id")?;
        ensure(
            fits_in_f(plus_1_u32, long_term_frame_id_bits),
            "long_term_id",
        )?;
    } else {
        ensure(core.long_term_id == Some(-1), "long_term_id")?;
    }
    let ref_lt_coded = !single_picture
        && (obu_type == ObuType::RasFrame || obu_type == ObuType::OpenLoopKey)
        && long_term_frame_id_bits != 0;
    if ref_lt_coded {
        let len = u32::try_from(core.ref_long_term_ids.len()).unwrap_or(u32::MAX);
        ensure(fits_in_f(len, 3), "ref_long_term_ids")?;
        ensure(
            core.ref_long_term_ids
                .iter()
                .all(|&id| fits_in_f(id, long_term_frame_id_bits)),
            "ref_long_term_ids",
        )?;
    } else {
        ensure(core.ref_long_term_ids.is_empty(), "ref_long_term_ids")?;
    }

    let derived_forbidden = ref_lt_coded
        && long_term_frame_id_bits < u32::BITS
        && core
            .ref_long_term_ids
            .contains(&1u32.wrapping_shl(long_term_frame_id_bits).wrapping_sub(1));
    ensure(
        core.forbidden_ref_long_term_id == derived_forbidden,
        "forbidden_ref_long_term_id",
    )?;

    if core.is_bridge {
        let idx = require(core.bridge_frame_ref_idx, "bridge_frame_ref_idx")?;
        ensure(
            fits_in_f(idx, ceil_log2(num_ref_frames)),
            "bridge_frame_ref_idx",
        )?;
    } else {
        ensure(core.bridge_frame_ref_idx.is_none(), "bridge_frame_ref_idx")?;
    }

    let refresh_arm = refresh_flags_arm(seq, obu_type, frame_type, refresh_frame_flags)?;
    Ok(IntraGlue {
        frame_type,
        single_picture,
        immediate_output_frame,
        implicit_output_frame,
        frame_size_override_flag,
        order_hint_lsb,
        refresh_frame_flags,
        refresh_arm,
        disable_cdf_update,
        coded_lossless: lossless_info.coded_lossless,
    })
}

/// Writes the whole intra `frame_header_info()` (AV2 v1.0.0 § 5.18.2).
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_frame_header_core(
    writer: &mut BitWriter,
    core: &FrameHeaderCore,
    seq: &SequenceHeader,
    mfh: Option<&MultiFrameHeaderRecord>,
    first_picture_in_tu: bool,
) -> WriteResult<()> {
    let glue = check_frame_header_core_encodable(core, seq, mfh, first_picture_in_tu)?;

    let mut scratch = BitWriter::new();
    write_intra_header_into(&mut scratch, core, seq, mfh, &glue)?;
    writer.append(&scratch)
}

fn write_intra_header_into(
    scratch: &mut BitWriter,
    core: &FrameHeaderCore,
    seq: &SequenceHeader,
    mfh: Option<&MultiFrameHeaderRecord>,
    glue: &IntraGlue,
) -> WriteResult<()> {
    let inter = seq
        .inter
        .as_ref()
        .ok_or(WriteError::NonCanonicalFrameHeader { what: "sequence" })?;
    let scc = seq
        .screen_content
        .as_ref()
        .ok_or(WriteError::NonCanonicalFrameHeader { what: "sequence" })?;
    let seg = seq
        .segment
        .as_ref()
        .ok_or(WriteError::NonCanonicalFrameHeader { what: "sequence" })?;
    let filter = seq
        .filter
        .as_ref()
        .ok_or(WriteError::NonCanonicalFrameHeader { what: "sequence" })?;
    let num_ref_frames = u32::from(inter.num_ref_frames);
    let long_term_frame_id_bits = u32::from(inter.long_term_frame_id_bits);
    let order_hint_bits = u32::from(inter.order_hint_bits);
    let obu_type = core.obu_type;

    let prefix = reconstruct_prefix(core)?;
    write_frame_header_prefix(scratch, &prefix)?;

    if core.is_bridge {
        let idx = core
            .bridge_frame_ref_idx
            .ok_or(WriteError::NonCanonicalFrameHeader {
                what: "bridge_frame_ref_idx",
            })?;
        scratch.write_bits(idx, ceil_log2(num_ref_frames))?;
    }

    if !glue.single_picture {
        let frame_is_key_obu =
            obu_type == ObuType::ClosedLoopKey || obu_type == ObuType::OpenLoopKey;
        if !frame_is_key_obu {
            if obu_type == ObuType::Switch || obu_type == ObuType::RasFrame {
                return reject("frame_type");
            }
            scratch.write_bit(0)?;
        }

        if glue.frame_type == FrameType::Key {
            let long_term_id = core
                .long_term_id
                .ok_or(WriteError::NonCanonicalFrameHeader {
                    what: "long_term_id",
                })?;
            let plus_1 = u32::try_from(long_term_id + 1).map_err(|_| {
                WriteError::NonCanonicalFrameHeader {
                    what: "long_term_id",
                }
            })?;
            scratch.write_bits(plus_1, long_term_frame_id_bits)?;
        }
        let ref_lt_coded = (obu_type == ObuType::RasFrame || obu_type == ObuType::OpenLoopKey)
            && long_term_frame_id_bits != 0;
        if ref_lt_coded {
            let num = require(
                u32::try_from(core.ref_long_term_ids.len()).ok(),
                "ref_long_term_ids",
            )?;
            scratch.write_bits(num, 3)?;
            for &id in &core.ref_long_term_ids {
                scratch.write_bits(id, long_term_frame_id_bits)?;
            }
        }

        if obu_type != ObuType::OpenLoopKey {
            scratch.write_flag(glue.immediate_output_frame)?;
        }
        if !(glue.immediate_output_frame || seq.general.monotonic_output_order_flag) {
            scratch.write_flag(glue.implicit_output_frame)?;
        }
    }

    if !glue.single_picture {
        scratch.write_flag(glue.frame_size_override_flag)?;
    }
    scratch.write_bits(glue.order_hint_lsb, order_hint_bits)?;
    write_refresh_frame_flags(scratch, seq, glue.refresh_arm, glue.refresh_frame_flags)?;

    let default_dims = if core.cur_mfh_id.is_zero() {
        Some((
            seq.general.max_frame_width.get(),
            seq.general.max_frame_height.get(),
        ))
    } else {
        mfh.map(|record| record.default_dims(seq))
    };
    let frame_size = require(core.frame_size, "frame_size")?;
    write_frame_size(
        scratch,
        &frame_size,
        glue.frame_size_override_flag,
        u32::from(seq.general.frame_width_bits.get()),
        u32::from(seq.general.frame_height_bits.get()),
        default_dims,
    )?;

    let allow_scc = require(
        core.allow_screen_content_tools,
        "allow_screen_content_tools",
    )?;
    let force_imv = require(core.force_integer_mv, "force_integer_mv")?;
    write_screen_content_params(
        scratch,
        allow_scc,
        force_imv,
        scc.seq_force_screen_content_tools,
        scc.seq_force_integer_mv,
    )?;

    let intrabc = require(core.intrabc.as_ref(), "intrabc")?;
    write_intrabc_params(scratch, intrabc, true, inter.allow_frame_max_bvp_drl_bits)?;
    scratch.write_flag(glue.disable_cdf_update)?;

    let tile_info = require(core.tile_info.as_ref(), "tile_info")?;
    write_tile_info(scratch, tile_info, seq, frame_size, true, false, false)?;

    let quantization = require(core.quantization_params.as_ref(), "quantization_params")?;
    write_quantization_params(scratch, quantization, seq, false)?;

    let segmentation = require(core.segmentation_params.as_ref(), "segmentation_params")?;
    write_segmentation_params(scratch, segmentation, seg, mfh)?;

    let qm = require(core.setup_qm_params.as_ref(), "setup_qm_params")?;
    write_setup_qm_params(scratch, qm, seq, segmentation.segmentation_enabled)?;

    let delta_q = require(core.delta_q_params.as_ref(), "delta_q_params")?;
    write_delta_q_params(scratch, delta_q, quantization.base_q_idx)?;

    let lossless = require(core.lossless_info.as_ref(), "lossless_info")?;
    write_lossless_info(
        scratch,
        lossless,
        seq,
        quantization,
        qm,
        delta_q,
        segmentation,
        seg.max_segments,
    )?;

    let coded_lossless = glue.coded_lossless;
    let deblocking = require(
        core.deblocking_filter_params.as_ref(),
        "deblocking_filter_params",
    )?;
    write_deblocking_filter_params(
        scratch,
        deblocking,
        coded_lossless,
        seq.num_planes(),
        filter.df_par_bits_minus_2,
        inter.enable_df_sub_pu && core.frame_type == Some(FrameType::Inter),
        mfh,
    )?;

    let gdf = require(core.gdf_params.as_ref(), "gdf_params")?;
    let geometry = GdfGeometry {
        sb_size: seq.frame_sb_size(true),
        mi_cols: tile_info.mi_col_starts.last().copied().unwrap_or(0),
        mi_rows: tile_info.mi_row_starts.last().copied().unwrap_or(0),
        tile_cols: tile_info.tile_cols,
        tile_rows: tile_info.tile_rows,
        mi_col_starts: &tile_info.mi_col_starts,
        mi_row_starts: &tile_info.mi_row_starts,
    };
    write_gdf_params(scratch, gdf, coded_lossless, seq, geometry)?;

    let cdef = require(core.cdef_params.as_ref(), "cdef_params")?;
    write_cdef_params(scratch, cdef, coded_lossless, seq)?;

    let lr = require(core.lr_params.as_ref(), "lr_params")?;
    let lr_geometry = LrGeometry::new(seq.frame_sb_size(true), seq.general.chroma_format_idc);
    write_lr_params(
        scratch,
        lr,
        coded_lossless,
        seq.num_planes(),
        filter,
        lr_geometry,
    )?;

    let ccso = require(core.ccso_params.as_ref(), "ccso_params")?;
    write_ccso_params(scratch, ccso, coded_lossless, seq)?;

    let tail = require(core.intra_tail.as_ref(), "intra_tail")?;
    let film_grain_params_present =
        require(seq.film_grain_params_present, "film_grain_params_present")?;
    write_intra_tail(
        scratch,
        tail,
        &FrameTailInput {
            coded_lossless,
            film_grain_params_present,
            single_picture_header_flag: seq.general.single_picture_header_flag,
            immediate_output_frame: glue.immediate_output_frame,
            implicit_output_frame: glue.implicit_output_frame,
        },
    )
}

fn reconstruct_prefix(
    core: &FrameHeaderCore,
) -> WriteResult<crate::headers::frame::FrameHeaderPrefix> {
    use crate::headers::frame::FrameHeaderPrefix;

    let mut probe = BitWriter::new();
    if !core.is_bridge {
        probe.write_uvlc(core.cur_mfh_id.get())?;
    }
    if core.cur_mfh_id.is_zero() {
        probe.write_uvlc(require(
            core.seq_header_id_in_frame_header,
            "seq_header_id_in_frame_header",
        )?)?;
    }
    let consumed_bits = probe.bit_len();

    Ok(FrameHeaderPrefix {
        obu_type: core.obu_type,
        is_first: core.is_first,
        is_key_frame: core.is_key_frame,
        is_bridge: core.is_bridge,
        is_regular: core.is_regular,
        starts_cvs: Some(core.starts_cvs),
        cur_mfh_id: core.cur_mfh_id,
        seq_header_id_in_frame_header: core.seq_header_id_in_frame_header,
        referenced_sequence_header_id: core.referenced_sequence_header_id,
        consumed_bits,
    })
}

#[cfg(test)]
fn parse_core_body_for_test(
    data: &[u8],
    obu_type: ObuType,
    first_pic: bool,
    seq: &SequenceHeader,
    mfh: Option<&MultiFrameHeaderRecord>,
) -> crate::error::Result<FrameHeaderCore> {
    use crate::headers::frame::{
        FrameReferenceStateView, init_core_from_prefix, parse_core_body, parse_frame_header_prefix,
    };
    let mut reader = crate::bitio::BitReader::new(data, crate::span::ByteOffset::new(0));
    let prefix = parse_frame_header_prefix(&mut reader, obu_type, Some(first_pic))?;
    let mut core = init_core_from_prefix(&prefix, obu_type, first_pic);
    parse_core_body(
        &mut reader,
        &mut core,
        seq,
        mfh,
        &FrameReferenceStateView::unknown(),
    )?;
    core.consumed_bits = reader.consumed_bits();
    Ok(core)
}

#[cfg(test)]
include!("frame_header_core_tests.rs");
#[cfg(test)]
include!("frame_header_core_proptests.rs");
