// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_core::headers::frame::{FrameHeaderCore, GdfGeometry, gdf_block_size};
use splot_core::headers::sequence::SequenceHeader;
use splot_core::span::ByteOffset;
use splot_core::symbol::SymbolDecoder;
use std::ops::Range;

use crate::bitstream::tile_payload::{DecodeBlockFrontier, DecodeTileWorkUnit, TileCdfSelector};
use crate::error::Result;
use crate::filters::gdf::GdfBlockGrid;

use super::super::selectable_symbol_read_error;
use super::UnitWindow;
use crate::bitstream::tile_payload::BlockSymbolTraceReadError;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GdfState {
    active: bool,
    block_size: usize,
    gdf_size4_mask: usize,
    gdf_size4_shift: u32,
    window: UnitWindow,
    values: Vec<u8>,
}

impl GdfState {
    pub fn for_tile(
        &self,
        mi_rows: Range<usize>,
        mi_cols: Range<usize>,
        spare: Option<Self>,
    ) -> Result<Self> {
        let mut values = spare.map(|s| s.values).unwrap_or_default();
        if !self.active {
            values.clear();
            return Ok(Self {
                values,
                ..Self::inactive()
            });
        }
        let window = self.window.tile(&mi_rows, &mi_cols, self.block_size / 4);
        Ok(Self {
            window,
            values: Self::grid_values(window, values)?,
            ..*self
        })
    }

    fn grid_values(window: UnitWindow, mut values: Vec<u8>) -> Result<Vec<u8>> {
        let len = window.len().ok_or_else(gdf_state_error)?;
        values.clear();
        values
            .try_reserve_exact(len)
            .map_err(|_| gdf_allocation_error())?;
        values.resize(len, 2);
        Ok(values)
    }

    pub fn new(
        mi_rows: usize,
        mi_cols: usize,
        sequence: &SequenceHeader,
        core: &FrameHeaderCore,
    ) -> Result<Self> {
        Self::new_reusing(mi_rows, mi_cols, sequence, core, &mut Vec::new())
    }

    pub(crate) fn new_reusing(
        mi_rows: usize,
        mi_cols: usize,
        sequence: &SequenceHeader,
        core: &FrameHeaderCore,
        spare: &mut Vec<u8>,
    ) -> Result<Self> {
        if !core
            .gdf_params
            .as_ref()
            .is_some_and(|g| g.gdf_frame_enable && g.gdf_per_block == Some(true))
        {
            return Ok(Self::inactive());
        }
        let filter = sequence.filter.as_ref().ok_or_else(gdf_state_error)?;
        let partition = sequence.partition.as_ref().ok_or_else(gdf_state_error)?;
        let frame_is_intra = core.frame_is_intra.ok_or_else(gdf_state_error)?;
        let sb_size = partition.frame_sb_size(frame_is_intra);
        let tile = core.tile_info.as_ref().ok_or_else(gdf_state_error)?;
        let geometry = GdfGeometry {
            sb_size,
            mi_cols: u32::try_from(mi_cols).map_err(|_| gdf_state_error())?,
            mi_rows: u32::try_from(mi_rows).map_err(|_| gdf_state_error())?,
            tile_cols: tile.tile_cols,
            tile_rows: tile.tile_rows,
            mi_col_starts: &tile.mi_col_starts,
            mi_row_starts: &tile.mi_row_starts,
        };
        let block_size = usize::try_from(gdf_block_size(filter.gdf_unit_matches_sb_size, geometry))
            .map_err(|_| gdf_state_error())?;
        let sb_size4 = splot_core::tile::num_4x4_blocks_wide(sb_size) as usize;
        let unit_mi = block_size / 4;
        if !unit_mi.is_power_of_two() || !unit_mi.is_multiple_of(sb_size4) {
            return Err(gdf_state_error());
        }
        let window = UnitWindow::frame(mi_rows.div_ceil(unit_mi), mi_cols.div_ceil(unit_mi));
        Ok(Self {
            active: true,
            block_size,
            gdf_size4_mask: unit_mi - 1,
            gdf_size4_shift: unit_mi.trailing_zeros(),
            window,
            values: Self::grid_values(window, core::mem::take(spare))?,
        })
    }

