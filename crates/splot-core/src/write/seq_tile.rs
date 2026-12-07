// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 sequence-header filter/tile writers and [`write_sequence_header`] (`ENC-BITSTREAM-WRITER`).

#[cfg(test)]
use crate::headers::sequence::Tier;
use crate::headers::sequence::{
    CdefOnSkipTxfm, SequenceFilterConfig, SequenceHeader, SequenceTileConfig, SuperblockSize,
};
use crate::tile::{
    MAX_TILE_AREA, MAX_TILE_COLS, MAX_TILE_ROWS, MAX_TILE_WIDTH, TileLayout, TileParams,
    TileParamsInput, TileStarts, mi_width_log2, num_4x4_blocks_wide, tile_log2,
    tile_scaling_factors, uniform_spacing,
};
use crate::write::bit_writer::BitWriter;
use crate::write::error::{WriteError, WriteResult, reject_seq};
use crate::write::seq_config::{
    write_sequence_inter_config, write_sequence_intra_config, write_sequence_partition_config,
    write_sequence_scc_config, write_sequence_segment_config,
    write_sequence_transform_quant_entropy_config,
};
use crate::write::seq_header::write_sequence_header_general;

const NO_LEVEL_IDX: u8 = 31;

/// Writes `sequence_filter_config()` (AV2 v1.0.0 § 5.4.10), the exact inverse of [`crate::headers::sequence::parse_sequence_filter_config`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_sequence_filter_config(
    writer: &mut BitWriter,
    config: &SequenceFilterConfig,
    single_picture: bool,
    seq_sb_size: SuperblockSize,
) -> WriteResult<()> {
    writer.draft(|w| {
        w.write_flag(config.disable_loopfilters_across_tiles)?;
        w.write_flag(config.enable_cdef)?;
        w.write_flag(config.enable_gdf)?;
        if config.enable_gdf && seq_sb_size == SuperblockSize::Block64x64 {
            w.write_flag(config.gdf_unit_matches_sb_size)?;
        } else {
            reject_seq(config.gdf_unit_matches_sb_size, "gdf_unit_matches_sb_size")?;
        }
        reject_seq(
            config.lr_uv_pc_wiener_disabled != config.enable_restoration,
            "lr_uv_pc_wiener_disabled",
        )?;
        w.write_flag(config.enable_restoration)?;
        if config.enable_restoration {
            w.write_flag(config.lr_pc_wiener_disabled)?;
            w.write_flag(config.lr_wiener_nonsep_disabled)?;
            w.write_flag(config.lr_tools_uv_present)?;
            if config.lr_tools_uv_present {
                w.write_flag(config.lr_uv_wiener_nonsep_disabled)?;
            } else {
                reject_seq(
                    config.lr_uv_wiener_nonsep_disabled != config.lr_wiener_nonsep_disabled,
                    "lr_uv_wiener_nonsep_disabled",
                )?;
            }
        } else {
            reject_seq(
                config.lr_pc_wiener_disabled
                    || config.lr_wiener_nonsep_disabled
                    || config.lr_tools_uv_present
                    || config.lr_uv_wiener_nonsep_disabled,
                "restoration_subfields",
            )?;
        }
        w.write_flag(config.enable_ccso)?;
        if config.enable_ccso {
            w.write_flag(config.ccso_unit_matches_sb_size)?;
        } else {
            reject_seq(
                config.ccso_unit_matches_sb_size,
                "ccso_unit_matches_sb_size",
            )?;
        }
        if single_picture {
            reject_seq(
                config.cdef_on_skip_txfm != CdefOnSkipTxfm::Adaptive,
                "cdef_on_skip_txfm",
            )?;
        } else {
            match config.cdef_on_skip_txfm {
                CdefOnSkipTxfm::AlwaysOn => w.write_bit(1)?,
                CdefOnSkipTxfm::Disabled => {
                    w.write_bit(0)?;
                    w.write_bit(1)?;
                }
                CdefOnSkipTxfm::Adaptive => {
                    w.write_bit(0)?;
                    w.write_bit(0)?;
                }
            }
        }
        w.write_bits_u8(config.df_par_bits_minus_2, 2)
    })
}

