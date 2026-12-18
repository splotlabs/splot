// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Sentinel-padded neighbour mode-info grid.

use core::ops::Range;

use super::{
    CWP_EQUAL, INTRABC_REF_FRAME, MotionMode, MotionVector, SWITCHABLE_FILTERS, TIP_REF_FRAME,
    warp_sub_mv_at,
};
use crate::filters::wienerns_lr::intrabc_ref_mv_stack::{
    SpatialIntrabcProbes, SpatialScanGeometry, capture_spatial_intrabc_probes,
};
use crate::prediction::{TileGridConstructionError, tile_grid_dimensions};
use crate::tile::{SB_ROW_WINDOW_ABOVE_ROWS, SbRowWindow};

const TOP_SENTINEL: usize = SB_ROW_WINDOW_ABOVE_ROWS;
const BOTTOM_SENTINEL: usize = 17;
const LEFT_SENTINEL: usize = 4;
const RIGHT_SENTINEL: usize = 64;
const EDGE_TOP_SENTINEL: usize = 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct NeighbourFlags(u64);

impl NeighbourFlags {
    const IS_INTER: u8 = 1 << 0;
    const NEWMV_LIST0: u8 = 1 << 1;
    const NEWMV_LIST1: u8 = 1 << 2;
    const SKIP_MODE: u8 = 1 << 3;
    const SKIP: u8 = 1 << 4;
    const USE_AMVD: u8 = 1 << 5;
    const MASKED_COMPOUND: u8 = 1 << 6;
    const TIP_SIZE_16X16: u8 = 1 << 7;
    const NO_REF: u8 = i8::MIN as u8;

    const USE_MPP: u8 = 1 << 6;
    const MORPH_PRED: u8 = 1 << 7;

    const PRESENT: u8 = 1 << 0;
    const RESOLVED: u8 = 1 << 1;
    const GLOBAL_MV0: u8 = 1 << 2;
    const GLOBAL_MV1: u8 = 1 << 3;
    const MODEL_BITS_SHIFT: u32 = 4;

    const fn flag(enabled: bool, mask: u8) -> u8 {
        if enabled { mask } else { 0 }
    }

    #[inline]
    fn from_syntax(syntax: NeighbourFlagSyntax) -> Self {
        let byte3 = (syntax.interp_filter.min(SWITCHABLE_FILTERS) & 0x03)
            | ((syntax.motion_mode as u8 & 0x07) << 2)
            | Self::flag(syntax.precision.use_most_probable_precision, Self::USE_MPP)
            | Self::flag(syntax.morph_pred, Self::MORPH_PRED);
        Self(u64::from_le_bytes([
            Self::flag(syntax.is_inter, Self::IS_INTER)
                | Self::flag(syntax.newmv[0], Self::NEWMV_LIST0)
                | Self::flag(syntax.newmv[1], Self::NEWMV_LIST1)
                | Self::flag(syntax.skip_mode, Self::SKIP_MODE)
                | Self::flag(syntax.skip, Self::SKIP)
                | Self::flag(syntax.use_amvd, Self::USE_AMVD)
                | Self::flag(syntax.masked_compound, Self::MASKED_COMPOUND)
                | Self::flag(syntax.tip_size_16x16, Self::TIP_SIZE_16X16),
            syntax.ref_frame0 as u8,
            syntax
                .ref_frame1
                .map_or(Self::NO_REF, |ref_frame| ref_frame as u8),
            byte3,
            CWP_EQUAL as i8 as u8,
            0,
            syntax.precision.mv_precision,
            Self::PRESENT,
        ]))
    }

    const fn byte(self, index: u32) -> u8 {
        (self.0 >> (8 * index)) as u8
    }

    const fn bit(self, mask: u8) -> bool {
        self.byte(0) & mask != 0
    }

    #[inline]
    const fn with_byte5(self, byte5: u8) -> Self {
        Self((self.0 & !(0xffu64 << 40)) | ((byte5 as u64) << 40))
    }

    #[inline]
    const fn with_resolved(self, cwp_weight: i8, models_hi: u8, byte7: u8) -> Self {
        let clear = self.0 & !((0xffu64 << 32) | (0xffu64 << 40) | (0xffu64 << 56));
        Self(
            clear
                | (((cwp_weight as u8) as u64) << 32)
                | ((models_hi as u64) << 40)
                | ((byte7 as u64) << 56),
        )
    }

    #[inline]
    fn mark_resolved(&mut self) {
        self.0 |= u64::from(Self::RESOLVED) << 56;
    }

    pub(super) const fn is_inter(self) -> bool {
        self.bit(Self::IS_INTER)
    }

    pub(super) const fn newmv_for_list0(self) -> bool {
        self.bit(Self::NEWMV_LIST0)
    }

    pub(super) const fn newmv_for_list1(self) -> bool {
        self.bit(Self::NEWMV_LIST1)
    }

    pub(super) const fn skip_mode(self) -> bool {
        self.bit(Self::SKIP_MODE)
    }

    pub(super) const fn skip(self) -> bool {
        self.bit(Self::SKIP)
    }

    pub(super) const fn use_amvd(self) -> bool {
        self.bit(Self::USE_AMVD)
    }

    pub(super) const fn masked_compound(self) -> bool {
        self.bit(Self::MASKED_COMPOUND)
    }

    pub(super) const fn tip_size_16x16(self) -> bool {
        self.bit(Self::TIP_SIZE_16X16)
    }

    pub(super) const fn ref_frame0(self) -> i8 {
        self.byte(1) as i8
    }

    pub(super) const fn ref_frame1(self) -> Option<i8> {
        match self.byte(2) {
            Self::NO_REF => None,
            ref_frame => Some(ref_frame as i8),
        }
    }

    pub(super) const fn list_ref_frame(self, list: usize) -> i8 {
        self.byte(1 + list as u32) as i8
    }

    /// Both reference frames as one value, list 0 in the low byte.
    pub(super) const fn refs(self) -> u16 {
        (self.0 >> 8) as u16
    }

    /// [`Self::refs`] of a leaf that predicts from `ref_frame0` and `ref_frame1`.
    pub(super) const fn refs_of(ref_frame0: i8, ref_frame1: Option<i8>) -> u16 {
        let list1 = match ref_frame1 {
            Some(ref_frame) => ref_frame as u8,
            None => Self::NO_REF,
        };
        u16::from_le_bytes([ref_frame0 as u8, list1])
    }

    /// Whether every cell of the leaf moves by the stored vectors: no global motion and no warp model.
    pub(super) const fn moves_as_stored(self) -> bool {
        self.byte(7) & !(Self::PRESENT | Self::RESOLVED) == 0
    }

    pub(super) const fn interp_filter(self) -> u8 {
        self.byte(3) & 0x03
    }

    pub(super) const fn is_warp(self) -> bool {
        ((self.byte(3) >> 2) & 0x07) >= MotionMode::LocalWarp as u8
    }

