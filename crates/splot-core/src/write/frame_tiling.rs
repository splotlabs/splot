// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 frame-header `tile_info()` writer (§ 5.18.7.2, `ENC-BITSTREAM-WRITER`).

use crate::bitio::BitReader;
use crate::headers::frame::{FrameSize, TileInfo, uniform_eligible};
use crate::headers::sequence::{SequenceHeader, SuperblockSize};
use crate::span::ByteOffset;
#[cfg(test)]
use crate::tile::TileParams;
use crate::tile::{
    ReuseTileParamsInput, TileParamsInput, TileStarts, mi_width_log2, num_4x4_blocks_wide,
    parse_tile_layout, reuse_tile_params,
};
use crate::write::bit_writer::BitWriter;
use crate::write::error::{WriteError, WriteResult, reject_fh};
use crate::write::seq_tile::{compute_tile_grid, write_tile_params};

fn branch_sb_shift2(uniform: bool, seq_sb_size: SuperblockSize, sb_size: SuperblockSize) -> u32 {
    mi_width_log2(if uniform { seq_sb_size } else { sb_size }).min(31)
}

/// Writes `tile_info()` (AV2 v1.0.0 § 5.18.7.2), the inverse of [`crate::headers::frame::parse_tile_info`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_tile_info(
    writer: &mut BitWriter,
    info: &TileInfo,
    seq: &SequenceHeader,
    frame_size: FrameSize,
    frame_is_intra: bool,
    is_bridge: bool,
    tip_frame_as_output: bool,
) -> WriteResult<()> {
    writer.draft(|w| {
        let unwritable = || WriteError::UnwritableSequenceHeader {
            feature: "AV2-5.18.7-SEGMENTATION-TILING",
        };
        let (partition, tq, tile) = (
            seq.partition.as_ref().ok_or_else(unwritable)?,
            seq.transform_quant_entropy
                .as_ref()
                .ok_or_else(unwritable)?,
            seq.tile.as_ref().ok_or_else(unwritable)?,
        );
        let sb_size = seq.frame_sb_size(frame_is_intra);
        let (sb4x4, sb_shift) = (num_4x4_blocks_wide(sb_size), mi_width_log2(sb_size));
        let mi_cols = 2 * (frame_size.width.saturating_add(7) >> 3);
        let mi_rows = 2 * (frame_size.height.saturating_add(7) >> 3);
        let sb_cols = mi_cols.saturating_add(sb4x4 - 1) >> sb_shift;
        let sb_rows = mi_rows.saturating_add(sb4x4 - 1) >> sb_shift;
        let eligible = match (
            !is_bridge && tile.seq_tile_info_present_flag,
            tile.params.as_ref(),
        ) {
            (false, _) => false,
            (true, None) => return Err(unwritable()),
            (true, Some(sp)) => {
                if sp.uniform_spacing {
                    uniform_eligible(sp.tile_rows_log2, sb_rows)
                        && uniform_eligible(sp.tile_cols_log2, sb_cols)
                } else {
                    sp.sb_cols == sb_cols && sp.sb_rows == sb_rows
                }
            }
        };
        if eligible && tile.allow_tile_info_change.unwrap_or(false) {
            w.write_flag(info.reuse_tile_info)?;
        } else {
            reject_fh(info.reuse_tile_info != eligible, "reuse_tile_info")?;
        }
        let seq_sb_size = partition.seq_sb_size();
        if info.reuse_tile_info {
            reject_fh(info.tile_params.is_some(), "tile_params")?;
            let sp = tile
                .params
                .as_ref()
                .ok_or(WriteError::NonCanonicalFrameHeader {
                    what: "reuse_tile_info",
                })?;
            let (sr, sc): (&[u32], &[u32]) = if sp.uniform_spacing {
                (&[], &[])
            } else {
                (&tile.seq_sb_row_starts, &tile.seq_sb_col_starts)
            };
            let reused = reuse_tile_params(ReuseTileParamsInput {
                uniform_spacing: sp.uniform_spacing,
                seq_sb_row_starts: sr,
                seq_tile_rows: sp.tile_rows,
                seq_tile_rows_log2: sp.tile_rows_log2,
                seq_sb_col_starts: sc,
                seq_tile_cols: sp.tile_cols,
                seq_tile_cols_log2: sp.tile_cols_log2,
                seq_sb_size,
                sb_size,
                mi_cols,
                mi_rows,
            });
            let shift2 = branch_sb_shift2(sp.uniform_spacing, seq_sb_size, sb_size);
            reject_fh(
                info.tile_cols != reused.tile_cols
                    || info.tile_rows != reused.tile_rows
                    || info.tile_cols_log2 != reused.tile_cols_log2
                    || info.tile_rows_log2 != reused.tile_rows_log2
                    || !starts_eq(&info.mi_col_starts, &reused.sb_col_starts, shift2, mi_cols)
                    || !starts_eq(&info.mi_row_starts, &reused.sb_row_starts, shift2, mi_rows),
                "reuse_tile_params",
            )?;
        } else {
            let params = info
                .tile_params
                .as_ref()
                .ok_or(WriteError::NonCanonicalFrameHeader {
                    what: "tile_params",
                })?;
            let input = TileParamsInput {
                frame_width: frame_size.width,
                frame_height: frame_size.height,
                uniform_sb_size: seq_sb_size,
                sb_size,
                is_bridge,
                seq_tier: seq.general.seq_tier,
                seq_level_idx: seq.general.seq_level_idx,
            };
            let layout = if is_bridge {
                parse_tile_layout(&mut BitReader::new(&[], ByteOffset::new(0)), input).map_err(
                    |_| WriteError::NonCanonicalFrameHeader {
                        what: "tile_params_level",
                    },
                )?
            } else {
                reject_fh(compute_tile_grid(&input).is_none(), "tile_params_level")?;
                let shift2 = branch_sb_shift2(params.uniform_spacing, seq_sb_size, sb_size);
                let (sb_col_starts, sb_row_starts) = (
                    drop_last_shifted(&info.mi_col_starts, shift2),
                    drop_last_shifted(&info.mi_row_starts, shift2),
                );
                if params.uniform_spacing {
                    reject_fh(
                        !sb_col_starts.windows(2).all(|x| x[1] > x[0]),
                        "mi_col_starts",
                    )?;
                    reject_fh(
                        !sb_row_starts.windows(2).all(|x| x[1] > x[0]),
                        "mi_row_starts",
                    )?;
                } else {
                    reject_fh(!valid_tile_starts(&sb_col_starts, sb_cols), "mi_col_starts")?;
                    reject_fh(!valid_tile_starts(&sb_row_starts, sb_rows), "mi_row_starts")?;
                }
                let mut scratch = BitWriter::new();
                write_tile_params(&mut scratch, params, &sb_col_starts, &sb_row_starts, &input)?;
                w.append(&scratch)?;
                let bytes = scratch.into_bytes();
                parse_tile_layout(&mut BitReader::new(&bytes, ByteOffset::new(0)), input).map_err(
                    |_| WriteError::NonCanonicalFrameHeader {
                        what: "tile_params_level",
                    },
                )?
            };
            let shift2 = layout.sb_shift2.min(31);
            reject_fh(
                *params != layout.params
                    || info.tile_cols != layout.params.tile_cols
                    || info.tile_rows != layout.params.tile_rows
                    || info.tile_cols_log2 != layout.params.tile_cols_log2
                    || info.tile_rows_log2 != layout.params.tile_rows_log2
                    || !starts_eq(&info.mi_col_starts, &layout.sb_col_starts, shift2, mi_cols)
                    || !starts_eq(&info.mi_row_starts, &layout.sb_row_starts, shift2, mi_rows),
                "tile_params_summary",
            )?;
        }
        if (info.tile_cols > 1 || info.tile_rows > 1) && !is_bridge && !tip_frame_as_output {
            if !tq.enable_avg_cdf || tq.avg_cdf_type == 0 {
                let n = u32::from(info.tile_rows_log2) + u32::from(info.tile_cols_log2);
                w.write_bits(info.context_update_tile_id, n)?;
            } else {
                reject_fh(info.context_update_tile_id != 0, "context_update_tile_id")?;
            }
            let tsb = info
                .tile_size_bytes
                .ok_or(WriteError::NonCanonicalFrameHeader {
                    what: "tile_size_bytes",
                })?;
            reject_fh(!(1..=4).contains(&tsb), "tile_size_bytes")?;
            w.write_bits(tsb - 1, 2)?;
        } else {
            reject_fh(info.context_update_tile_id != 0, "context_update_tile_id")?;
            reject_fh(info.tile_size_bytes.is_some(), "tile_size_bytes")?;
        }
        Ok(())
    })
}

fn drop_last_shifted(starts: &[u32], sb_shift2: u32) -> TileStarts {
    let body = starts.split_last().map_or(&[][..], |(_, b)| b);
    let mut out = TileStarts::default();
    out.extend_within(body.iter().map(|&mi| mi >> sb_shift2));
    out
}

fn valid_tile_starts(starts: &[u32], bound: u32) -> bool {
    !starts.is_empty()
        && starts[0] == 0
        && starts.last().is_some_and(|&last| last < bound)
        && starts.windows(2).all(|w| w[1] > w[0])
}

fn starts_eq(actual: &[u32], sb_starts: &[u32], sb_shift2: u32, end: u32) -> bool {
    actual.iter().copied().eq(sb_starts
        .iter()
        .map(|&s| s << sb_shift2)
        .chain(core::iter::once(end)))
}

#[cfg(test)]
include!("frame_tiling_tests.rs");
#[cfg(test)]
include!("frame_tiling_proptests.rs");
