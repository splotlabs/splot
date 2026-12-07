// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 frame-header **tile_info** writer (`ENC-BITSTREAM-WRITER`) — the byte-exact
//! inverse of the `tile_info()` parser (§ 5.18.7.2,
//! `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18-7-2`) in
//! [`crate::headers::frame`]:

use crate::bitio::BitReader;
use crate::headers::frame::{FrameSize, TileInfo, uniform_eligible};
use crate::headers::sequence::{SequenceHeader, SuperblockSize};
use crate::span::ByteOffset;
use crate::tile::{
    ReuseTileParamsInput, TileParams, TileParamsInput, mi_width_log2, num_4x4_blocks_wide,
    parse_tile_layout, reuse_tile_params,
};
use crate::write::bit_writer::BitWriter;
use crate::write::error::{WriteError, WriteResult};
use crate::write::seq_tile::{compute_tile_grid, write_tile_params};

struct TileInfoGrid {
    sb_size: SuperblockSize,
    mi_cols: u32,
    mi_rows: u32,
    eligible: bool,
}

fn branch_sb_shift2(uniform: bool, seq_sb_size: SuperblockSize, sb_size: SuperblockSize) -> u32 {
    let shift = if uniform {
        mi_width_log2(seq_sb_size)
    } else {
        mi_width_log2(sb_size)
    };
    shift.min(31)
}

fn compute_tile_info_grid(
    seq: &SequenceHeader,
    frame_size: FrameSize,
    frame_is_intra: bool,
    is_bridge: bool,
) -> WriteResult<TileInfoGrid> {
    let tile = seq
        .tile
        .as_ref()
        .ok_or(WriteError::UnwritableSequenceHeader {
            feature: "AV2-5.18.7-SEGMENTATION-TILING",
        })?;
    let sb_size = seq.frame_sb_size(frame_is_intra);
    let sb4x4 = num_4x4_blocks_wide(sb_size);
    let sb_shift = mi_width_log2(sb_size);
    let mi_cols = 2 * (frame_size.width.saturating_add(7) >> 3);
    let mi_rows = 2 * (frame_size.height.saturating_add(7) >> 3);
    let sb_cols = mi_cols.saturating_add(sb4x4 - 1) >> sb_shift;
    let sb_rows = mi_rows.saturating_add(sb4x4 - 1) >> sb_shift;

    let have_tile_params = !is_bridge && tile.seq_tile_info_present_flag;

    let eligible = match (have_tile_params, tile.params.as_ref()) {
        (false, _) => false,
        (true, None) => {
            return Err(WriteError::UnwritableSequenceHeader {
                feature: "AV2-5.18.7-SEGMENTATION-TILING",
            });
        }
        (true, Some(sp)) => {
            if sp.uniform_spacing {
                uniform_eligible(sp.tile_rows_log2, sb_rows)
                    && uniform_eligible(sp.tile_cols_log2, sb_cols)
            } else {
                sp.sb_cols == sb_cols && sp.sb_rows == sb_rows
            }
        }
    };

    Ok(TileInfoGrid {
        sb_size,
        mi_cols,
        mi_rows,
        eligible,
    })
}

/// Writes `tile_info()` (AV2 v1.0.0 § 5.18.7.2).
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
    let (Some(partition), Some(tq), Some(tile)) = (
        seq.partition.as_ref(),
        seq.transform_quant_entropy.as_ref(),
        seq.tile.as_ref(),
    ) else {
        return Err(WriteError::UnwritableSequenceHeader {
            feature: "AV2-5.18.7-SEGMENTATION-TILING",
        });
    };
    let grid = check_tile_info_encodable(
        info,
        seq,
        frame_size,
        frame_is_intra,
        is_bridge,
        tip_frame_as_output,
    )?;

    if grid.eligible && tile.allow_tile_info_change.unwrap_or(false) {
        writer.write_flag(info.reuse_tile_info)?;
    }

    if !info.reuse_tile_info && !is_bridge {
        let params = info
            .tile_params
            .as_ref()
            .ok_or(WriteError::NonCanonicalFrameHeader {
                what: "tile_params",
            })?;
        let sb_shift2 = branch_sb_shift2(
            params.uniform_spacing,
            partition.seq_sb_size(),
            grid.sb_size,
        );
        let (sb_col_starts, sb_row_starts) = explicit_sb_starts(info, sb_shift2);
        write_tile_params(
            writer,
            params,
            &sb_col_starts,
            &sb_row_starts,
            &explicit_input(seq, frame_size, &grid, is_bridge)?,
        )?;
    }

    let multi_tile = info.tile_cols > 1 || info.tile_rows > 1;
    if multi_tile && !is_bridge && !tip_frame_as_output {
        if !tq.enable_avg_cdf || tq.avg_cdf_type == 0 {
            let n = u32::from(info.tile_rows_log2) + u32::from(info.tile_cols_log2);
            writer.write_bits(info.context_update_tile_id, n)?;
        }
        let tile_size_bytes = info
            .tile_size_bytes
            .ok_or(WriteError::NonCanonicalFrameHeader {
                what: "tile_size_bytes",
            })?;
        writer.write_bits(tile_size_bytes - 1, 2)?;
    }
    Ok(())
}