    pub(super) const fn is_local_warp(self) -> bool {
        ((self.byte(3) >> 2) & 0x07) == MotionMode::LocalWarp as u8
    }

    pub(super) const fn use_most_probable_precision(self) -> bool {
        self.byte(3) & Self::USE_MPP != 0
    }

    pub(super) const fn morph_pred(self) -> bool {
        self.byte(3) & Self::MORPH_PRED != 0
    }

    pub(super) const fn cwp_weight(self) -> i16 {
        (self.byte(4) as i8) as i16
    }

    pub(super) const fn mv_precision(self) -> u8 {
        self.byte(6)
    }

    pub(super) const fn is_present(self) -> bool {
        self.byte(7) & Self::PRESENT != 0
    }

    pub(super) const fn is_resolved(self) -> bool {
        self.byte(7) & Self::RESOLVED != 0
    }

    pub(super) const fn global_mv_lists(self) -> u8 {
        (self.byte(7) >> 2) & 0b11
    }

    pub(super) const fn model_bits(self) -> u8 {
        self.byte(7) >> Self::MODEL_BITS_SHIFT
    }
}

pub(super) const ABSENT_NEIGHBOUR_FLAGS: NeighbourFlags = NeighbourFlags(u64::from_le_bytes([
    0,
    -1i8 as u8,
    NeighbourFlags::NO_REF,
    SWITCHABLE_FILTERS,
    CWP_EQUAL as i8 as u8,
    0,
    0,
    0,
]));

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct NeighbourMotion {
    pub(super) mv: MotionVector,
    pub(super) mv1: MotionVector,
    pub(super) sub_mv: MotionVector,
    pub(super) sub_mv1: MotionVector,
    model: NeighbourMotionModel,
    pub(super) cwp_weight: i16,
    pub(super) base_r: u32,
    pub(super) base_c: u32,
    pub(super) bw4: u8,
    pub(super) bh4: u8,
}

impl NeighbourMotion {
    pub(super) const fn warp_params(self) -> Option<[i32; 6]> {
        match self.model {
            NeighbourMotionModel::Warp(params) => Some(params),
            NeighbourMotionModel::None | NeighbourMotionModel::Global(_) => None,
        }
    }

