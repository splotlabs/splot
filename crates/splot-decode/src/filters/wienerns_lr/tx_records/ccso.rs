// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_core::headers::frame::FrameHeaderCore;
use splot_core::headers::sequence::SequenceHeader;
use splot_core::span::ByteOffset;
use splot_core::symbol::SymbolDecoder;
use std::ops::Range;
use std::sync::Arc;

use crate::bitstream::tile_payload::{DecodeBlockFrontier, DecodeTileWorkUnit, TileCdfSelector};
use crate::error::Result;
use crate::filters::ccso::CcsoUnitGrid;

use super::{
    CCSO_PLANES, CCSO_SYMBOL_VALUES, MI_SIZE_LOG2, UnitWindow, selectable_state_error,
    symbol_read_error,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CcsoState {
    pub(crate) active: bool,
    pub(crate) shift: u32,
    pub(crate) plane_enabled: [bool; CCSO_PLANES],
    pub(crate) sb_reuse: [bool; CCSO_PLANES],
    pub(crate) blocks: [Vec<u8>; CCSO_PLANES],
    pub window: UnitWindow,
    /// Where a [`Self::load_reused_blocks`] error points.
    reuse_offset: ByteOffset,
}

impl CcsoState {
    pub fn try_for_tile(
        &self,
        mi_rows: Range<usize>,
        mi_cols: Range<usize>,
        spare: Option<Self>,
    ) -> Result<Self> {
        let mut spare_blocks = spare.map(|s| s.blocks).unwrap_or_default();
        if !self.active {
            spare_blocks.iter_mut().for_each(Vec::clear);
            return Ok(Self::inactive_with(spare_blocks));
        }
        let unit_mi = 1usize
            .checked_shl(self.shift)
            .ok_or_else(selectable_state_error)?;
        let window = self.window.tile(&mi_rows, &mi_cols, unit_mi);
        let len = window.len().ok_or_else(selectable_state_error)?;
        let mut out = [Vec::new(), Vec::new(), Vec::new()];
        for (i, plane) in [
            splot_recon::PlaneId::Y,
            splot_recon::PlaneId::U,
            splot_recon::PlaneId::V,
        ]
        .into_iter()
        .enumerate()
        {
            let mut b = core::mem::take(&mut spare_blocks[i]);
            b.clear();
            b.try_reserve_exact(len)
                .map_err(|_| ccso_allocation_error(plane))?;
            for row in 0..window.rows {
                let slice = self
                    .window
                    .tile_row(window, row)
                    .and_then(|r| self.blocks[i].get(r))
                    .ok_or_else(selectable_state_error)?;
                b.extend_from_slice(slice);
            }
            out[i] = b;
        }
        Ok(Self {
            active: self.active,
            shift: self.shift,
            plane_enabled: self.plane_enabled,
            sb_reuse: self.sb_reuse,
            blocks: out,
            window,
            reuse_offset: self.reuse_offset,
        })
    }

    pub fn new(
        mi_rows: usize,
        mi_cols: usize,
        sequence: &SequenceHeader,
        core: &FrameHeaderCore,
        tile_offset: ByteOffset,
        blocks: [Vec<u8>; CCSO_PLANES],
    ) -> Result<Self> {
        let ccso = core.ccso_params.as_ref();
        if !sequence.filter.as_ref().is_some_and(|f| f.enable_ccso)
            || !ccso.and_then(|c| c.ccso_frame_flag).unwrap_or(false)
        {
            return Ok(Self::inactive_with(blocks));
        }
        let shift = ccso_mi_width_log2(sequence, core)?;
        let plane_enabled = std::array::from_fn(|p| {
            ccso.and_then(|c| c.planes.get(p))
                .is_some_and(|x| x.ccso_planes)
        });
        let sb_reuse = std::array::from_fn(|p| {
            ccso.and_then(|c| c.planes.get(p))
                .is_some_and(|x| x.sb_reuse_ccso)
        });
        let mut state = Self::active(
            shift,
            plane_enabled,
            sb_reuse,
            ccso_grid(mi_rows, mi_cols, shift)?,
            blocks,
        )?;
        state.reuse_offset = tile_offset;
        Ok(state)
    }

    pub(crate) fn active(
        shift: u32,
        plane_enabled: [bool; CCSO_PLANES],
        sb_reuse: [bool; CCSO_PLANES],
        (grid_rows, grid_cols, cells): (usize, usize, usize),
        mut blocks: [Vec<u8>; CCSO_PLANES],
    ) -> Result<Self> {
        for (plane, values) in [
            splot_recon::PlaneId::Y,
            splot_recon::PlaneId::U,
            splot_recon::PlaneId::V,
        ]
        .into_iter()
        .zip(&mut blocks)
        {
            values.clear();
            values
                .try_reserve(cells)
                .map_err(|_| ccso_allocation_error(plane))?;
            values.resize(cells, 0);
        }
        Ok(Self {
            active: true,
            shift,
            plane_enabled,
            sb_reuse,
            blocks,
            window: UnitWindow::frame(grid_rows, grid_cols),
            reuse_offset: ByteOffset::new(0),
        })
    }

    #[cfg(test)]
    pub(crate) fn inactive() -> Self {
        Self::inactive_with(std::array::from_fn(|_| Vec::new()))
    }

    pub(crate) fn inactive_with(blocks: [Vec<u8>; CCSO_PLANES]) -> Self {
        Self {
            active: false,
            shift: 0,
            plane_enabled: [false; CCSO_PLANES],
            sb_reuse: [false; CCSO_PLANES],
            blocks,
            window: UnitWindow::default(),
            reuse_offset: ByteOffset::new(0),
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
        if frontier.is_chroma_part() {
            return Ok(());
        }
        let Some(unit) = self.unit_at(frontier.r, frontier.c) else {
            return Ok(());
        };
        self.read_unit(work_unit, symbols, unit, tile_offset)
    }

    #[inline(never)]
    fn read_unit(
        &mut self,
        work_unit: &mut DecodeTileWorkUnit,
        symbols: &mut SymbolDecoder<'_>,
        unit: (usize, usize),
        tile_offset: ByteOffset,
    ) -> Result<()> {
        if self.block_index(unit.0, unit.1).is_none() {
            return Err(selectable_state_error());
        }
        let tile_col_start = work_unit.mi_col_range().start as usize;
        for plane in 0..CCSO_PLANES {
            let Some(ctx) = self.blk_ctx(plane, unit, tile_col_start) else {
                continue;
            };
            let value = work_unit
                .cdf_mut()
                .tile_cdfs_mut()
                .read_block_symbol(TileCdfSelector::CcsoBlk { plane, ctx }, symbols)
                .map(usize::from)
                .map_err(|error| symbol_read_error(&error, tile_offset, "5.20.10.2"))?;
            if value >= CCSO_SYMBOL_VALUES {
                return Err(selectable_state_error());
            }
            self.set_block_value(plane, unit.0, unit.1, value as u8)?;
        }
        Ok(())
    }

    /// The `(unitRow, unitCol)` whose `ccso_blk` a block at `(r, c)` reads
    /// (§ 5.20.10.2), or `None` when it reads none.
    pub fn unit_at(&self, r: usize, c: usize) -> Option<(usize, usize)> {
        let unit_mask = (1usize << self.shift) - 1;
        (self.active && r & unit_mask == 0 && c & unit_mask == 0)
            .then_some((r >> self.shift, c >> self.shift))
    }

    /// The `ccso_blk` context of `plane` at `unit` in a tile starting at MI
    /// column `tile_col_start`, or `None` when the plane codes no flag.
    pub fn blk_ctx(
        &self,
        plane: usize,
        (unit_row, unit_col): (usize, usize),
        tile_col_start: usize,
    ) -> Option<usize> {
        if !*self.plane_enabled.get(plane)? || self.sb_reuse[plane] {
            return None;
        }
        let unit_width = 1usize << self.shift;
        let left_available = (unit_col << self.shift)
            .checked_sub(unit_width)
            .is_some_and(|left_col| left_col >= tile_col_start);
        Some(if left_available {
            2 * usize::from(self.block_value(plane, unit_row, unit_col - 1))
        } else {
            0
        })
    }

    pub(crate) fn block_value(&self, plane: usize, unit_row: usize, unit_col: usize) -> u8 {
        self.block_index(unit_row, unit_col)
            .and_then(|index| self.blocks.get(plane).and_then(|grid| grid.get(index)))
            .copied()
            .unwrap_or(0)
    }

    #[inline]
    pub fn set_block_value(
        &mut self,
        plane: usize,
        unit_row: usize,
        unit_col: usize,
        value: u8,
    ) -> Result<()> {
        let index = self
            .block_index(unit_row, unit_col)
            .ok_or_else(selectable_state_error)?;
        let cell = self
            .blocks
            .get_mut(plane)
            .and_then(|grid| grid.get_mut(index))
            .ok_or_else(selectable_state_error)?;
        *cell = value;
        Ok(())
    }

    fn block_index(&self, unit_row: usize, unit_col: usize) -> Option<usize> {
        self.window.index(unit_row, unit_col)
    }

    pub(crate) fn merge_tile(
        &mut self,
        tile: &Self,
        mi_rows: Range<usize>,
        mi_cols: Range<usize>,
    ) -> Result<()> {
        if self.active != tile.active
            || self.shift != tile.shift
            || self.plane_enabled != tile.plane_enabled
            || self.sb_reuse != tile.sb_reuse
            || !self.window.is_frame()
        {
            return Err(selectable_state_error());
        }
        if !self.active {
            return Ok(());
        }
        let unit_mi = 1usize
            .checked_shl(self.shift)
            .ok_or_else(selectable_state_error)?;
        if tile.window != self.window.tile(&mi_rows, &mi_cols, unit_mi) {
            return Err(selectable_state_error());
        }
        for (frame, tile_blocks) in self.blocks.iter_mut().zip(&tile.blocks) {
            self.window
                .merge(tile.window, tile_blocks, frame)
                .ok_or_else(selectable_state_error)?;
        }
        Ok(())
    }

    /// Copies the § 6.17.7.8 `sb_reuse_ccso` planes from `sources`, the
    /// saved grid of each plane's reference.
    pub(crate) fn load_reused_blocks(
        &mut self,
        sources: [Option<&CcsoUnitGrid>; CCSO_PLANES],
    ) -> Result<()> {
        for (plane, source) in sources.into_iter().enumerate() {
            if !self.sb_reuse[plane] {
                continue;
            }
            let grid = source.ok_or_else(|| ccso_reuse_error(self.reuse_offset))?;
            let blocks = grid
                .plane_blocks(plane)
                .ok_or_else(|| ccso_reuse_error(self.reuse_offset))?;
            if grid.shift() != self.shift
                || grid.grid_rows() != self.window.rows
                || grid.grid_cols() != self.window.cols
                || blocks.len() != self.blocks[plane].len()
            {
                return Err(ccso_reuse_error(self.reuse_offset));
            }
            self.blocks[plane].copy_from_slice(blocks);
        }
        Ok(())
    }

    pub(crate) fn finish_into(
        mut self,
        mut output: Arc<CcsoUnitGrid>,
    ) -> Result<(Arc<CcsoUnitGrid>, bool)> {
        if !self.window.is_frame() {
            return Err(selectable_state_error());
        }
        let grid = Arc::get_mut(&mut output).ok_or_else(selectable_state_error)?;
        grid.reset(
            self.active,
            self.shift,
            self.plane_enabled,
            core::mem::take(&mut self.blocks),
            self.window.rows,
            self.window.cols,
        )
        .map_err(|_| selectable_state_error())?;
        Ok((output, self.active))
    }
}

fn ccso_mi_width_log2_for_layout(
    matches_sb: bool,
    sb_log2: u32,
    tile_cols: u32,
    tile_rows: u32,
    mi_col_starts: &[u32],
    mi_row_starts: &[u32],
) -> u32 {
    if matches_sb {
        return sb_log2;
    }
    if tile_cols <= 1 && tile_rows <= 1 {
        return 8 - MI_SIZE_LOG2;
    }
    let alignment = mi_col_starts
        .iter()
        .take(tile_cols as usize)
        .chain(mi_row_starts.iter().take(tile_rows as usize))
        .fold(0u32, |acc, &s| acc | s);
    alignment.trailing_zeros().clamp(4, 6) + 2 - MI_SIZE_LOG2
}

pub fn ccso_mi_width_log2(sequence: &SequenceHeader, core: &FrameHeaderCore) -> Result<u32> {
    let frame_is_intra = core.frame_is_intra.ok_or_else(selectable_state_error)?;
    let sb_log2 = super::frame_sb_size4(sequence, frame_is_intra)?.trailing_zeros();
    let tile = core.tile_info.as_ref().ok_or_else(selectable_state_error)?;
    Ok(ccso_mi_width_log2_for_layout(
        sequence
            .filter
            .as_ref()
            .is_some_and(|f| f.ccso_unit_matches_sb_size),
        sb_log2,
        tile.tile_cols,
        tile.tile_rows,
        &tile.mi_col_starts,
        &tile.mi_row_starts,
    ))
}

fn ccso_grid(mi_rows: usize, mi_cols: usize, shift: u32) -> Result<(usize, usize, usize)> {
    let unit_mi = 1usize
        .checked_shl(shift)
        .ok_or_else(selectable_state_error)?;
    let (r, c) = (mi_rows.div_ceil(unit_mi), mi_cols.div_ceil(unit_mi));
    Ok((r, c, r.checked_mul(c).ok_or_else(selectable_state_error)?))
}

fn ccso_reuse_error(tile_offset: ByteOffset) -> crate::error::DecodeError {
    crate::pipeline::malformed_tile_payload(
        tile_offset,
        "6.17.7.8",
        "CCSO block-flag reuse references an incompatible saved grid",
    )
}

fn ccso_allocation_error(plane: splot_recon::PlaneId) -> crate::error::DecodeError {
    splot_recon::ReconError::WorkspaceAllocationFailed {
        plane,
        context: "CCSO block grid",
    }
    .into()
}

#[cfg(test)]
#[path = "ccso_tests.rs"]
mod tests;
