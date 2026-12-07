// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Composing AV2 **intra frame-header** writer (`ENC-BITSTREAM-WRITER`) — the exact inverse of [`parse_frame_header_core`](crate::headers::frame::parse_frame_header_core) on the path that reaches [`FrameHeaderParseStatus::IntraHeaderComplete`].

use crate::headers::frame::FrameTailInput;
use crate::headers::frame::{
    FrameHeaderCore, FrameHeaderParseStatus, FrameType, GdfGeometry, LrGeometry, ceil_log2,
};
use crate::headers::sequence::SequenceHeader;
use crate::hls::MultiFrameHeaderRecord;
use crate::types::ObuType;
use crate::write::bit_writer::BitWriter;
use crate::write::error::{WriteError, WriteResult, ensure_fh as ensure, err_fh};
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
    Err(err_fh(what))
}

fn require<T>(value: Option<T>, what: &'static str) -> WriteResult<T> {
    value.ok_or(err_fh(what))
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
    /// `frame_to_refresh` `f(CeilLog2(NumRefFrames))` such that `refresh_frame_flags == 1 << frame_to_refresh` (KEY short-refresh arm).
    ShortKey { frame_to_refresh: u32 },
    /// `has_refresh_frame_flags` `f(1)` then, when set, `frame_to_refresh` `f(CeilLog2(NumRefFrames))` (INTRA_ONLY short-refresh arm).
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
    writer.draft(|w| {
        if !seq.is_core_ready() {
            return Err(WriteError::UnwritableSequenceHeader {
                feature: "AV2-5.18.2-FRAME-HEADER-INFO",
            });
        }
        let inter = require(seq.inter.as_ref(), "sequence")?;
        let scc = require(seq.screen_content.as_ref(), "sequence")?;
        let seg = require(seq.segment.as_ref(), "sequence")?;
        let filter = require(seq.filter.as_ref(), "sequence")?;
        let (num_ref_frames, order_hint_bits, lt_bits) = (
            u32::from(inter.num_ref_frames),
            u32::from(inter.order_hint_bits),
            u32::from(inter.long_term_frame_id_bits),
        );
        let (obu_type, single_picture) = (core.obu_type, seq.general.single_picture_header_flag);
        ensure(
            core.status == FrameHeaderParseStatus::IntraHeaderComplete,
            "status",
        )?;
        ensure(
            core.starts_cvs == (obu_type == ObuType::ClosedLoopKey && first_picture_in_tu),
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
        ensure(
            single_picture || (!obu_type.is_sef() && !obu_type.is_tip_frame()),
            "frame_type",
        )?;
        ensure(obu_type != ObuType::BridgeFrame, "bridge_unsupported")?;
        let expected_ft = if single_picture
            || matches!(obu_type, ObuType::ClosedLoopKey | ObuType::OpenLoopKey)
        {
            FrameType::Key
        } else {
            FrameType::IntraOnly
        };
        ensure(frame_type == expected_ft, "frame_type")?;
        let immediate_output_frame =
            require(core.immediate_output_frame, "immediate_output_frame")?;
        let implicit_output_frame = require(core.implicit_output_frame, "implicit_output_frame")?;
        let frame_size_override_flag =
            require(core.frame_size_override_flag, "frame_size_override_flag")?;
        let order_hint_lsb = require(core.order_hint_lsb, "order_hint_lsb")?;
        let refresh_frame_flags = require(core.refresh_frame_flags, "refresh_frame_flags")?;
        let disable_cdf_update = require(core.disable_cdf_update, "disable_cdf_update")?;
        let frame_size = require(core.frame_size, "frame_size")?;
        let allow_scc = require(
            core.allow_screen_content_tools,
            "allow_screen_content_tools",
        )?;
        let force_imv = require(core.force_integer_mv, "force_integer_mv")?;
        let allow_intrabc = require(core.allow_intrabc, "allow_intrabc")?;
        let intrabc = require(core.intrabc.as_ref(), "intrabc")?;
        let tile_info = require(core.tile_info.as_ref(), "tile_info")?;
        let quantization = require(core.quantization_params.as_ref(), "quantization_params")?;
        let segmentation = require(core.segmentation_params.as_ref(), "segmentation_params")?;
        let qm = require(core.setup_qm_params.as_ref(), "setup_qm_params")?;
        let delta_q = require(core.delta_q_params.as_ref(), "delta_q_params")?;
        let lossless = require(core.lossless_info.as_ref(), "lossless_info")?;
        let deblocking = require(
            core.deblocking_filter_params.as_ref(),
            "deblocking_filter_params",
        )?;
        let gdf = require(core.gdf_params.as_ref(), "gdf_params")?;
        let cdef = require(core.cdef_params.as_ref(), "cdef_params")?;
        let lr = require(core.lr_params.as_ref(), "lr_params")?;
        let ccso = require(core.ccso_params.as_ref(), "ccso_params")?;
        let tail = require(core.intra_tail.as_ref(), "intra_tail")?;
        let film_grain_params_present =
            require(seq.film_grain_params_present, "film_grain_params_present")?;
        for (ok, what) in [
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
            (allow_intrabc == intrabc.allow_intrabc, "allow_intrabc"),
            (
                core.restricted_prediction_switch.is_none(),
                "restricted_prediction_switch",
            ),
            (!core.reached_qm_reset, "reached_qm_reset"),
            (core.cur_mfh_id.is_zero() == mfh.is_none(), "mfh_record"),
        ] {
            ensure(ok, what)?;
        }
        let prefix = reconstruct_prefix(core)?;
        write_frame_header_prefix(w, &prefix)?;
        if core.is_bridge {
            let idx = require(core.bridge_frame_ref_idx, "bridge_frame_ref_idx")?;
            ensure(
                fits_in_f(idx, ceil_log2(num_ref_frames)),
                "bridge_frame_ref_idx",
            )?;
            w.write_bits(idx, ceil_log2(num_ref_frames))?;
        } else {
            ensure(core.bridge_frame_ref_idx.is_none(), "bridge_frame_ref_idx")?;
        }
        let ref_lt_coded = !single_picture
            && matches!(obu_type, ObuType::RasFrame | ObuType::OpenLoopKey)
            && lt_bits != 0;
        let derived_forbidden = ref_lt_coded
            && lt_bits < u32::BITS
            && core
                .ref_long_term_ids
                .contains(&1u32.wrapping_shl(lt_bits).wrapping_sub(1));
        ensure(
            core.forbidden_ref_long_term_id == derived_forbidden,
            "forbidden_ref_long_term_id",
        )?;
        if single_picture {
            ensure(core.long_term_id.is_none(), "long_term_id")?;
            ensure(core.ref_long_term_ids.is_empty(), "ref_long_term_ids")?;
        } else {
            if !matches!(obu_type, ObuType::ClosedLoopKey | ObuType::OpenLoopKey) {
                if matches!(obu_type, ObuType::Switch | ObuType::RasFrame) {
                    return reject("frame_type");
                }
                w.write_bit(0)?;
            }
            if frame_type == FrameType::Key {
                let plus_1 = require(
                    core.long_term_id.and_then(|v| v.checked_add(1)),
                    "long_term_id",
                )?;
                let plus_1_u32 = require(u32::try_from(plus_1).ok(), "long_term_id")?;
                ensure(fits_in_f(plus_1_u32, lt_bits), "long_term_id")?;
                w.write_bits(plus_1_u32, lt_bits)?;
            } else {
                ensure(core.long_term_id == Some(-1), "long_term_id")?;
            }
            if ref_lt_coded {
                let len = require(
                    u32::try_from(core.ref_long_term_ids.len()).ok(),
                    "ref_long_term_ids",
                )?;
                ensure(fits_in_f(len, 3), "ref_long_term_ids")?;
                w.write_bits(len, 3)?;
                for &id in &core.ref_long_term_ids {
                    ensure(fits_in_f(id, lt_bits), "ref_long_term_ids")?;
                    w.write_bits(id, lt_bits)?;
                }
            } else {
                ensure(core.ref_long_term_ids.is_empty(), "ref_long_term_ids")?;
            }
            if obu_type != ObuType::OpenLoopKey {
                w.write_flag(immediate_output_frame)?;
            }
            if !(immediate_output_frame || seq.general.monotonic_output_order_flag) {
                w.write_flag(implicit_output_frame)?;
            }
            w.write_flag(frame_size_override_flag)?;
        }
        w.write_bits(order_hint_lsb, order_hint_bits)?;
        let refresh_arm = refresh_flags_arm(seq, obu_type, frame_type, refresh_frame_flags)?;
        write_refresh_frame_flags(w, seq, refresh_arm, refresh_frame_flags)?;
        let default_dims = if core.cur_mfh_id.is_zero() {
            Some((
                seq.general.max_frame_width.get(),
                seq.general.max_frame_height.get(),
            ))
        } else {
            mfh.map(|r| r.default_dims(seq))
        };
        write_frame_size(
            w,
            &frame_size,
            frame_size_override_flag,
            u32::from(seq.general.frame_width_bits.get()),
            u32::from(seq.general.frame_height_bits.get()),
            default_dims,
        )?;
        write_screen_content_params(
            w,
            allow_scc,
            force_imv,
            scc.seq_force_screen_content_tools,
            scc.seq_force_integer_mv,
        )?;
        write_intrabc_params(w, intrabc, true, inter.allow_frame_max_bvp_drl_bits)?;
        w.write_flag(disable_cdf_update)?;
        write_tile_info(w, tile_info, seq, frame_size, true, false, false)?;
        write_quantization_params(w, quantization, seq, false)?;
        write_segmentation_params(w, segmentation, seg, mfh)?;
        write_setup_qm_params(w, qm, seq, segmentation.segmentation_enabled)?;
        write_delta_q_params(w, delta_q, quantization.base_q_idx)?;
        write_lossless_info(
            w,
            lossless,
            seq,
            quantization,
            qm,
            delta_q,
            segmentation,
            seg.max_segments,
        )?;
        let coded_lossless = lossless.coded_lossless;
        write_deblocking_filter_params(
            w,
            deblocking,
            coded_lossless,
            seq.num_planes(),
            filter.df_par_bits_minus_2,
            inter.enable_df_sub_pu && core.frame_type == Some(FrameType::Inter),
            mfh,
        )?;
        write_gdf_params(
            w,
            gdf,
            coded_lossless,
            seq,
            GdfGeometry {
                sb_size: seq.frame_sb_size(true),
                mi_cols: tile_info.mi_col_starts.last().copied().unwrap_or(0),
                mi_rows: tile_info.mi_row_starts.last().copied().unwrap_or(0),
                tile_cols: tile_info.tile_cols,
                tile_rows: tile_info.tile_rows,
                mi_col_starts: &tile_info.mi_col_starts,
                mi_row_starts: &tile_info.mi_row_starts,
            },
        )?;
        write_cdef_params(w, cdef, coded_lossless, seq)?;
        write_lr_params(
            w,
            lr,
            coded_lossless,
            seq.num_planes(),
            filter,
            LrGeometry::new(seq.frame_sb_size(true), seq.general.chroma_format_idc),
        )?;
        write_ccso_params(w, ccso, coded_lossless, seq)?;
        write_intra_tail(
            w,
            tail,
            &FrameTailInput {
                coded_lossless,
                film_grain_params_present,
                single_picture_header_flag: single_picture,
                immediate_output_frame,
                implicit_output_frame,
            },
        )
    })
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
        init_core_from_prefix, parse_core_body, parse_frame_header_prefix,
    };
    let mut reader = crate::bitio::BitReader::new(data, crate::span::ByteOffset::new(0));
    let prefix = parse_frame_header_prefix(&mut reader, obu_type, Some(first_pic))?;
    let mut core = init_core_from_prefix(&prefix, obu_type, first_pic);
    parse_core_body(&mut reader, &mut core, seq, mfh, None)?;
    core.consumed_bits = reader.consumed_bits();
    Ok(core)
}

#[cfg(test)]
include!("frame_header_core_tests.rs");
#[cfg(test)]
include!("frame_header_core_proptests.rs");