    pub(super) const fn is_global_mv(self, list: usize) -> bool {
        matches!(self.model, NeighbourMotionModel::Global(lists) if list < 2 && lists & (1 << list) != 0)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum NeighbourMotionModel {
    None,
    Warp([i32; 6]),
    Global(u8),
}

/// One published leaf: its flags, and its motion once § 7.12 resolves it.
#[derive(Clone, Copy)]
#[repr(C, align(32))]
pub struct LeafRecord {
    pub(super) flags: NeighbourFlags,
    pub mv: MotionVector,
    pub mv1: MotionVector,
    pub base_r: u16,
    pub base_c: u16,
    /// Low 16 bits of the leaf's first warp-model index; high 8 bits live in `flags` byte 5.
    models: u16,
    bw4: u8,
    bh4: u8,
}

impl LeafRecord {
    /// Maximum 24-bit warp-model table index representable by a `LeafRecord`.
    pub const MAX_MODELS: usize = (1 << 24) - 1;
    /// List-0 § 7.12.2.2 sub-MV splat model.
    pub const SPLAT0: u8 = 1 << 0;
    /// List-1 § 7.12.2.2 sub-MV splat model.
    pub const SPLAT1: u8 = 1 << 1;
    const STORED_IS_SPLAT0: u8 = 1 << 2;
    /// Neighbour-facing model held in its own table entry.
    pub const STORED_OWN: u8 = 1 << 3;

    pub(super) const SENTINEL: Self = Self {
        flags: ABSENT_NEIGHBOUR_FLAGS,
        mv: MotionVector::ZERO,
        mv1: MotionVector::ZERO,
        base_r: u16::MAX,
        base_c: u16::MAX,
        models: 0,
        bw4: 0,
        bh4: 0,
    };

    /// Index of the leaf's first warp model in the grid's model table.
    #[inline]
    pub const fn models_index(&self) -> usize {
        ((self.flags.byte(5) as usize) << 16) | (self.models as usize)
    }

    /// Sets the 24-bit index of the leaf's first warp model in the grid's model table.
    #[inline]
    pub const fn set_models_index(&mut self, index: usize) {
        self.models = index as u16;
        self.flags = self.flags.with_byte5((index >> 16) as u8);
    }

    #[inline]
    pub const fn bw4(&self) -> u8 {
        self.bw4
    }

    #[inline]
    pub const fn bh4(&self) -> u8 {
        self.bh4
    }

    #[inline]
    pub const fn cwp_weight(&self) -> i16 {
        self.flags.cwp_weight()
    }

    #[inline]
    pub(super) const fn is_resolved(&self) -> bool {
        self.flags.is_resolved()
    }

    #[inline]
    pub const fn model_bits(&self) -> u8 {
        self.flags.model_bits()
    }

    #[inline]
    pub const fn global_mv_lists(&self) -> u8 {
        self.flags.global_mv_lists()
    }

    #[inline]
    pub const fn inter_refs(&self) -> Option<(i8, Option<i8>)> {
        if self.flags.is_inter() {
            Some((self.flags.ref_frame0(), self.flags.ref_frame1()))
        } else {
            None
        }
    }
}

const _: () = {
    assert!(size_of::<LeafRecord>() == 32);
    assert!(align_of::<LeafRecord>() == 32);
    assert!(size_of::<NeighbourMotion>() == 72);
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct NeighbourCell {
    pub(super) flags: NeighbourFlags,
    pub(super) motion: NeighbourMotion,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BlockPrecisionRecord {
    pub use_most_probable_precision: bool,
    pub mv_precision: u8,
}

impl BlockPrecisionRecord {
    pub const fn most_probable(mv_precision: u8) -> Self {
        Self {
            use_most_probable_precision: true,
            mv_precision,
        }
    }

    pub const fn explicit(mv_precision: u8) -> Self {
        Self {
            use_most_probable_precision: false,
            mv_precision,
        }
    }
}

impl Default for BlockPrecisionRecord {
    fn default() -> Self {
        Self::most_probable(super::super::read_mv::MV_PRECISION_EIGHTH_PEL)
    }
}

/// Flag-plane inputs for one leaf, all of them syntax the entropy pass reads.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NeighbourFlagSyntax {
    pub is_inter: bool,
    pub ref_frame0: i8,
    pub ref_frame1: Option<i8>,
    pub newmv: [bool; 2],
    pub skip: bool,
    pub skip_mode: bool,
    pub use_amvd: bool,
    pub masked_compound: bool,
    pub tip_size_16x16: bool,
    pub morph_pred: bool,
    pub interp_filter: u8,
    pub motion_mode: MotionMode,
    pub precision: BlockPrecisionRecord,
}

/// AV2 § 5.20.7.14 compound motion mode implied by the local-warp syntax.
pub const fn compound_motion_mode(local_warp: bool) -> MotionMode {
    if local_warp {
        MotionMode::LocalWarp
    } else {
        MotionMode::Simple
    }
}

/// § 5.20.7 flag record of a leaf that carries no motion of its own — intra and intra block copy.
pub const NON_INTER_FLAG_SYNTAX: NeighbourFlagSyntax = NeighbourFlagSyntax {
    is_inter: false,
    ref_frame0: -1,
    ref_frame1: None,
    newmv: [false, false],
    skip: false,
    skip_mode: false,
    use_amvd: false,
    masked_compound: false,
    tip_size_16x16: false,
    morph_pred: false,
    interp_filter: SWITCHABLE_FILTERS,
    motion_mode: MotionMode::Simple,
    precision: BlockPrecisionRecord {
        use_most_probable_precision: false,
        mv_precision: 0,
    },
};

pub(crate) const NO_LEAF: u32 = 0;

/// Motion-plane inputs for one leaf, all of them AV2 § 7.12 resolution output.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NeighbourMotionValues {
    pub mv: [MotionVector; 2],
    pub cwp_weight: i16,
    /// Model the neighbour-facing derivations read (AVM `wm_params[0]`).
    pub stored_warp: Option<[i32; 6]>,
    /// Per-list GLOBALMV facts; the model is frame state, not leaf state.
    pub global_mv: [bool; 2],
    /// Per-list models driving the § 7.12.2.2 sub-MV splat.
    pub splat_warp: [Option<[i32; 6]>; 2],
}

/// § 7.12 motion record of a leaf that carries no motion of its own, which the resolve pass publishes in the leaf's turn.
pub const ZERO_NEIGHBOUR_MOTION_VALUES: NeighbourMotionValues = NeighbourMotionValues {
    mv: [MotionVector::ZERO; 2],
    cwp_weight: CWP_EQUAL,
    stored_warp: None,
    global_mv: [false, false],
    splat_warp: [None, None],
};

/// Backing storage of the sentinel-padded grid plane and its leaf table, recycled as one unit.
#[derive(Default)]
pub struct GridPlanes {
    /// Leaf index covering each padded cell; `0` indexes `leaves[0] == LeafRecord::SENTINEL`.
    pub cells: Vec<u32>,
    /// Published leaves; slot `0` is always `LeafRecord::SENTINEL`.
    pub leaves: Vec<LeafRecord>,
    /// Warp models of the resolved leaves that have any.
    pub models: Vec<[i32; 6]>,
}

fn reset_grid_planes(
    planes: &mut GridPlanes,
    cells: usize,
    table_reserve: usize,
) -> Result<(), std::collections::TryReserveError> {
    planes.leaves.clear();
    planes.models.clear();
    if cells == 0 {
        planes.cells.clear();
        return Ok(());
    }
    take_spare_plane(&mut planes.cells, cells);
    take_spare_plane(&mut planes.leaves, table_reserve + 1);
    take_spare_plane(&mut planes.models, 0);
    if planes.leaves.capacity() == 0 {
        planes.leaves.try_reserve(table_reserve.max(1) + 1)?;
    }
    planes.leaves.push(LeafRecord::SENTINEL);
    if planes.cells.len() == cells {
        planes.cells.fill(0);
    } else {
        planes.cells.clear();
        planes.cells.try_reserve_exact(cells)?;
        planes.cells.resize(cells, 0);
    }
    Ok(())
}

fn take_spare_plane<T: Send + 'static>(plane: &mut Vec<T>, cells: usize) {
    if plane.capacity() == 0 {
        *plane = crate::support::reusable_scratch::take_pooled_vec(cells);
    }
}

impl Drop for NeighbourMvGrid {
    fn drop(&mut self) {
        use crate::support::reusable_scratch::recycle_pooled_vec;
        recycle_pooled_vec(core::mem::take(&mut self.planes.cells));
        recycle_pooled_vec(core::mem::take(&mut self.planes.leaves));
        recycle_pooled_vec(core::mem::take(&mut self.planes.models));
    }
}

#[derive(Default)]
pub struct NeighbourMvGrid {
    pub(super) origin_row: usize,
    pub(super) origin_col: usize,
    pub(super) mi_rows: usize,
    pub(super) mi_cols: usize,
    stride: usize,
    total_rows: usize,
    row_bias: usize,
    window: SbRowWindow,
    sb_row_end: usize,
    pub(super) planes: GridPlanes,
    edges_only: bool,
    sb_start_leaves: usize,
    sb_start_models: usize,
    above: Vec<NeighbourFlags>,
    sb_above: Vec<NeighbourFlags>,
    left: Vec<NeighbourFlags>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum NeighbourGridMode {
    Motion,
    Edges,
}

impl NeighbourMvGrid {
    #[cfg(test)]
    pub(crate) fn new_for_tile(
        mi_rows: core::ops::Range<usize>,
        mi_cols: core::ops::Range<usize>,
    ) -> Result<Self, TileGridConstructionError> {
        let mut grid = Self::default();
        grid.reset_for_tile(
            mi_rows,
            mi_cols,
            SbRowWindow::WHOLE_TILE_SB_H4,
            NeighbourGridMode::Motion,
        )?;
        Ok(grid)
    }

    /// Lays this grid out for another tile, keeping the plane storage.
    pub fn reset_for_tile(
        &mut self,
        mi_rows: core::ops::Range<usize>,
        mi_cols: core::ops::Range<usize>,
        sb_h4: usize,
        mode: NeighbourGridMode,
    ) -> Result<(), TileGridConstructionError> {
        let (rows, cols, _tile_cells) = tile_grid_dimensions(&mi_rows, &mi_cols)?;
        self.origin_row = mi_rows.start;
        self.origin_col = mi_cols.start;
        self.mi_rows = rows;
        self.mi_cols = cols;
        self.window = SbRowWindow::new(rows, sb_h4);
        self.row_bias = TOP_SENTINEL;
        self.sb_row_end = 0;
        self.sb_start_leaves = 1;
        self.sb_start_models = 0;
        self.edges_only = mode == NeighbourGridMode::Edges;
        if self.edges_only {
            self.stride = 0;
            self.total_rows = 0;
            reset_grid_planes(&mut self.planes, 0, 0)
                .map_err(|_| TileGridConstructionError::Allocation)?;
            let above_len = cols
                .checked_add(LEFT_SENTINEL + RIGHT_SENTINEL)
                .ok_or(TileGridConstructionError::Allocation)?;
            let left_len = rows
                .checked_add(EDGE_TOP_SENTINEL + RIGHT_SENTINEL)
                .ok_or(TileGridConstructionError::Allocation)?;
            for (line, len) in [
                (&mut self.above, above_len),
                (&mut self.sb_above, above_len),
                (&mut self.left, left_len),
            ] {
                if line.len() == len {
                    line.fill(ABSENT_NEIGHBOUR_FLAGS);
                } else {
                    line.clear();
                    line.try_reserve_exact(len)
                        .map_err(|_| TileGridConstructionError::Allocation)?;
                    line.resize(len, ABSENT_NEIGHBOUR_FLAGS);
                }
            }
            return Ok(());
        }
        self.above.clear();
        self.stride = cols
            .checked_add(LEFT_SENTINEL + RIGHT_SENTINEL)
            .ok_or(TileGridConstructionError::Allocation)?;
        let active_plus_top = if self.window.is_windowed() {
            self.window.plane_rows()
        } else {
            rows.checked_add(TOP_SENTINEL)
                .ok_or(TileGridConstructionError::Allocation)?
        };
        self.total_rows = active_plus_top
            .checked_add(BOTTOM_SENTINEL)
            .ok_or(TileGridConstructionError::Allocation)?;
        let cells = self
            .total_rows
            .checked_mul(self.stride)
            .ok_or(TileGridConstructionError::Allocation)?;
        let table_reserve = active_plus_top
            .checked_mul(cols)
            .ok_or(TileGridConstructionError::Allocation)?
            / 2;
        reset_grid_planes(&mut self.planes, cells, table_reserve)
            .map_err(|_| TileGridConstructionError::Allocation)?;
        Ok(())
    }