fn explicit_sb_starts(
    info: &TileInfo,
    sb_shift2: u32,
) -> (crate::tile::TileStarts, crate::tile::TileStarts) {
    let drop_last = |starts: &[u32]| -> crate::tile::TileStarts {
        let body = starts.split_last().map_or(&[][..], |(_, body)| body);
        let mut out = crate::tile::TileStarts::default();
        out.extend_within(body.iter().map(|&mi| mi >> sb_shift2));
        out
    };
    (
        drop_last(&info.mi_col_starts),
        drop_last(&info.mi_row_starts),
    )
}

fn valid_tile_starts(starts: &[u32], bound: u32) -> bool {
    !starts.is_empty()
        && starts[0] == 0
        && starts.last().is_some_and(|&last| last < bound)
        && starts.windows(2).all(|w| w[1] > w[0])
}

fn sb_dims(grid: &TileInfoGrid) -> (u32, u32) {
    let sb4x4 = num_4x4_blocks_wide(grid.sb_size);
    let sb_shift = mi_width_log2(grid.sb_size);
    let sb_cols = grid.mi_cols.saturating_add(sb4x4 - 1) >> sb_shift;
    let sb_rows = grid.mi_rows.saturating_add(sb4x4 - 1) >> sb_shift;
    (sb_cols, sb_rows)
}

fn explicit_input(
    seq: &SequenceHeader,
    frame_size: FrameSize,
    grid: &TileInfoGrid,
    is_bridge: bool,
) -> WriteResult<TileParamsInput> {
    let partition = seq
        .partition
        .as_ref()
        .ok_or(WriteError::UnwritableSequenceHeader {
            feature: "AV2-5.18.7-SEGMENTATION-TILING",
        })?;
    Ok(TileParamsInput {
        frame_width: frame_size.width,
        frame_height: frame_size.height,
        uniform_sb_size: partition.seq_sb_size(),
        sb_size: grid.sb_size,
        is_bridge,
        seq_tier: seq.general.seq_tier,
        seq_level_idx: seq.general.seq_level_idx,
    })
}

fn check_tile_info_encodable(
    info: &TileInfo,
    seq: &SequenceHeader,
    frame_size: FrameSize,
    frame_is_intra: bool,
    is_bridge: bool,
    tip_frame_as_output: bool,
) -> WriteResult<TileInfoGrid> {
    let tile = seq
        .tile
        .as_ref()
        .ok_or(WriteError::UnwritableSequenceHeader {
            feature: "AV2-5.18.7-SEGMENTATION-TILING",
        })?;
    let grid = compute_tile_info_grid(seq, frame_size, frame_is_intra, is_bridge)?;

    let reuse_signaled = grid.eligible && tile.allow_tile_info_change.unwrap_or(false);
    if !reuse_signaled {
        let inferred = grid.eligible;
        if info.reuse_tile_info != inferred {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "reuse_tile_info",
            });
        }
    }

    if info.reuse_tile_info {
        check_reuse_layout(info, seq, &grid)?;
    } else {
        check_explicit_layout(info, seq, frame_size, &grid, is_bridge)?;
    }

    check_trailing_fields(info, seq, is_bridge, tip_frame_as_output)?;
    Ok(grid)
}