pub(crate) struct TileGrid {
    mi_cols: u32,
    mi_rows: u32,
    sb_cols: u32,
    sb_rows: u32,
    max_tile_width_sb: u32,
    min_log2_tile_cols: u8,
    max_log2_tile_cols: u8,
    max_log2_tile_rows: u8,
    min_log2_tiles: u8,
}

pub(crate) fn compute_tile_grid(input: &TileParamsInput) -> Option<TileGrid> {
    let sb4x4 = num_4x4_blocks_wide(input.sb_size);
    let sb_shift = mi_width_log2(input.sb_size);
    let mi_cols = 2 * (input.frame_width.saturating_add(7) >> 3);
    let mi_rows = 2 * (input.frame_height.saturating_add(7) >> 3);
    let sb_cols = mi_cols.saturating_add(sb4x4 - 1) >> sb_shift;
    let sb_rows = mi_rows.saturating_add(sb4x4 - 1) >> sb_shift;
    let level_idx = input.seq_level_idx.get();
    let (max_tile_width_sb, max_tile_area_sb) = if level_idx == NO_LEVEL_IDX {
        (sb_cols, sb_cols.saturating_mul(sb_rows))
    } else {
        let (width_sf, area_sf) = tile_scaling_factors(input.seq_tier, level_idx)?;
        (
            (width_sf * MAX_TILE_WIDTH) >> (sb_shift + 4),
            (area_sf * MAX_TILE_AREA) >> (2 * (sb_shift + 2) + 2),
        )
    };
    let min_log2_tile_cols = tile_log2(max_tile_width_sb, sb_cols);
    Some(TileGrid {
        mi_cols,
        mi_rows,
        sb_cols,
        sb_rows,
        max_tile_width_sb,
        min_log2_tile_cols,
        max_log2_tile_cols: tile_log2(1, sb_cols.min(MAX_TILE_COLS)),
        max_log2_tile_rows: tile_log2(1, sb_rows.min(MAX_TILE_ROWS)),
        min_log2_tiles: min_log2_tile_cols
            .max(tile_log2(max_tile_area_sb, sb_rows.saturating_mul(sb_cols))),
    })
}

/// Writes `sequence_tile_config()` (AV2 v1.0.0 § 5.4.2), the exact inverse of [`crate::headers::sequence::parse_sequence_tile_config`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_sequence_tile_config(
    writer: &mut BitWriter,
    config: &SequenceTileConfig,
    input: TileParamsInput,
) -> WriteResult<()> {
    writer.draft(|w| {
        reject_seq(input.is_bridge, "is_bridge")?;
        w.write_flag(config.seq_tile_info_present_flag)?;
        if !config.seq_tile_info_present_flag {
            return reject_seq(
                config.allow_tile_info_change.is_some()
                    || config.params.is_some()
                    || !config.seq_sb_col_starts.is_empty()
                    || !config.seq_sb_row_starts.is_empty(),
                "seq_tile_info_present_flag",
            );
        }
        let Some(params) = config.params.as_ref() else {
            return Err(WriteError::UnwritableSequenceHeader {
                feature: "AV2-5.4.2-SEQUENCE-TILE-CONFIG",
            });
        };
        let allow = config
            .allow_tile_info_change
            .ok_or(WriteError::NonCanonicalSequenceValue {
                what: "allow_tile_info_change",
            })?;
        w.write_flag(allow)?;
        write_tile_params(
            w,
            params,
            &config.seq_sb_col_starts,
            &config.seq_sb_row_starts,
            &input,
        )
    })
}