    #[expect(clippy::inline_always)]
    #[inline(always)]
    pub(super) fn immediate_flags(
        &self,
        r: usize,
        c: usize,
        bw4: usize,
        bh4: usize,
    ) -> [NeighbourFlags; 4] {
        if self.edges_only {
            return self.immediate_edge_flags(r, c, bw4, bh4);
        }
        let pr_top = r
            .wrapping_sub(1)
            .wrapping_sub(self.origin_row)
            .wrapping_add(self.row_bias);
        let pr_bot = r
            .wrapping_add(bh4 - 1)
            .wrapping_sub(self.origin_row)
            .wrapping_add(self.row_bias);
        let pc_left = c
            .wrapping_sub(1)
            .wrapping_sub(self.origin_col)
            .wrapping_add(LEFT_SENTINEL);
        let pc_right = c
            .wrapping_add(bw4 - 1)
            .wrapping_sub(self.origin_col)
            .wrapping_add(LEFT_SENTINEL);
        if pr_top < self.total_rows
            && pr_bot < self.total_rows
            && pc_left < self.stride
            && pc_right < self.stride
        {
            let pr_cur = pr_top + 1;
            let pc_cur = pc_left + 1;
            let stride = self.stride;
            let cells = self.planes.cells.as_slice();
            let leaves = self.planes.leaves.as_slice();
            let at = |pr: usize, pc: usize| {
                leaves
                    .get(cells[pr * stride + pc] as usize)
                    .map_or(ABSENT_NEIGHBOUR_FLAGS, |leaf| leaf.flags)
            };
            return [
                at(pr_bot, pc_left),
                at(pr_top, pc_right),
                at(pr_cur, pc_left),
                at(pr_top, pc_cur),
            ];
        }
        self.immediate_plane_flags_cold(r, c, bw4, bh4)
    }

    #[inline]
    fn immediate_edge_flags(
        &self,
        r: usize,
        c: usize,
        bw4: usize,
        bh4: usize,
    ) -> [NeighbourFlags; 4] {
        let row = r.wrapping_sub(self.origin_row);
        let col = c.wrapping_sub(self.origin_col);
        let left_ok = col != 0 && col <= self.mi_cols;
        let above_ok = row != 0 && row <= self.mi_rows;
        let left_at = |ri: usize| {
            if left_ok {
                self.left
                    .get(EDGE_TOP_SENTINEL.wrapping_add(ri))
                    .copied()
                    .unwrap_or(ABSENT_NEIGHBOUR_FLAGS)
            } else {
                ABSENT_NEIGHBOUR_FLAGS
            }
        };
        let above_at = |ci: usize| {
            if above_ok {
                self.above
                    .get(LEFT_SENTINEL.wrapping_add(ci))
                    .copied()
                    .unwrap_or(ABSENT_NEIGHBOUR_FLAGS)
            } else {
                ABSENT_NEIGHBOUR_FLAGS
            }
        };
        [
            left_at(row.wrapping_add(bh4 - 1)),
            above_at(col.wrapping_add(bw4 - 1)),
            left_at(row),
            above_at(col),
        ]
    }

    #[cold]
    #[inline(never)]
    fn immediate_plane_flags_cold(
        &self,
        r: usize,
        c: usize,
        bw4: usize,
        bh4: usize,
    ) -> [NeighbourFlags; 4] {
        let (up, left) = (r.wrapping_sub(1), c.wrapping_sub(1));
        self.flags_at_each([(r + bh4 - 1, left), (up, c + bw4 - 1), (r, left), (up, c)])
    }

    pub(super) fn sb_border_flags(
        &self,
        c: usize,
        up: usize,
        cols: [usize; 2],
    ) -> [NeighbourFlags; 2] {
        if !self.edges_only {
            return self.flags_at_each(cols.map(|col| (up, col)));
        }
        let inside = up.wrapping_sub(self.origin_row) < self.mi_rows;
        cols.map(|col| {
            if !inside {
                return ABSENT_NEIGHBOUR_FLAGS;
            }
            let line = if col < c { &self.sb_above } else { &self.above };
            let idx = col
                .wrapping_sub(self.origin_col)
                .wrapping_add(LEFT_SENTINEL);
            line.get(idx).copied().unwrap_or(ABSENT_NEIGHBOUR_FLAGS)
        })
    }

    /// Publishes the flag plane for one leaf.
    #[inline]
    pub fn record_flags(
        &mut self,
        r: usize,
        c: usize,
        n4w: usize,
        n4h: usize,
        syntax: NeighbourFlagSyntax,
    ) -> u32 {
        self.publish_flags(r, c, n4w, n4h, NeighbourFlags::from_syntax(syntax))
    }