    fn inactive() -> Self {
        Self {
            active: false,
            block_size: 0,
            gdf_size4_mask: 0,
            gdf_size4_shift: 0,
            window: UnitWindow::default(),
            values: Vec::new(),
        }
    }

    #[expect(clippy::inline_always, reason = "measured: a per-leaf guard")]
    #[inline(always)]
    pub(crate) fn read_for_block(
        &mut self,
        work_unit: &mut DecodeTileWorkUnit,
        symbols: &mut SymbolDecoder<'_>,
        frontier: &DecodeBlockFrontier,
        tile_offset: ByteOffset,
    ) -> Result<()> {
        match self.unit_for(frontier) {
            Some(unit) => self.read_unit(work_unit, symbols, unit, tile_offset),
            None => Ok(()),
        }
    }

    #[inline(never)]
    fn read_unit(
        &mut self,
        work_unit: &mut DecodeTileWorkUnit,
        symbols: &mut SymbolDecoder<'_>,
        (unit_row, unit_col): (usize, usize),
        tile_offset: ByteOffset,
    ) -> Result<()> {
        let index = self
            .window
            .index(unit_row, unit_col)
            .ok_or_else(gdf_state_error)?;
        let value = work_unit
            .cdf_mut()
            .tile_cdfs_mut()
            .read_block_symbol_trace(TileCdfSelector::UseGdf, symbols)
            .map_err(|e| match e {
                BlockSymbolTraceReadError::Cdf(_) => gdf_state_error(),
                BlockSymbolTraceReadError::Symbol(_) => {
                    selectable_symbol_read_error(tile_offset, "5.20.10.3")
                }
            })?
            .get();
        if value > 1 {
            return Err(gdf_state_error());
        }
        self.values[index] = value;
        Ok(())
    }

    #[expect(clippy::inline_always, reason = "measured: a per-leaf guard")]
    #[inline(always)]
    pub fn unit_for(&self, frontier: &DecodeBlockFrontier) -> Option<(usize, usize)> {
        if !self.active
            || frontier.is_chroma_part()
            || (frontier.r | frontier.c) & self.gdf_size4_mask != 0
        {
            return None;
        }
        Some((
            frontier.r >> self.gdf_size4_shift,
            frontier.c >> self.gdf_size4_shift,
        ))
    }

    pub fn units(&self) -> impl Iterator<Item = (usize, usize)> {
        self.window.units()
    }
    pub const fn block_size(&self) -> usize {
        self.block_size
    }

    pub(crate) fn merge_tile(
        &mut self,
        tile: &Self,
        mi_rows: Range<usize>,
        mi_cols: Range<usize>,
    ) -> Result<()> {
        if self.active != tile.active
            || self.block_size != tile.block_size
            || self.gdf_size4_mask != tile.gdf_size4_mask
            || self.gdf_size4_shift != tile.gdf_size4_shift
            || !self.window.is_frame()
        {
            return Err(gdf_state_error());
        }
        if !self.active {
            return Ok(());
        }
        if tile.window != self.window.tile(&mi_rows, &mi_cols, self.block_size / 4) {
            return Err(gdf_state_error());
        }
        self.window
            .merge(tile.window, &tile.values, &mut self.values)
            .ok_or_else(gdf_state_error)
    }

    pub(crate) fn into_grid(self) -> Result<Option<GdfBlockGrid>> {
        if !self.active {
            return Ok(None);
        }
        if !self.window.is_frame() {
            return Err(gdf_state_error());
        }
        GdfBlockGrid::new(
            self.block_size,
            self.window.rows,
            self.window.cols,
            self.values,
        )
        .map(Some)
        .ok_or_else(gdf_state_error)
    }
}

fn gdf_state_error() -> crate::error::DecodeError {
    crate::error::DecodeHeaderStateError::InvalidGdfFilterState.into()
}

fn gdf_allocation_error() -> crate::error::DecodeError {
    splot_recon::ReconError::WorkspaceAllocationFailed {
        plane: splot_recon::PlaneId::Y,
        context: "GDF block grid",
    }
    .into()
}

#[cfg(test)]
#[path = "gdf_tests.rs"]
mod tests;