/// Writes the `tile_params()` (§ 5.18.7.3) bits at the sequence call site.
#[doc(hidden)]
pub fn write_tile_params(
    writer: &mut BitWriter,
    params: &TileParams,
    sb_col_starts: &[u32],
    sb_row_starts: &[u32],
    input: &TileParamsInput,
) -> WriteResult<()> {
    writer.draft(|w| {
        let grid = compute_tile_grid(input).ok_or(WriteError::NonCanonicalSequenceValue {
            what: "tile_params_level",
        })?;
        reject_seq(
            params.sb_cols != grid.sb_cols || params.sb_rows != grid.sb_rows,
            "tile_params_grid",
        )?;
        check_starts_monotonic(sb_col_starts, grid.sb_cols, "seq_sb_col_starts")?;
        check_starts_monotonic(sb_row_starts, grid.sb_rows, "seq_sb_row_starts")?;
        reject_seq(
            sb_col_starts.len() != params.tile_cols as usize
                || sb_row_starts.len() != params.tile_rows as usize,
            "tile_params_counts",
        )?;
        w.write_flag(params.uniform_spacing)?;
        if params.uniform_spacing {
            let cols_target = uniform_axis_log2_target(
                grid.min_log2_tile_cols,
                grid.max_log2_tile_cols,
                grid.mi_cols,
                input.uniform_sb_size,
                sb_col_starts,
                "seq_sb_col_starts",
            )?;
            write_increment_run(
                w,
                grid.min_log2_tile_cols,
                cols_target,
                grid.max_log2_tile_cols,
            )?;
            let cols = uniform_spacing(cols_target, grid.mi_cols, input.uniform_sb_size);
            let tile_cols_log2 = tile_log2(1, cols.count);
            let min_log2_tile_rows = grid.min_log2_tiles.saturating_sub(tile_cols_log2);
            let rows_target = uniform_axis_log2_target(
                min_log2_tile_rows,
                grid.max_log2_tile_rows,
                grid.mi_rows,
                input.uniform_sb_size,
                sb_row_starts,
                "seq_sb_row_starts",
            )?;
            write_increment_run(w, min_log2_tile_rows, rows_target, grid.max_log2_tile_rows)?;
            let rows = uniform_spacing(rows_target, grid.mi_rows, input.uniform_sb_size);
            reject_seq(
                cols.count != params.tile_cols
                    || rows.count != params.tile_rows
                    || tile_cols_log2 != params.tile_cols_log2
                    || tile_log2(1, rows.count) != params.tile_rows_log2
                    || !params.covers_cols
                    || !params.covers_rows,
                "tile_params_uniform",
            )?;
        } else {
            let mut widest_tile_sb = 1u32;
            for (i, &start_sb) in sb_col_starts.iter().enumerate() {
                let size_sb = sb_col_starts.get(i + 1).copied().unwrap_or(grid.sb_cols) - start_sb;
                widest_tile_sb = widest_tile_sb.max(size_sb);
                w.write_ns(
                    size_sb - 1,
                    (grid.sb_cols - start_sb).min(grid.max_tile_width_sb),
                )?;
            }
            let area = grid.sb_rows.saturating_mul(grid.sb_cols);
            let max_area = if grid.min_log2_tiles > 0 {
                area >> (u32::from(grid.min_log2_tiles) + 1)
            } else {
                area
            };
            let max_tile_height_sb = (max_area / widest_tile_sb).max(1);
            for (i, &start_sb) in sb_row_starts.iter().enumerate() {
                let size_sb = sb_row_starts.get(i + 1).copied().unwrap_or(grid.sb_rows) - start_sb;
                w.write_ns(
                    size_sb - 1,
                    (grid.sb_rows - start_sb).min(max_tile_height_sb),
                )?;
            }
            reject_seq(
                tile_log2(1, sb_col_starts.len() as u32) != params.tile_cols_log2
                    || tile_log2(1, sb_row_starts.len() as u32) != params.tile_rows_log2
                    || !params.covers_cols
                    || !params.covers_rows,
                "tile_params_non_uniform",
            )?;
        }
        Ok(())
    })
}