    fn publish_flags(
        &mut self,
        r: usize,
        c: usize,
        n4w: usize,
        n4h: usize,
        flags: NeighbourFlags,
    ) -> u32 {
        let Some((rows, cols)) = self.footprint(r, c, n4w, n4h) else {
            return NO_LEAF;
        };
        self.enter_sb_row(rows.start);
        let (row, col) = (rows.start - self.origin_row, cols.start - self.origin_col);
        let (row_end, col_end) = (rows.end - self.origin_row, cols.end - self.origin_col);
        if self.edges_only {
            if (rows.start, cols.start) == (r, c) {
                if let Some(run) = self
                    .above
                    .get_mut(LEFT_SENTINEL + col..LEFT_SENTINEL + col_end)
                {
                    crate::support::fill_mi_run(run, flags);
                }
                if let Some(run) = self
                    .left
                    .get_mut(EDGE_TOP_SENTINEL + row..EDGE_TOP_SENTINEL + row_end)
                {
                    crate::support::fill_mi_run(run, flags);
                }
            }
            return NO_LEAF;
        }
        let Ok(slot) = u32::try_from(self.planes.leaves.len()) else {
            return NO_LEAF;
        };
        self.planes.leaves.push(LeafRecord {
            flags,
            mv: MotionVector::ZERO,
            mv1: MotionVector::ZERO,
            base_r: r as u16,
            base_c: c as u16,
            models: 0,
            bw4: n4w as u8,
            bh4: n4h as u8,
        });
        let width = cols.len();
        let stride = self.stride;
        let first_pr = row.wrapping_add(self.row_bias);
        let last_pr = (row_end - 1).wrapping_add(self.row_bias);
        if first_pr < self.total_rows && last_pr < self.total_rows {
            let first = first_pr * stride + LEFT_SENTINEL + col;
            let end = last_pr * stride + LEFT_SENTINEL + col + width;
            if let Some(region) = self.planes.cells.get_mut(first..end) {
                for run in region.chunks_mut(stride) {
                    if let Some(run) = run.get_mut(..width) {
                        crate::support::fill_mi_run(run, slot);
                    }
                }
                return slot;
            }
        }
        for rr in rows {
            if let Some(span) = self.row_span(rr, &cols)
                && let Some(cells) = self.planes.cells.get_mut(span)
            {
                crate::support::fill_mi_run(cells, slot);
            }
        }
        slot
    }

    /// Resolves the motion of one leaf whose flags this grid already holds, once § 7.12 resolution has produced its motion vectors and warp models.
    #[inline]
    pub fn record_motion(
        &mut self,
        r: usize,
        c: usize,
        n4w: usize,
        n4h: usize,
        values: NeighbourMotionValues,
    ) {
        let Some((rows, cols)) = self.footprint(r, c, n4w, n4h) else {
            return;
        };
        let slot = self.cell_slot(rows.start, cols.start);
        if slot != NO_LEAF {
            self.record_leaf_motion(slot, r, c, n4w, n4h, values);
        }
    }

    pub(crate) fn resolve_new_intra_leaves(&mut self) {
        for leaf in self.planes.leaves.iter_mut().skip(1).rev() {
            if leaf.is_resolved() {
                break;
            }
            leaf.flags.mark_resolved();
        }
    }

    #[inline]
    pub(crate) fn record_zero_motion(&mut self, r: usize, c: usize, n4w: usize, n4h: usize) {
        let slot = self.cell_slot(r, c);
        if slot != NO_LEAF
            && let Some(record) = self.planes.leaves.get_mut(slot as usize)
            && (record.base_r, record.base_c, record.bw4, record.bh4)
                == (r as u16, c as u16, n4w as u8, n4h as u8)
        {
            record.flags.mark_resolved();
        }
    }

    #[inline]
    pub(crate) fn record_leaf_motion(
        &mut self,
        leaf: u32,
        r: usize,
        c: usize,
        n4w: usize,
        n4h: usize,
        values: NeighbourMotionValues,
    ) {
        if leaf == NO_LEAF {
            return;
        }
        let Some(record) = self.planes.leaves.get(leaf as usize) else {
            return;
        };
        if (record.base_r, record.base_c, record.bw4, record.bh4)
            != (r as u16, c as u16, n4w as u8, n4h as u8)
        {
            return;
        }
        let [splat0, splat1] = &values.splat_warp;
        let has_models = splat0.is_some() || splat1.is_some() || values.stored_warp.is_some();
        let mut model_bits = 0u8;
        let models = if has_models {
            let base = self.planes.models.len();
            let needed = usize::from(splat0.is_some())
                + usize::from(splat1.is_some())
                + usize::from(values.stored_warp.is_some() && values.stored_warp != *splat0);
            if base
                .checked_add(needed)
                .is_none_or(|end| end > LeafRecord::MAX_MODELS + 1)
            {
                return;
            }
            for (bit, model) in [(LeafRecord::SPLAT0, splat0), (LeafRecord::SPLAT1, splat1)] {
                if let Some(params) = model {
                    self.planes.models.push(*params);
                    model_bits |= bit;
                }
            }
            match &values.stored_warp {
                Some(params) if splat0.as_ref() == Some(params) => {
                    model_bits |= LeafRecord::STORED_IS_SPLAT0;
                }
                Some(params) => {
                    self.planes.models.push(*params);
                    model_bits |= LeafRecord::STORED_OWN;
                }
                None => {}
            }
            base
        } else {
            0
        };
        let Some(record) = self.planes.leaves.get_mut(leaf as usize) else {
            return;
        };
        let byte7 = NeighbourFlags::PRESENT
            | NeighbourFlags::RESOLVED
            | (u8::from(values.global_mv[0]) * NeighbourFlags::GLOBAL_MV0)
            | (u8::from(values.global_mv[1]) * NeighbourFlags::GLOBAL_MV1)
            | (model_bits << NeighbourFlags::MODEL_BITS_SHIFT);
        record.flags =
            record
                .flags
                .with_resolved(values.cwp_weight as i8, (models >> 16) as u8, byte7);
        record.mv = values.mv[0];
        record.mv1 = values.mv[1];
        record.models = models as u16;
    }

    #[cfg(test)]
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn record_block(
        &mut self,
        r: usize,
        c: usize,
        n4w: usize,
        n4h: usize,
        is_inter: bool,
        ref_frame0: i8,
        ref_frame1: Option<i8>,
        newmv: bool,
        mv: MotionVector,
        skip: bool,
        interp_filter: u8,
        use_amvd: bool,
        precision: BlockPrecisionRecord,
    ) {
        self.record_block_with_warp(
            r,
            c,
            n4w,
            n4h,
            is_inter,
            ref_frame0,
            ref_frame1,
            newmv,
            mv,
            skip,
            interp_filter,
            use_amvd,
            MotionMode::Simple,
            None,
            false,
            precision,
        );
    }

    #[cfg(test)]
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn record_warp_block(
        &mut self,
        r: usize,
        c: usize,
        n4w: usize,
        n4h: usize,
        ref_frame0: i8,
        newmv: bool,
        mv: MotionVector,
        skip: bool,
        interp_filter: u8,
        use_amvd: bool,
        motion_mode: MotionMode,
        warp_params: [i32; 6],
        precision: BlockPrecisionRecord,
    ) {
        self.record_block_with_warp(
            r,
            c,
            n4w,
            n4h,
            true,
            ref_frame0,
            None,
            newmv,
            mv,
            skip,
            interp_filter,
            use_amvd,
            motion_mode,
            Some(warp_params),
            false,
            precision,
        );
    }