fn check_reuse_layout(
    info: &TileInfo,
    seq: &SequenceHeader,
    grid: &TileInfoGrid,
) -> WriteResult<()> {
    let (Some(partition), Some(tile)) = (seq.partition.as_ref(), seq.tile.as_ref()) else {
        return Err(WriteError::UnwritableSequenceHeader {
            feature: "AV2-5.18.7-SEGMENTATION-TILING",
        });
    };
    if info.tile_params.is_some() {
        return Err(WriteError::NonCanonicalFrameHeader {
            what: "tile_params",
        });
    }
    let sp = tile
        .params
        .as_ref()
        .ok_or(WriteError::NonCanonicalFrameHeader {
            what: "reuse_tile_info",
        })?;
    let seq_sb_size = partition.seq_sb_size();

    let (seq_sb_row_starts, seq_sb_col_starts): (&[u32], &[u32]) = if sp.uniform_spacing {
        (&[], &[])
    } else {
        (&tile.seq_sb_row_starts, &tile.seq_sb_col_starts)
    };
    let reused = reuse_tile_params(ReuseTileParamsInput {
        uniform_spacing: sp.uniform_spacing,
        seq_sb_row_starts,
        seq_tile_rows: sp.tile_rows,
        seq_tile_rows_log2: sp.tile_rows_log2,
        seq_sb_col_starts,
        seq_tile_cols: sp.tile_cols,
        seq_tile_cols_log2: sp.tile_cols_log2,
        seq_sb_size,
        sb_size: grid.sb_size,
        mi_cols: grid.mi_cols,
        mi_rows: grid.mi_rows,
    });

    let sb_shift2 = branch_sb_shift2(sp.uniform_spacing, seq_sb_size, grid.sb_size);
    let mi_col_starts = reused
        .sb_col_starts
        .iter()
        .map(|&start| start << sb_shift2)
        .chain(std::iter::once(grid.mi_cols));
    let mi_row_starts = reused
        .sb_row_starts
        .iter()
        .map(|&start| start << sb_shift2)
        .chain(std::iter::once(grid.mi_rows));

    if info.tile_cols != reused.tile_cols
        || info.tile_rows != reused.tile_rows
        || info.tile_cols_log2 != reused.tile_cols_log2
        || info.tile_rows_log2 != reused.tile_rows_log2
        || !info.mi_col_starts.iter().copied().eq(mi_col_starts)
        || !info.mi_row_starts.iter().copied().eq(mi_row_starts)
    {
        return Err(WriteError::NonCanonicalFrameHeader {
            what: "reuse_tile_params",
        });
    }
    Ok(())
}

fn check_explicit_layout(
    info: &TileInfo,
    seq: &SequenceHeader,
    frame_size: FrameSize,
    grid: &TileInfoGrid,
    is_bridge: bool,
) -> WriteResult<()> {
    let partition = seq
        .partition
        .as_ref()
        .ok_or(WriteError::UnwritableSequenceHeader {
            feature: "AV2-5.18.7-SEGMENTATION-TILING",
        })?;
    let params = info
        .tile_params
        .as_ref()
        .ok_or(WriteError::NonCanonicalFrameHeader {
            what: "tile_params",
        })?;

    let input = explicit_input(seq, frame_size, grid, is_bridge)?;

    if is_bridge {
        return check_bridge_layout(info, params, &input, grid);
    }
    if compute_tile_grid(&input).is_none() {
        return Err(WriteError::NonCanonicalFrameHeader {
            what: "tile_params_level",
        });
    }
    let sb_shift2 = branch_sb_shift2(
        params.uniform_spacing,
        partition.seq_sb_size(),
        grid.sb_size,
    );
    let (sb_col_starts, sb_row_starts) = explicit_sb_starts(info, sb_shift2);

    if params.uniform_spacing {
        if !sb_col_starts.windows(2).all(|w| w[1] > w[0]) {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "mi_col_starts",
            });
        }
        if !sb_row_starts.windows(2).all(|w| w[1] > w[0]) {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "mi_row_starts",
            });
        }
    } else {
        let (sb_cols, sb_rows) = sb_dims(grid);
        if !valid_tile_starts(&sb_col_starts, sb_cols) {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "mi_col_starts",
            });
        }
        if !valid_tile_starts(&sb_row_starts, sb_rows) {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "mi_row_starts",
            });
        }
    }

    let mut scratch = BitWriter::new();
    write_tile_params(&mut scratch, params, &sb_col_starts, &sb_row_starts, &input)?;
    let scratch_bytes = scratch.into_bytes();
    let mut reader = BitReader::new(&scratch_bytes, ByteOffset::new(0));
    let layout =
        parse_tile_layout(&mut reader, input).map_err(|_| WriteError::NonCanonicalFrameHeader {
            what: "tile_params_level",
        })?;

    check_layout_summary(info, params, &layout, grid)
}

