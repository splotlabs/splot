// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_core::headers::frame::{FrameHeaderCore, GdfGeometry, gdf_block_size};
use splot_core::headers::sequence::SequenceHeader;
use splot_core::span::ByteOffset;
use splot_core::symbol::SymbolDecoder;
use std::ops::Range;

#[cfg(test)]
use crate::bitstream::tile_payload::TileCdfSelector;
use crate::bitstream::tile_payload::{DecodeBlockFrontier, DecodeTileWorkUnit, read_row};
use crate::error::Result;
use crate::filters::gdf::GdfBlockGrid;

use super::UnitWindow;

gen_structs! {
    #[derive(Clone, Debug, Default, Eq, PartialEq)]
    pub struct GdfState { active: bool, block_size: usize, gdf_size4_mask: usize, gdf_size4_shift: u32, window: UnitWindow, values: Vec<u8> }
}

impl GdfState {
    def_fns! {
        pub fn for_tile(&self, mi_rows: Range<usize>, mi_cols: Range<usize>, spare: Option<Self>) -> Result<Self> => {
            let mut values = spare.map(|s| s.values).unwrap_or_default();
            if !self.active { values.clear(); return Ok(Self { values, ..Self::default() }); }
            let window = self.window.tile(&mi_rows, &mi_cols, self.block_size / 4);
            Ok(Self { window, values: Self::grid_values(window, values)?, ..*self })
        };
        fn grid_values(window: UnitWindow, values: Vec<u8>) -> Result<Vec<u8>> => window.alloc_values(values, 2, gdf_state_error, gdf_allocation_error);
        pub fn new(mi_rows: usize, mi_cols: usize, sequence: &SequenceHeader, core: &FrameHeaderCore) -> Result<Self> =>
            Self::new_reusing(mi_rows, mi_cols, sequence, core, &mut Vec::new());
        pub(crate) fn new_reusing(mi_rows: usize, mi_cols: usize, sequence: &SequenceHeader, core: &FrameHeaderCore, spare: &mut Vec<u8>) -> Result<Self> => {
            if !core.gdf_params.as_ref().is_some_and(|g| g.gdf_frame_enable && g.gdf_per_block == Some(true)) { return Ok(Self::default()); }
            let (filter, partition, tile) = (sequence.filter.as_ref().ok_or_else(gdf_state_error)?, sequence.partition.as_ref().ok_or_else(gdf_state_error)?, core.tile_info.as_ref().ok_or_else(gdf_state_error)?);
            let sb_size = partition.frame_sb_size(core.frame_is_intra.ok_or_else(gdf_state_error)?);
            let geometry = GdfGeometry {
                sb_size, mi_cols: u32::try_from(mi_cols).map_err(|_| gdf_state_error())?, mi_rows: u32::try_from(mi_rows).map_err(|_| gdf_state_error())?,
                tile_cols: tile.tile_cols, tile_rows: tile.tile_rows, mi_col_starts: &tile.mi_col_starts, mi_row_starts: &tile.mi_row_starts,
            };
            let block_size = usize::try_from(gdf_block_size(filter.gdf_unit_matches_sb_size, geometry)).map_err(|_| gdf_state_error())?;
            let (sb_size4, unit_mi) = (splot_core::tile::num_4x4_blocks_wide(sb_size) as usize, block_size / 4);
            if !unit_mi.is_power_of_two() || !unit_mi.is_multiple_of(sb_size4) { return Err(gdf_state_error()); }
            let window = UnitWindow::frame(mi_rows.div_ceil(unit_mi), mi_cols.div_ceil(unit_mi));
            Ok(Self { active: true, block_size, gdf_size4_mask: unit_mi - 1, gdf_size4_shift: unit_mi.trailing_zeros(), window, values: Self::grid_values(window, core::mem::take(spare))? })
        };
        #[inline(always)]
        pub(crate) fn read_for_block(&mut self, work_unit: &mut DecodeTileWorkUnit, symbols: &mut SymbolDecoder<'_>, frontier: &DecodeBlockFrontier, tile_offset: ByteOffset) -> Result<()> =>
            match self.unit_for(frontier) { Some(unit) => self.read_unit(work_unit, symbols, unit, tile_offset), None => Ok(()) };
        #[inline(never)]
        fn read_unit(&mut self, work_unit: &mut DecodeTileWorkUnit, symbols: &mut SymbolDecoder<'_>, (unit_row, unit_col): (usize, usize), _tile_offset: ByteOffset) -> Result<()> => {
            let index = self.window.index(unit_row, unit_col).ok_or_else(gdf_state_error)?;
            let value = read_row(symbols, work_unit.cdf_mut().tile_cdfs_mut().tile_rows_mut().use_gdf()) as u8;
            if value > 1 { return Err(gdf_state_error()); }
            self.values[index] = value;
            Ok(())
        };
        #[inline(always)]
        pub fn unit_for(&self, frontier: &DecodeBlockFrontier) -> Option<(usize, usize)> =>
            (self.active && !frontier.is_chroma_part() && (frontier.r | frontier.c) & self.gdf_size4_mask == 0)
                .then_some((frontier.r >> self.gdf_size4_shift, frontier.c >> self.gdf_size4_shift));
        pub fn units(&self) -> impl Iterator<Item = (usize, usize)> => self.window.units();
        pub const fn block_size(&self) -> usize => self.block_size;
        pub(crate) const fn is_active(&self) -> bool => self.active;
        pub(crate) const fn window_dims(&self) -> (usize, usize) => { let (_, _, r, c) = self.window.bounds(); (r, c) };
        pub(crate) fn stream_unit_range(&self, parsed_mi_end: usize) -> usize => {
            if !self.active { return 0; }
            let (rs, _, rows, _) = self.window.bounds();
            parsed_mi_end.div_ceil(self.block_size / 4).saturating_sub(rs).min(rows)
        };
        pub(crate) fn stream_row(&self, local_row: usize) -> Option<(usize, usize, &[u8])> => {
            let (rs, cs, rows, cols) = self.window.bounds();
            (self.active && local_row < rows).then(|| Some((rs + local_row, cs, self.values.get(local_row * cols..(local_row + 1) * cols)?)))?
        };
        pub(crate) fn merge_tile(&mut self, tile: &Self, mi_rows: Range<usize>, mi_cols: Range<usize>) -> Result<()> => {
            if self.active != tile.active || self.block_size != tile.block_size || self.gdf_size4_mask != tile.gdf_size4_mask || self.gdf_size4_shift != tile.gdf_size4_shift || !self.window.is_frame() {
                return Err(gdf_state_error());
            }
            if !self.active { return Ok(()); }
            if tile.window != self.window.tile(&mi_rows, &mi_cols, self.block_size / 4) { return Err(gdf_state_error()); }
            self.window.merge(tile.window, &tile.values, &mut self.values).ok_or_else(gdf_state_error)
        };
        pub(crate) fn into_grid(self) -> Result<Option<GdfBlockGrid>> => {
            if !self.active { return Ok(None); }
            if !self.window.is_frame() { return Err(gdf_state_error()); }
            GdfBlockGrid::new(self.block_size, self.window.rows, self.window.cols, self.values).map(Some).ok_or_else(gdf_state_error)
        };
    }
}

def_fns! {
    fn gdf_state_error() -> crate::error::DecodeError => crate::error::DecodeHeaderStateError::InvalidGdfFilterState.into();
    fn gdf_allocation_error() -> crate::error::DecodeError =>
        splot_recon::ReconError::WorkspaceAllocationFailed { plane: splot_recon::PlaneId::Y, context: "GDF block grid" }.into();
}

#[cfg(test)]
#[path = "gdf_tests.rs"]
mod tests;