    #[cfg(test)]
    #[expect(clippy::too_many_arguments)]
    fn record_block_with_warp(
        &mut self,
        r: usize,
        c: usize,
        n4w: usize,
        n4h: usize,
        is_inter: bool,
        ref_frame0: i8,
        ref_frame1: Option<i8>,
        newmv: bool,
        mv: MotionVector,
        skip: bool,
        interp_filter: u8,
        use_amvd: bool,
        motion_mode: MotionMode,
        warp_params: Option<[i32; 6]>,
        tip_size_16x16: bool,
        precision: BlockPrecisionRecord,
    ) {
        self.record_flags(
            r,
            c,
            n4w,
            n4h,
            NeighbourFlagSyntax {
                is_inter,
                ref_frame0,
                ref_frame1,
                newmv: [newmv, false],
                skip,
                skip_mode: false,
                use_amvd,
                masked_compound: false,
                tip_size_16x16,
                morph_pred: false,
                interp_filter,
                motion_mode,
                precision,
            },
        );
        let warp = warp_params.filter(|_| motion_mode >= MotionMode::LocalWarp);
        self.record_motion(
            r,
            c,
            n4w,
            n4h,
            NeighbourMotionValues {
                mv: [mv, MotionVector::ZERO],
                cwp_weight: CWP_EQUAL,
                stored_warp: warp,
                global_mv: [warp_params.is_some() && warp.is_none(), false],
                splat_warp: [warp, None],
            },
        );
    }

    #[cfg(test)]
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn record_tip_block(
        &mut self,
        r: usize,
        c: usize,
        n4w: usize,
        n4h: usize,
        newmv: bool,
        mv: MotionVector,
        skip: bool,
        interp_filter: u8,
        use_amvd: bool,
        tip_size_16x16: bool,
        precision: BlockPrecisionRecord,
    ) {
        self.record_block_with_warp(
            r,
            c,
            n4w,
            n4h,
            true,
            TIP_REF_FRAME,
            None,
            newmv,
            mv,
            skip,
            interp_filter,
            use_amvd,
            MotionMode::Simple,
            None,
            tip_size_16x16,
            precision,
        );
    }

    #[cfg(test)]
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn record_compound_block(
        &mut self,
        r: usize,
        c: usize,
        n4w: usize,
        n4h: usize,
        ref_frame0: i8,
        ref_frame1: i8,
        list0_is_newmv: bool,
        list1_is_newmv: bool,
        mv0: MotionVector,
        mv1: MotionVector,
        skip: bool,
        interp_filter: u8,
        use_amvd: bool,
        masked_compound: bool,
        cwp_weight: i16,
        skip_mode: bool,
        precision: BlockPrecisionRecord,
        warp_params: [Option<[i32; 6]>; 2],
    ) {
        self.record_flags(
            r,
            c,
            n4w,
            n4h,
            NeighbourFlagSyntax {
                is_inter: true,
                ref_frame0,
                ref_frame1: Some(ref_frame1),
                newmv: [list0_is_newmv, list1_is_newmv],
                skip,
                skip_mode,
                use_amvd,
                masked_compound,
                tip_size_16x16: false,
                morph_pred: false,
                interp_filter,
                motion_mode: compound_motion_mode(
                    warp_params[0].is_some() || warp_params[1].is_some(),
                ),
                precision,
            },
        );
        self.record_motion(
            r,
            c,
            n4w,
            n4h,
            NeighbourMotionValues {
                mv: [mv0, mv1],
                cwp_weight,
                stored_warp: warp_params[0],
                global_mv: [false, false],
                splat_warp: warp_params,
            },
        );
    }

    /// Raw planes storage for external tile-grid snapshots.
    #[inline]
    pub const fn planes(&self) -> &GridPlanes {
        &self.planes
    }

    /// Mutable raw planes storage for external tile-grid snapshots.
    #[inline]
    pub const fn planes_mut(&mut self) -> &mut GridPlanes {
        &mut self.planes
    }

    /// Tile origin column and column count.
    #[inline]
    pub const fn col_bounds(&self) -> (usize, usize) {
        (self.origin_col, self.mi_cols)
    }

    /// Clamped footprint `(rows, cols)` of `(r, c, n4w, n4h)` inside this tile.
    pub fn raw_footprint(
        &self,
        r: usize,
        c: usize,
        n4w: usize,
        n4h: usize,
    ) -> Option<(Range<usize>, Range<usize>)> {
        self.footprint(r, c, n4w, n4h)
    }

    /// Cell slice range for `row` and `cols` in `planes().cells`.
    pub fn raw_row_span(&self, row: usize, cols: &Range<usize>) -> Option<Range<usize>> {
        self.row_span(row, cols)
    }

    /// The per-list splat warp models of `leaf`.
    pub fn splat_models(&self, leaf: &LeafRecord) -> [Option<[i32; 6]>; 2] {
        let models = self
            .planes
            .models
            .get(leaf.models_index()..)
            .unwrap_or_default();
        let bits = leaf.model_bits();
        let splat0 = bits & LeafRecord::SPLAT0 != 0;
        let splat1 = bits & LeafRecord::SPLAT1 != 0;
        [
            models.first().copied().filter(|_| splat0),
            models.get(usize::from(splat0)).copied().filter(|_| splat1),
        ]
    }

    /// Moves the window down to the superblock row holding tile row `row`.
    #[inline]
    pub fn enter_sb_row(&mut self, row: usize) {
        if row >= self.sb_row_end {
            self.slide_to_sb_row(row);
        }
    }

    #[inline(never)]
    fn slide_to_sb_row(&mut self, row: usize) {
        let tile_row = row.saturating_sub(self.origin_row);
        let slide = self.window.enter(tile_row);
        let sb_h4 = self.window.sb_h4();
        let sb_top = tile_row - tile_row % sb_h4;
        self.sb_row_end = sb_top.saturating_add(sb_h4).saturating_add(self.origin_row);
        self.row_bias = if self.window.is_windowed() {
            TOP_SENTINEL.wrapping_sub(sb_top)
        } else {
            TOP_SENTINEL
        };
        if let Some(slide) = slide
            && !self.edges_only
        {
            slide.apply(&mut self.planes.cells, self.stride, 0);
            let keep_rows = slide.keep_rows();
            if keep_rows == 0 {
                self.planes.leaves.truncate(1);
                self.planes.models.clear();
                self.sb_start_leaves = 1;
                self.sb_start_models = 0;
            } else {
                if self.sb_start_leaves > 1
                    && (self.planes.leaves.len() >= self.planes.cells.len() / 3
                        || self.planes.models.len() >= 32_768)
                {
                    self.drop_stale_sb_rows(keep_rows);
                }
                self.sb_start_leaves = self.planes.leaves.len();
                self.sb_start_models = self.planes.models.len();
            }
        }
        if self.edges_only {
            self.sb_above.clone_from(&self.above);
        }
    }