fn check_bridge_layout(
    info: &TileInfo,
    params: &TileParams,
    input: &TileParamsInput,
    grid: &TileInfoGrid,
) -> WriteResult<()> {
    let mut reader = BitReader::new(&[], ByteOffset::new(0));
    let layout = parse_tile_layout(&mut reader, *input).map_err(|_| {
        WriteError::NonCanonicalFrameHeader {
            what: "tile_params_level",
        }
    })?;

    check_layout_summary(info, params, &layout, grid)
}

fn check_trailing_fields(
    info: &TileInfo,
    seq: &SequenceHeader,
    is_bridge: bool,
    tip_frame_as_output: bool,
) -> WriteResult<()> {
    let tq = seq
        .transform_quant_entropy
        .as_ref()
        .ok_or(WriteError::UnwritableSequenceHeader {
            feature: "AV2-5.18.7-SEGMENTATION-TILING",
        })?;
    let multi_tile = info.tile_cols > 1 || info.tile_rows > 1;
    let trailing_read = multi_tile && !is_bridge && !tip_frame_as_output;
    if trailing_read {
        if !tq.enable_avg_cdf || tq.avg_cdf_type == 0 {
            let n = u32::from(info.tile_rows_log2) + u32::from(info.tile_cols_log2);
            if n > u32::BITS {
                return Err(WriteError::BitWidthTooLarge {
                    requested: n,
                    max: u32::BITS,
                });
            }
            let fits = n >= u32::BITS || info.context_update_tile_id < (1u32 << n);
            if !fits {
                return Err(WriteError::ValueTooWide {
                    value: u64::from(info.context_update_tile_id),
                    width_bits: n,
                });
            }
        } else if info.context_update_tile_id != 0 {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "context_update_tile_id",
            });
        }
        let tile_size_bytes = info
            .tile_size_bytes
            .ok_or(WriteError::NonCanonicalFrameHeader {
                what: "tile_size_bytes",
            })?;
        if !(1..=4).contains(&tile_size_bytes) {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "tile_size_bytes",
            });
        }
    } else {
        if info.context_update_tile_id != 0 {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "context_update_tile_id",
            });
        }
        if info.tile_size_bytes.is_some() {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "tile_size_bytes",
            });
        }
    }
    Ok(())
}

fn check_layout_summary(
    info: &TileInfo,
    params: &TileParams,
    layout: &crate::tile::TileLayout,
    grid: &TileInfoGrid,
) -> WriteResult<()> {
    let sb_shift2 = layout.sb_shift2.min(31);
    let mi_col_starts = layout
        .sb_col_starts
        .iter()
        .map(|&start| start << sb_shift2)
        .chain(std::iter::once(grid.mi_cols));
    let mi_row_starts = layout
        .sb_row_starts
        .iter()
        .map(|&start| start << sb_shift2)
        .chain(std::iter::once(grid.mi_rows));

    if *params != layout.params
        || info.tile_cols != layout.params.tile_cols
        || info.tile_rows != layout.params.tile_rows
        || info.tile_cols_log2 != layout.params.tile_cols_log2
        || info.tile_rows_log2 != layout.params.tile_rows_log2
        || !info.mi_col_starts.iter().copied().eq(mi_col_starts)
        || !info.mi_row_starts.iter().copied().eq(mi_row_starts)
    {
        return Err(WriteError::NonCanonicalFrameHeader {
            what: "tile_params_summary",
        });
    }
    Ok(())
}

#[cfg(test)]
include!("frame_tiling_tests.rs");
#[cfg(test)]
include!("frame_tiling_proptests.rs");