/// The § 5.18.7.3 layout that a uniform `tile_params()` of `cols_log2` x `rows_log2` tiles over `input` decodes to.
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
#[doc(hidden)]
pub fn uniform_tile_layout(
    input: &TileParamsInput,
    cols_log2: u8,
    rows_log2: u8,
) -> WriteResult<TileLayout> {
    let grid = compute_tile_grid(input).ok_or(WriteError::NonCanonicalSequenceValue {
        what: "tile_params_level",
    })?;
    let clamp = |log2: u8, min: u8, max: u8| log2.min(max).max(min.min(max));
    let cols_log2 = clamp(cols_log2, grid.min_log2_tile_cols, grid.max_log2_tile_cols);
    let cols = uniform_spacing(cols_log2, grid.mi_cols, input.uniform_sb_size);
    let tile_cols_log2 = tile_log2(1, cols.count);
    let rows_log2 = clamp(
        rows_log2,
        grid.min_log2_tiles.saturating_sub(tile_cols_log2),
        grid.max_log2_tile_rows,
    );
    let rows = uniform_spacing(rows_log2, grid.mi_rows, input.uniform_sb_size);
    Ok(TileLayout {
        params: TileParams {
            tile_cols: cols.count,
            tile_rows: rows.count,
            tile_cols_log2,
            tile_rows_log2: tile_log2(1, rows.count),
            sb_cols: grid.sb_cols,
            sb_rows: grid.sb_rows,
            uniform_spacing: true,
            covers_cols: true,
            covers_rows: true,
        },
        sb_col_starts: cols.starts,
        sb_row_starts: rows.starts,
        sb_shift2: mi_width_log2(input.uniform_sb_size),
    })
}

/// The § 5.18.7.3 non-uniform layout (`uniform_tile_spacing_flag = 0`) whose tiles start at `sb_col_starts` and `sb_row_starts`.
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
#[doc(hidden)]
pub fn explicit_tile_layout(
    input: &TileParamsInput,
    sb_col_starts: &[u32],
    sb_row_starts: &[u32],
) -> WriteResult<TileLayout> {
    let grid = compute_tile_grid(input).ok_or(WriteError::NonCanonicalSequenceValue {
        what: "tile_params_level",
    })?;
    let starts = |s: &[u32], max: u32, what| {
        TileStarts::from_iter_checked(s.iter().copied())
            .filter(|st| st.len() <= max as usize)
            .ok_or(WriteError::NonCanonicalSequenceValue { what })
    };
    let (cols, rows) = (
        starts(sb_col_starts, MAX_TILE_COLS, "tile_col_starts")?,
        starts(sb_row_starts, MAX_TILE_ROWS, "tile_row_starts")?,
    );
    let params = TileParams {
        tile_cols: cols.len() as u32,
        tile_rows: rows.len() as u32,
        tile_cols_log2: tile_log2(1, cols.len() as u32),
        tile_rows_log2: tile_log2(1, rows.len() as u32),
        sb_cols: grid.sb_cols,
        sb_rows: grid.sb_rows,
        uniform_spacing: false,
        covers_cols: true,
        covers_rows: true,
    };
    write_tile_params(&mut BitWriter::new(), &params, &cols, &rows, input)?;
    Ok(TileLayout {
        params,
        sb_col_starts: cols,
        sb_row_starts: rows,
        sb_shift2: mi_width_log2(input.sb_size),
    })
}

fn write_increment_run(writer: &mut BitWriter, start: u8, target: u8, max: u8) -> WriteResult<()> {
    writer.write_tu(
        u32::from(target.saturating_sub(start)),
        u32::from(max.saturating_sub(start)),
    )
}