    #[cold]
    #[inline(never)]
    fn drop_stale_sb_rows(&mut self, keep_rows: usize) {
        let drop_leaves = self.sb_start_leaves.saturating_sub(1);
        let Ok(leaf_shift) = u32::try_from(drop_leaves) else {
            return;
        };
        let remaining_leaves = self.planes.leaves.len().saturating_sub(drop_leaves);
        self.planes.leaves.copy_within(self.sb_start_leaves.., 1);
        self.planes.leaves.truncate(remaining_leaves);

        let drop_models = self.sb_start_models;
        if drop_models > 0 && drop_models <= LeafRecord::MAX_MODELS {
            let remaining_models = self.planes.models.len().saturating_sub(drop_models);
            self.planes.models.copy_within(drop_models.., 0);
            self.planes.models.truncate(remaining_models);
            for leaf in &mut self.planes.leaves[1..] {
                leaf.set_models_index(leaf.models_index().saturating_sub(drop_models));
            }
        }

        if let Some(kept) = self
            .planes
            .cells
            .get_mut(..keep_rows.saturating_mul(self.stride))
        {
            let start = self.sb_start_leaves as u32;
            for cell in kept {
                if *cell >= start {
                    *cell -= leaf_shift;
                } else {
                    *cell = 0;
                }
            }
        }
    }

    fn plane_row(&self, row: usize) -> Option<usize> {
        let tile_row = row.checked_sub(self.origin_row)?;
        let pr = self.window.plane_row(tile_row)?;
        Some(if self.window.is_windowed() {
            pr
        } else {
            pr + TOP_SENTINEL
        })
    }

    pub(crate) fn window_violated(&self) -> bool {
        self.window.violated()
    }

    fn footprint(
        &self,
        r: usize,
        c: usize,
        n4w: usize,
        n4h: usize,
    ) -> Option<(Range<usize>, Range<usize>)> {
        let row_end = self.origin_row.saturating_add(self.mi_rows);
        let col_end = self.origin_col.saturating_add(self.mi_cols);
        let rows = r.max(self.origin_row)..r.saturating_add(n4h).min(row_end);
        let cols = c.max(self.origin_col)..c.saturating_add(n4w).min(col_end);
        (!rows.is_empty() && !cols.is_empty()).then_some((rows, cols))
    }

    fn row_span(&self, rr: usize, cols: &Range<usize>) -> Option<Range<usize>> {
        let pr = self.plane_row(rr)?;
        let row_base = pr.checked_mul(self.stride)?;
        let start = row_base
            .checked_add(LEFT_SENTINEL)?
            .checked_add(cols.start.checked_sub(self.origin_col)?)?;
        let end = row_base
            .checked_add(LEFT_SENTINEL)?
            .checked_add(cols.end.checked_sub(self.origin_col)?)?;
        Some(start..end)
    }

    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn cell_slot(&self, r: usize, c: usize) -> u32 {
        let pr = r.wrapping_sub(self.origin_row).wrapping_add(self.row_bias);
        let pc = c.wrapping_sub(self.origin_col).wrapping_add(LEFT_SENTINEL);
        if pr < self.total_rows && pc < self.stride {
            return self.planes.cells[pr * self.stride + pc];
        }
        self.cell_slot_cold(r)
    }

    #[cold]
    #[inline(never)]
    fn cell_slot_cold(&self, r: usize) -> u32 {
        if !self.edges_only {
            let _ = self.plane_row(r);
        }
        NO_LEAF
    }

    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn leaf_at_raw(&self, r: i32, c: i32) -> &LeafRecord {
        let slot = self.cell_slot(r as isize as usize, c as isize as usize);
        self.planes
            .leaves
            .get(slot as usize)
            .unwrap_or(&LeafRecord::SENTINEL)
    }

    pub(super) fn is_inside(&self, r: usize, c: usize) -> bool {
        r >= self.origin_row
            && r < self.origin_row.saturating_add(self.mi_rows)
            && c >= self.origin_col
            && c < self.origin_col.saturating_add(self.mi_cols)
    }

    #[expect(clippy::inline_always)]
    #[inline(always)]
    pub(super) fn flags_at_each<const N: usize>(
        &self,
        positions: [(usize, usize); N],
    ) -> [NeighbourFlags; N] {
        let leaves = self.planes.leaves.as_slice();
        positions.map(|(r, c)| {
            let slot = self.cell_slot(r, c);
            leaves
                .get(slot as usize)
                .map_or(ABSENT_NEIGHBOUR_FLAGS, |leaf| leaf.flags)
        })
    }

    #[cfg(test)]
    pub(super) fn flags_at(&self, r: i32, c: i32) -> Option<NeighbourFlags> {
        let flags = self.leaf_at_raw(r, c).flags;
        flags.is_present().then_some(flags)
    }

    #[expect(clippy::inline_always)]
    #[inline(always)]
    pub(super) fn get(&self, r: i32, c: i32) -> Option<NeighbourCell> {
        let leaf = self.leaf_at_raw(r, c);
        if !leaf.is_resolved() {
            return None;
        }
        let global_lists = leaf.global_mv_lists();
        let global = if global_lists == 0 {
            NeighbourMotionModel::None
        } else {
            NeighbourMotionModel::Global(global_lists)
        };
        let (model, sub_mv, sub_mv1) = if leaf.model_bits() == 0 {
            (global, leaf.mv, leaf.mv1)
        } else {
            self.warp_motion(leaf, global, r, c)
        };
        Some(NeighbourCell {
            flags: leaf.flags,
            motion: NeighbourMotion {
                mv: leaf.mv,
                mv1: leaf.mv1,
                sub_mv,
                sub_mv1,
                model,
                cwp_weight: leaf.cwp_weight(),
                base_r: leaf.base_r as u32,
                base_c: leaf.base_c as u32,
                bw4: leaf.bw4(),
                bh4: leaf.bh4(),
            },
        })
    }

    #[expect(clippy::inline_always)]
    #[inline(always)]
    pub(super) fn probe(&self, r: i32, c: i32) -> Option<&LeafRecord> {
        let leaf = self.leaf_at_raw(r, c);
        leaf.is_resolved().then_some(leaf)
    }

    /// Plane index of the block's first cell, when every cell its § 7.12.2 probes can name lies inside the plane.
    #[inline]
    fn probe_origin(&self, block: &super::MvBlockContext) -> Option<usize> {
        let pr = block
            .mi_row
            .wrapping_sub(self.origin_row)
            .wrapping_add(self.row_bias);
        let pc = block
            .mi_col
            .wrapping_sub(self.origin_col)
            .wrapping_add(LEFT_SENTINEL);
        let rows = 1..self.total_rows.saturating_sub(block.bh4);
        let cols = LEFT_SENTINEL..self.stride.saturating_sub(block.bw4.max(2));
        (rows.contains(&pr) && cols.contains(&pc)).then(|| pr * self.stride + pc)
    }

    /// The leaves under the probes `(rows, cols, enabled)` of `block`, the sentinel where a probe finds none.
    #[inline]
    pub(super) fn probed_leaves(
        &self,
        block: &super::MvBlockContext,
        (rows, cols, enabled): (&[i32; 9], &[i32; 9], u16),
    ) -> [&LeafRecord; 9] {
        let Some(origin) = self.probe_origin(block) else {
            return self.probed_leaves_outside(block, (rows, cols, enabled));
        };
        core::array::from_fn(|i| {
            let offset = rows[i] as isize * self.stride as isize + cols[i] as isize;
            let slot = self.planes.cells[origin.wrapping_add_signed(offset)];
            let leaves = &self.planes.leaves;
            leaves.get(slot as usize).unwrap_or(&LeafRecord::SENTINEL)
        })
    }