fn uniform_axis_log2_target(
    min_log2: u8,
    max_log2: u8,
    mi_size: u32,
    uniform_sb_size: SuperblockSize,
    expected_starts: &[u32],
    what: &'static str,
) -> WriteResult<u8> {
    (min_log2..=max_log2)
        .find(|&t| uniform_spacing(t, mi_size, uniform_sb_size).starts.as_ref() == expected_starts)
        .ok_or(WriteError::NonCanonicalSequenceValue { what })
}

fn check_starts_monotonic(starts: &[u32], bound: u32, what: &'static str) -> WriteResult<()> {
    reject_seq(
        starts.is_empty() || starts[0] != 0 || starts[0] >= bound,
        what,
    )?;
    let mut prev = starts[0];
    for &start in &starts[1..] {
        reject_seq(start <= prev || start >= bound, what)?;
        prev = start;
    }
    Ok(())
}

/// Writes the `sequence_header_obu()` payload (AV2 v1.0.0 § 5.4.1), the inverse of [`crate::headers::sequence::parse_sequence_header`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_sequence_header(writer: &mut BitWriter, header: &SequenceHeader) -> WriteResult<()> {
    writer.draft_aligned(|w| {
        if let Some(feature) = header.unimplemented_at {
            return Err(WriteError::UnwritableSequenceHeader { feature });
        }
        if let Some(feature) = header
            .tile
            .as_ref()
            .and_then(SequenceTileConfig::unimplemented_at)
        {
            return Err(WriteError::UnwritableSequenceHeader { feature });
        }
        let general = &header.general;
        let monochrome = general.chroma_format_idc.is_monochrome();
        let single_picture = general.single_picture_header_flag;
        let partition = unwrap_config(header.partition.as_ref(), "partition")?;
        let segment = unwrap_config(header.segment.as_ref(), "segment")?;
        let intra = unwrap_config(header.intra.as_ref(), "intra")?;
        let inter = unwrap_config(header.inter.as_ref(), "inter")?;
        let scc = unwrap_config(header.screen_content.as_ref(), "screen_content")?;
        let tqe = unwrap_config(
            header.transform_quant_entropy.as_ref(),
            "transform_quant_entropy",
        )?;
        let filter = unwrap_config(header.filter.as_ref(), "filter")?;
        let tile = unwrap_config(header.tile.as_ref(), "tile")?;
        let film_grain =
            header
                .film_grain_params_present
                .ok_or(WriteError::NonCanonicalSequenceValue {
                    what: "film_grain_params_present",
                })?;
        write_sequence_header_general(w, general)?;
        write_sequence_partition_config(w, partition, monochrome, single_picture)?;
        let seq_sb_size = partition.seq_sb_size();
        write_sequence_segment_config(w, segment)?;
        write_sequence_intra_config(w, intra, monochrome)?;
        write_sequence_inter_config(w, inter, single_picture)?;
        write_sequence_scc_config(w, scc, single_picture)?;
        write_sequence_transform_quant_entropy_config(w, tqe, monochrome, single_picture)?;
        write_sequence_filter_config(w, filter, single_picture, seq_sb_size)?;
        write_sequence_tile_config(
            w,
            tile,
            TileParamsInput {
                frame_width: general.max_frame_width.get(),
                frame_height: general.max_frame_height.get(),
                uniform_sb_size: seq_sb_size,
                sb_size: seq_sb_size,
                is_bridge: false,
                seq_tier: general.seq_tier,
                seq_level_idx: general.seq_level_idx,
            },
        )?;
        w.write_flag(film_grain)
    })
}

fn unwrap_config<'a, T>(config: Option<&'a T>, what: &'static str) -> WriteResult<&'a T> {
    config.ok_or(WriteError::NonCanonicalSequenceValue { what })
}

#[cfg(test)]
include!("seq_tile_tests.rs");
#[cfg(test)]
include!("seq_tile_proptests.rs");