    #[cold]
    #[inline(never)]
    fn probed_leaves_outside(
        &self,
        block: &super::MvBlockContext,
        (rows, cols, enabled): (&[i32; 9], &[i32; 9], u16),
    ) -> [&LeafRecord; 9] {
        core::array::from_fn(|i| {
            if enabled >> i & 1 == 0 {
                return &LeafRecord::SENTINEL;
            }
            self.leaf_at_raw(block.mi_row as i32 + rows[i], block.mi_col as i32 + cols[i])
        })
    }

    fn model(&self, leaf: &LeafRecord, offset: usize) -> Option<[i32; 6]> {
        let models = &self.planes.models;
        models.get(leaf.models_index() + offset).copied()
    }

    fn splat(&self, leaf: &LeafRecord, list: usize) -> Option<[i32; 6]> {
        let bits = leaf.model_bits();
        match list {
            0 if bits & LeafRecord::SPLAT0 != 0 => self.model(leaf, 0),
            1 if bits & LeafRecord::SPLAT1 != 0 => {
                self.model(leaf, usize::from(bits & LeafRecord::SPLAT0 != 0))
            }
            _ => None,
        }
    }

    pub(super) fn stored_warp(&self, leaf: &LeafRecord) -> Option<[i32; 6]> {
        let bits = leaf.model_bits();
        if bits & LeafRecord::STORED_IS_SPLAT0 != 0 {
            self.splat(leaf, 0)
        } else if bits & LeafRecord::STORED_OWN != 0 {
            let splats = (bits & (LeafRecord::SPLAT0 | LeafRecord::SPLAT1)).count_ones();
            self.model(leaf, splats as usize)
        } else {
            None
        }
    }

    /// The list motion vector of `leaf` at the probed position `at`, warped when the list has a splat model.
    #[expect(clippy::inline_always)]
    #[inline(always)]
    pub(super) fn sub_mv(&self, leaf: &LeafRecord, list: usize, at: (i32, i32)) -> MotionVector {
        if leaf.model_bits() & (LeafRecord::SPLAT0 << list) == 0 {
            return if list == 0 { leaf.mv } else { leaf.mv1 };
        }
        self.splat_sub_mv(leaf, list, at)
    }

    #[inline(never)]
    fn splat_sub_mv(&self, leaf: &LeafRecord, list: usize, (r, c): (i32, i32)) -> MotionVector {
        let mv = if list == 0 { leaf.mv } else { leaf.mv1 };
        let (base_r, base_c) = (leaf.base_r as usize, leaf.base_c as usize);
        self.splat(leaf, list).map_or(mv, |params| {
            warp_sub_mv_at(params, base_r, base_c, r as usize, c as usize)
        })
    }

    #[inline]
    pub(super) fn sub_mvs(&self, leaf: &LeafRecord, at: (i32, i32)) -> [MotionVector; 2] {
        [self.sub_mv(leaf, 0, at), self.sub_mv(leaf, 1, at)]
    }

    #[inline]
    pub(super) fn is_global_mv(&self, leaf: &LeafRecord, list: usize) -> bool {
        leaf.global_mv_lists() & (1 << list) != 0
            && (leaf.model_bits() & (LeafRecord::STORED_IS_SPLAT0 | LeafRecord::STORED_OWN) == 0
                || self.stored_warp(leaf).is_none())
    }

    #[inline(never)]
    fn warp_motion(
        &self,
        leaf: &LeafRecord,
        global: NeighbourMotionModel,
        r: i32,
        c: i32,
    ) -> (NeighbourMotionModel, MotionVector, MotionVector) {
        let bits = leaf.model_bits();
        let mut models = self.planes.models.get(leaf.models_index()..);
        let mut take = |bit: u8| {
            let (first, rest) = models.filter(|_| bits & bit != 0)?.split_first()?;
            models = Some(rest);
            Some(*first)
        };
        let splat0 = take(LeafRecord::SPLAT0);
        let splat1 = take(LeafRecord::SPLAT1);
        let stored = if bits & LeafRecord::STORED_IS_SPLAT0 != 0 {
            splat0
        } else {
            take(LeafRecord::STORED_OWN)
        };
        let at = |params| {
            warp_sub_mv_at(
                params,
                leaf.base_r as usize,
                leaf.base_c as usize,
                r as usize,
                c as usize,
            )
        };
        (
            stored.map_or(global, NeighbourMotionModel::Warp),
            splat0.map_or(leaf.mv, at),
            splat1.map_or(leaf.mv1, at),
        )
    }

    /// `motion.base_c` of `Self::get(r, c)` without building the cell.
    #[inline]
    pub fn base_c_at(&self, r: i32, c: i32) -> Option<u32> {
        let leaf = self.leaf_at_raw(r, c);
        leaf.is_resolved().then_some(leaf.base_c as u32)
    }

    pub fn intrabc_mv_at(&self, r: usize, c: usize) -> Option<MotionVector> {
        let leaf = self.leaf_at_raw(i32::try_from(r).ok()?, i32::try_from(c).ok()?);
        (leaf.is_resolved()
            && leaf.flags.ref_frame0() == INTRABC_REF_FRAME
            && leaf.flags.ref_frame1().is_none())
        .then_some(leaf.mv)
    }

    pub(crate) fn capture_spatial_intrabc_probes(
        &self,
        block: &super::MvBlockContext,
    ) -> SpatialIntrabcProbes {
        let geometry = SpatialScanGeometry {
            mi_row: block.mi_row,
            mi_col: block.mi_col,
            n4w: block.bw4,
            n4h: block.bh4,
            mi_rows: block.mi_rows,
            mi_cols: block.mi_cols,
            sb_size4: block.sb_h4,
        };
        let base_c = |r: usize, c: usize| {
            self.base_c_at(i32::try_from(r).ok()?, i32::try_from(c).ok()?)
                .map(|col| col as usize)
        };
        capture_spatial_intrabc_probes(geometry, |r, c| base_c(r, c).is_some(), base_c)
    }

    #[cfg(debug_assertions)]
    pub fn warp_model_at(&self, r: usize, c: usize) -> Option<[i32; 6]> {
        self.get(i32::try_from(r).ok()?, i32::try_from(c).ok()?)?
            .motion
            .warp_params()
    }

    pub(crate) fn is_non_tip_at(&self, r: i32, c: i32) -> bool {
        let flags = self.leaf_at_raw(r, c).flags;
        flags.is_present() && flags.ref_frame0() != TIP_REF_FRAME
    }
}

#[cfg(test)]
#[path = "neighbour_grid_tests.rs"]
mod tests;
