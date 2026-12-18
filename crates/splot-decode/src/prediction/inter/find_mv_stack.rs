// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use core::hint::select_unpredictable;

use splot_core::headers::sequence::DrlReorder;
use splot_recon::IDENTITY_WARP_PARAMS;
use splot_recon::math::round2_signed;

use super::block::{WARP_PARAM_REDUCE_BITS, WARPEDMODEL_PREC_BITS, WARPEDMODEL_TRANS_CLAMP};
use super::{MotionVector, mc::CWP_EQUAL};
use crate::tile::superblock_of;

pub(crate) const MAX_REF_MV_STACK_SIZE: usize = 6;

pub(crate) const MAX_WARP_REF_CANDIDATES: usize = 4;
/// `need` of `find_mv_stack_upto` that builds the whole stack.
pub const ALL_CANDIDATES: usize = usize::MAX;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FixedStack<T, const N: usize> {
    entries: [T; N],
    len: usize,
}

impl<T: Default, const N: usize> FixedStack<T, N> {
    pub(crate) fn new() -> Self {
        Self {
            entries: core::array::from_fn(|_| T::default()),
            len: 0,
        }
    }

    pub(crate) fn from_entries(entries: impl IntoIterator<Item = T>) -> Self {
        let mut stack = Self::new();
        for entry in entries {
            if !stack.try_push(entry) {
                break;
            }
        }
        stack
    }
}

impl<T: Default, const N: usize> Default for FixedStack<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Copy, const N: usize> FixedStack<T, N> {
    /// An empty stack whose unused slots hold `fill`.
    pub const fn filled(fill: T) -> Self {
        Self {
            entries: [fill; N],
            len: 0,
        }
    }
}

impl<T, const N: usize> FixedStack<T, N> {
    pub fn try_push(&mut self, entry: T) -> bool {
        let Some(slot) = self.entries.get_mut(self.len) else {
            return false;
        };
        *slot = entry;
        self.len += 1;
        true
    }
}

impl<T, const N: usize> core::ops::Deref for FixedStack<T, N> {
    type Target = [T];

    fn deref(&self) -> &Self::Target {
        &self.entries[..self.len]
    }
}

impl<T, const N: usize> core::ops::DerefMut for FixedStack<T, N> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.entries[..self.len]
    }
}

pub const TIP_REF_FRAME: i8 = 7;
pub const INTRABC_REF_FRAME: i8 = -2;
/// [`NeighbourFlags::refs`] of a leaf that predicts from the TIP frame alone.
const TIP_REFS: u16 = NeighbourFlags::refs_of(TIP_REF_FRAME, None);

const GM_TRANS_ONLY_PREC_DIFF: u32 = WARPEDMODEL_PREC_BITS - 3;

const MV_BORDER: i32 = 128;

const MI_SIZE: i32 = 4;
macro_rules! fms_structs {
    ($($(#[$m:meta])* $vis:vis struct $n:ident $([$($g:tt)*])? { $($(#[$fm:meta])* $fv:vis $f:ident : $t:ty),* $(,)? })*) => {
        $($(#[$m])* $vis struct $n $(<$($g)*>)? { $($(#[$fm])* $fv $f: $t,)* })*
    };
}
macro_rules! fms_fns {
    () => {};
    ($(#[$m:meta])* $vis:vis const fn $n:ident $([$($g:tt)*])? ($($a:tt)*) $(-> $t:ty)? => $b:block; $($r:tt)*) => { $(#[$m])* $vis const fn $n $(<$($g)*>)? ($($a)*) $(-> $t)? $b fms_fns! { $($r)* } };
    ($(#[$m:meta])* $vis:vis const fn $n:ident $([$($g:tt)*])? ($($a:tt)*) $(-> $t:ty)? => $b:expr; $($r:tt)*) => { $(#[$m])* $vis const fn $n $(<$($g)*>)? ($($a)*) $(-> $t)? { $b } fms_fns! { $($r)* } };
    ($(#[$m:meta])* $vis:vis fn $n:ident $([$($g:tt)*])? ($($a:tt)*) $(-> $t:ty)? => $b:block; $($r:tt)*) => { $(#[$m])* $vis fn $n $(<$($g)*>)? ($($a)*) $(-> $t)? $b fms_fns! { $($r)* } };
    ($(#[$m:meta])* $vis:vis fn $n:ident $([$($g:tt)*])? ($($a:tt)*) $(-> $t:ty)? => $b:expr; $($r:tt)*) => { $(#[$m])* $vis fn $n $(<$($g)*>)? ($($a)*) $(-> $t)? { $b } fms_fns! { $($r)* } };
}

mod candidates;
mod derived;
mod neighbour_grid;
mod temporal;
mod warp_bank;
pub use candidates::{CandidateStack, MvStack};
pub(crate) use candidates::{CompoundMvCandidate, CompoundMvStack};
use candidates::{SpatialScan, find_candidates};
use derived::{derived_pairs, derived_singles};
use neighbour_grid::{ABSENT_NEIGHBOUR_FLAGS, NeighbourCell, NeighbourFlags};
pub use neighbour_grid::{
    BlockPrecisionRecord, GridPlanes, LeafRecord, NON_INTER_FLAG_SYNTAX, NeighbourFlagSyntax,
    NeighbourGridMode, NeighbourMotionValues, NeighbourMvGrid, ZERO_NEIGHBOUR_MOTION_VALUES,
    compound_motion_mode,
};
pub use temporal::reference_order_hints;
pub use temporal::{
    MotionFieldLayout, OrderHintMvContext, OwnedTrajectoryFields, OwnedTrajectoryScratch,
    StoredRef, StoredTemporalCell, TemporalBandPlan, TemporalMotionBand, TemporalMotionBlock,
    TemporalMotionField, TemporalMotionFieldMetadata, TemporalMvContext, TemporalMvView,
    TemporalProjectionConfig, TemporalRecordRow, TemporalRefs, TipReferencePair,
    restricted_reference_mask, tip_reference_pair_from_hints,
};
pub use warp_bank::{WarpParamBank, WarpParamStack};

#[derive(Clone, Copy, Debug, Eq, PartialEq, PartialOrd, Ord)]
pub enum MotionMode {
    Simple,
    InterIntra,
    LocalWarp,
    DeltaWarp,
    ExtendWarp,
}

const SWITCHABLE_FILTERS: u8 = 3;
const INTER_FILTER_COMP_OFFSET: usize = SWITCHABLE_FILTERS as usize + 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MvBlockContext {
    pub mi_row: usize,
    pub mi_col: usize,
    pub bw4: usize,
    pub bh4: usize,
    pub sb_h4: usize,
    pub ref_frame0: i8,
    pub ref_frame1: Option<i8>,
    pub mi_rows: usize,
    pub mi_cols: usize,
}

impl MvBlockContext {
    fn is_sb_border(&self) -> bool {
        (self.mi_row & self.sb_h4.saturating_sub(1)) == 0
    }
}

/// Row deltas, column deltas and enable bits of the § 7.12.2 probes, in scan order.
fn mv_stack_spatial_probes(block: &MvBlockContext) -> ([i32; 9], [i32; 9], u16) {
    let (bw4, bh4) = (block.bw4 as i32, block.bh4 as i32);
    let border = i32::from(block.is_sb_border());
    let odd_col = block.mi_col as i32 & border;
    let above = |col: i32| ((odd_col + col) & !border) - odd_col;
    let above_right = above((bw4 - 1 - border).max(0));
    let top_right = above(if border == 1 { bw4.max(2) } else { bw4 });
    let (top, top_left) = (above(0), above(-1 - border));
    let far = -3 + i32::from(bw4 == 1 && block.mi_col & 1 == 1);
    let rows = [bh4 - 1, -1, 0, -1, bh4, -1, -1, bh4 - 1, 0];
    let cols = [-1, above_right, -1, top, -1, top_right, top_left, far, far];
    let enabled = 0b0_1100_0011
        | u16::from(bh4 >= 2) << 2
        | u16::from(bw4 >= if border == 1 { 4 } else { 2 }) << 3
        | u16::from(bh4 <= 16) << 4
        | u16::from(bw4 <= 16) << 5
        | u16::from(bh4 > 1) << 8;
    (rows, cols, enabled)
}

fn matches_block_ref(cell: NeighbourFlags, block: &MvBlockContext) -> bool {
    neighbour_matches_ref(cell, block.ref_frame0)
}

fn neighbour_matches_ref(cell: NeighbourFlags, ref_frame: i8) -> bool {
    cell.is_inter() && (cell.ref_frame0() == ref_frame || cell.ref_frame1() == Some(ref_frame))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ModeContext {
    pub new_mv_context: usize,
    pub warp_mv_count: usize,
    pub warp_sample_found: bool,
    pub warp_sample_found1: bool,
    pub extend_delta: (i32, i32),
}

pub fn find_mode_ctx(grid: &NeighbourMvGrid, block: &MvBlockContext) -> ModeContext {
    find_mode_ctx_with_tip(grid, block, None)
}

pub fn find_mode_ctx_with_tip(
    grid: &NeighbourMvGrid,
    block: &MvBlockContext,
    tip_ref_pair: Option<(i8, i8)>,
) -> ModeContext {
    let neighbours = block_neighbour_ctx(grid, block);
    mode_ctx_from_neighbours(grid, block, tip_ref_pair, &neighbours)
}

pub(crate) fn mode_ctx_from_neighbours(
    grid: &NeighbourMvGrid,
    block: &MvBlockContext,
    tip_ref_pair: Option<(i8, i8)>,
    neighbours: &BlockNeighbourContext,
) -> ModeContext {
    ModeContext {
        new_mv_context: new_mv_ctx_from_neighbours(block, tip_ref_pair, neighbours),
        ..warp_ctx_from_neighbours(grid, block, neighbours)
    }
}

#[expect(clippy::inline_always)]
#[inline(always)]
#[expect(clippy::needless_bitwise_bool, reason = "branch-free hot path")]
pub(crate) fn new_mv_ctx_from_neighbours(
    block: &MvBlockContext,
    tip_ref_pair: Option<(i8, i8)>,
    neighbours: &BlockNeighbourContext,
) -> usize {
    let own = NeighbourFlags::refs_of(block.ref_frame0, block.ref_frame1);
    let is_tip_pair = tip_ref_pair == block.ref_frame1.map(|ref1| (block.ref_frame0, ref1));
    let (mut found, mut newmv) = (0u32, false);
    for (index, &cell) in neighbours.immediate.iter().enumerate() {
        let coded = [cell.newmv_for_list0(), cell.newmv_for_list1()];
        let (names, is_newmv) = if block.ref_frame1.is_some() {
            let pair = cell.refs() == own;
            let tip = is_tip_pair & (cell.refs() == TIP_REFS);
            (pair | tip, coded[0] | (pair & coded[1]))
        } else {
            let lists = [0, 1].map(|list| cell.list_ref_frame(list) == block.ref_frame0);
            let is_newmv = (lists[0] & coded[0]) | (!lists[0] & coded[1]);
            (lists[0] | lists[1], is_newmv)
        };
        let names = names & cell.is_inter();
        found |= u32::from(names) << index;
        newmv |= names & is_newmv;
    }
    let nearest_match = usize::from(found & 0b1010 != 0) + usize::from(found & 0b0101 != 0);
    nearest_match + 2 * usize::from(newmv)
}

#[expect(clippy::inline_always)]
#[inline(always)]
pub(crate) fn warp_ctx_from_neighbours(
    grid: &NeighbourMvGrid,
    block: &MvBlockContext,
    neighbours: &BlockNeighbourContext,
) -> ModeContext {
    let mut cells = neighbours.immediate;
    let is_sb_border = block.is_sb_border();
    let (bw4, bh4) = (block.bw4 as i32, block.bh4 as i32);
    let odd_col = (block.mi_col & 1) as i32;
    let (above_right_col, above_left_col) = if is_sb_border {
        ((bw4 - 2).max(0) - odd_col, -odd_col)
    } else {
        (bw4 - 1, 0)
    };
    let deltas = [
        (bh4 - 1, -1),
        (-1, above_right_col),
        (0, -1),
        (-1, above_left_col),
    ];
    if is_sb_border {
        let column = |delta: i32| block.mi_col.wrapping_add_signed(delta as isize);
        [cells[1], cells[3]] = grid.sb_border_flags(
            block.mi_col,
            block.mi_row.wrapping_sub(1),
            [column(above_right_col), column(above_left_col)],
        );
    }
    let probed = 3 + usize::from(bw4 >= if is_sb_border { 4 } else { 2 });
    let (mut samples, mut warp_mv_count, mut warp_sample_found1) = (0u32, 0, false);
    for (index, &cell) in cells.iter().enumerate().take(probed) {
        if matches_block_ref(cell, block) {
            samples |= 1 << index;
            warp_mv_count += usize::from(cell.is_warp());
        }
        warp_sample_found1 |= block
            .ref_frame1
            .is_some_and(|ref1| neighbour_matches_ref(cell, ref1));
    }
    ModeContext {
        new_mv_context: 0,
        warp_mv_count,
        warp_sample_found: samples != 0,
        warp_sample_found1,
        extend_delta: deltas
            .get(samples.trailing_zeros() as usize)
            .copied()
            .unwrap_or((0, 0)),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BlockNeighbourContext {
    cells: [NeighbourFlags; 2],
    cell_count: usize,
    npos_cells: [NeighbourFlags; 2],
    npos_count: usize,
    immediate: [NeighbourFlags; 4],
}

impl BlockNeighbourContext {
    const MAX_NEIGHBOUR_REFS: usize = 7;

    pub fn is_inter_ctx(&self) -> usize {
        let intra = |n: usize| self.cell_count > n && !self.cells[n].is_inter();
        match (self.cell_count, intra(0), intra(1)) {
            (2, true, true) => 3,
            (2, first, second) => usize::from(first || second),
            (_, first, _) => 2 * usize::from(first),
        }
    }

    pub fn skip_mode_ctx(&self) -> usize {
        self.cells
            .map(|cell| usize::from(cell.skip_mode()))
            .iter()
            .sum()
    }

    pub fn skip_ctx(&self) -> usize {
        self.cells.map(|cell| usize::from(cell.skip())).iter().sum()
    }

    /// The § 8.3.2 `count_refs` of references `0..7`, one per nibble.
    #[inline]
    pub fn ref_counts(&self) -> u32 {
        let mut ref_counts = 0u32;
        for cell in self.cells.iter().take(self.cell_count) {
            if !cell.is_inter() {
                continue;
            }
            for ref_frame in [cell.ref_frame0(), cell.ref_frame1().unwrap_or(-1)] {
                if (ref_frame as u8 as usize) < Self::MAX_NEIGHBOUR_REFS {
                    ref_counts += 1 << (4 * ref_frame as u8);
                }
            }
        }
        ref_counts
    }

    pub(crate) fn skip_mode_ref_pair(
        &self,
        default: (i8, i8),
        tip_ref_pair: Option<(i8, i8)>,
    ) -> (i8, i8) {
        for cell in self.cells.iter().take(self.cell_count) {
            if cell.ref_frame0() < 0 {
                continue;
            }
            if cell.ref_frame0() == TIP_REF_FRAME {
                return tip_ref_pair.map_or(default, |(first, second)| {
                    (first.min(second), first.max(second))
                });
            }
            if let Some(ref_frame1) = cell.ref_frame1().filter(|&ref_frame| ref_frame >= 0) {
                return (cell.ref_frame0(), ref_frame1);
            }
            break;
        }
        default
    }

    pub fn tip_mode_ctx(&self) -> usize {
        self.cells
            .iter()
            .take(self.cell_count)
            .filter(|cell| cell.ref_frame0() == TIP_REF_FRAME)
            .count()
    }

    /// The § 8.3.2 comp-mode context; `backward`r` says whether logical reference `r` lies after the current frame.
    #[inline]
    pub fn comp_mode_ctx(&self, backward: &[bool]) -> usize {
        let is_backward = |cell| is_backward_ref_frame(cell, backward);
        match self.cell_count {
            0 => 1,
            1 => {
                let neighbour = self.cells[0];
                if neighbour.ref_frame1().is_some() {
                    3
                } else {
                    usize::from(is_backward(neighbour))
                }
            }
            _ => {
                let first = self.cells[0];
                let second = self.cells[1];
                match (first.ref_frame1().is_some(), second.ref_frame1().is_some()) {
                    (false, false) => usize::from(is_backward(first) ^ is_backward(second)),
                    (false, true) => 2 + usize::from(is_backward(first) || !first.is_inter()),
                    (true, false) => 2 + usize::from(is_backward(second) || !second.is_inter()),
                    (true, true) => 4,
                }
            }
        }
    }

    pub(crate) fn compound_group_idx_ctx(
        &self,
        equal_ref_distance: bool,
        furthest_future_ref: Option<i8>,
    ) -> usize {
        let ctx0 = self.compound_one_ref_ctx(0, furthest_future_ref);
        let ctx1 = self.compound_one_ref_ctx(1, furthest_future_ref);
        ctx0 + ctx1 + usize::from(ctx0 != 0 && ctx1 != 0) + usize::from(equal_ref_distance) * 6
    }

    fn compound_one_ref_ctx(&self, index: usize, furthest_future_ref: Option<i8>) -> usize {
        let Some(cell) = self
            .cells
            .get(index)
            .copied()
            .filter(|_| index < self.cell_count)
        else {
            return 0;
        };
        if !cell.is_inter() {
            return 0;
        }
        if cell.ref_frame1().is_some() {
            usize::from(cell.masked_compound())
        } else if Some(cell.ref_frame0()) == furthest_future_ref {
            2
        } else {
            0
        }
    }

    #[inline]
    pub fn interp_filter_ctx(&self, ref_frame0: i8, ref_frame1_is_inter: bool) -> usize {
        let mut neighbour_filter_type = [SWITCHABLE_FILTERS; 2];
        for (slot, cell) in self.npos_cells.iter().take(self.npos_count).enumerate() {
            if neighbour_matches_ref(*cell, ref_frame0) {
                neighbour_filter_type[slot] = cell.interp_filter();
            }
        }

        let [left_type, above_type] = neighbour_filter_type;
        let mut ctx = usize::from(ref_frame1_is_inter) * INTER_FILTER_COMP_OFFSET;
        if left_type == above_type {
            ctx += usize::from(left_type);
        } else if left_type == SWITCHABLE_FILTERS {
            ctx += usize::from(above_type);
        } else if above_type == SWITCHABLE_FILTERS {
            ctx += usize::from(left_type);
        } else {
            ctx += usize::from(SWITCHABLE_FILTERS);
        }
        ctx
    }

    pub fn amvd_ctx(&self, ref_frame0: i8) -> usize {
        self.cells
            .iter()
            .take(self.cell_count)
            .filter(|cell| cell.is_inter() && cell.ref_frame0() == ref_frame0 && cell.use_amvd())
            .count()
    }

    pub fn use_extend_warp_ctx(&self) -> usize {
        self.npos_cells
            .iter()
            .take(self.npos_count)
            .filter(|cell| cell.is_warp())
            .count()
    }

    #[inline]
    pub fn use_local_warp_ctx(&self) -> usize {
        let cells = self.npos_cells.iter().take(self.npos_count);
        usize::from(cells.clone().any(|cell| cell.is_warp()))
            + cells.filter(|cell| cell.is_local_warp()).count()
    }

    /// The § 8.3.2 `use_intrabc` context.
    pub fn intrabc_ctx(&self) -> usize {
        self.npos_cells
            .iter()
            .take(self.npos_count)
            .filter(|cell| cell.ref_frame0() == INTRABC_REF_FRAME)
            .count()
    }

    /// The § 8.3.2 `morph_pred` context.
    pub fn morph_pred_ctx(&self) -> usize {
        self.npos_cells
            .iter()
            .take(self.npos_count)
            .filter(|cell| cell.morph_pred())
            .count()
    }

    pub(crate) fn most_probable_precision_ctx(&self) -> usize {
        self.npos_cells
            .iter()
            .take(self.npos_count)
            .filter(|cell| cell.use_most_probable_precision())
            .count()
    }

    #[inline]
    pub(crate) fn pb_mv_precision_ctx(&self, frame_precision: u8) -> usize {
        usize::from(
            self.npos_cells
                .iter()
                .take(self.npos_count)
                .any(|cell| cell.mv_precision() < frame_precision),
        )
    }
}

/// The § 8.3.2 `single_ref` / `comp_ref` context of `ref_idx` from the `BlockNeighbourContext::ref_counts` `counts`.
pub const fn ref_count_ctx(counts: u32, num_total_refs: usize, ref_idx: usize) -> usize {
    let refs = if num_total_refs < 7 {
        num_total_refs
    } else {
        7
    };
    let this = counts.wrapping_shr(4 * ref_idx as u32) & 0xf;
    let next = (counts & ((1 << (4 * refs)) - 1))
        .wrapping_shr(4 * ref_idx as u32 + 4)
        .wrapping_mul(0x1111_1111)
        >> 28;
    (this >= next) as usize + (this > next) as usize
}

#[expect(clippy::inline_always)]
#[inline(always)]
pub fn block_neighbour_ctx(
    grid: &NeighbourMvGrid,
    block: &MvBlockContext,
) -> BlockNeighbourContext {
    let cells = grid.immediate_flags(block.mi_row, block.mi_col, block.bw4, block.bh4);
    let present = (0..4).fold(0u32, |mask, i| mask | u32::from(cells[i].is_present()) << i);
    let first_two = |mask: u32| {
        let mut found = [ABSENT_NEIGHBOUR_FLAGS; 2];
        for i in (0..4).rev() {
            if mask >> i & 1 != 0 {
                found = [cells[i], found[0]];
            }
        }
        (found, (mask.count_ones() as usize).min(2))
    };
    let (buf, num_buf) = first_two(present);
    let (npos_cells, npos_count) = if block.is_sb_border() {
        first_two(present & 0b0101)
    } else {
        (buf, num_buf)
    };
    BlockNeighbourContext {
        cells: buf,
        cell_count: num_buf,
        npos_cells,
        npos_count,
        immediate: cells,
    }
}

fn is_backward_ref_frame(cell: NeighbourFlags, backward: &[bool]) -> bool {
    if !cell.is_inter() || cell.ref_frame0() < 0 {
        return false;
    }
    cell.ref_frame0() == TIP_REF_FRAME
        || backward
            .get(cell.ref_frame0() as usize)
            .copied()
            .unwrap_or(false)
}

/// AV2 § 7.12.2.2 `get_warp_motion_vector()` for a block center.
pub fn warp_predicted_mv(params: [i32; 6], block: &MvBlockContext, precision: u8) -> MotionVector {
    if params
        .iter()
        .zip(IDENTITY_WARP_PARAMS)
        .fold(0, |diff, (&a, b)| diff | (a ^ b))
        == 0
    {
        return MotionVector::ZERO;
    }
    let x = block.mi_col as i32 * 4 + (block.bw4 as i32 * 4) / 2 - 1;
    let y = block.mi_row as i32 * 4 + (block.bh4 as i32 * 4) / 2 - 1;
    let (row, col) = projected_warp_mv(params, x, y);
    let (shift, scale) = if precision == super::read_mv::MV_PRECISION_EIGHTH_PEL {
        (WARPEDMODEL_PREC_BITS - 3, 1)
    } else {
        (WARPEDMODEL_PREC_BITS - 2, 2)
    };
    let row = round2_signed(row, shift) * scale;
    let col = round2_signed(col, shift) * scale;
    let mv = clip_and_clamp_projected_mv(block, row, col);
    if precision < super::read_mv::MV_PRECISION_HALF_PEL {
        super::read_mv::lower_mv_precision(precision, mv)
    } else {
        mv
    }
}

pub(crate) fn extend_warp_neighbour_params(
    grid: &NeighbourMvGrid,
    block: &MvBlockContext,
    delta_row: i32,
    delta_col: i32,
    global_warp_params: [i32; 6],
) -> Option<[i32; 6]> {
    let cell = grid.get(
        block.mi_row as i32 + delta_row,
        block.mi_col as i32 + delta_col,
    )?;
    let list = if cell.flags.ref_frame0() == block.ref_frame0 {
        0
    } else if cell.flags.ref_frame1() == Some(block.ref_frame0) {
        1
    } else {
        return None;
    };
    if cell.flags.is_warp() {
        return cell.motion.warp_params();
    }
    if cell.motion.is_global_mv(list) {
        return Some(global_warp_params);
    }
    let mv = if list == 0 {
        cell.motion.mv
    } else {
        cell.motion.mv1
    };
    let mut params = splot_recon::IDENTITY_WARP_PARAMS;
    let [Some(translation_x), Some(translation_y)] =
        [mv.col, mv.row].map(|value| value.checked_shl(WARPEDMODEL_PREC_BITS - 3))
    else {
        return None;
    };
    params[0] = translation_x;
    params[1] = translation_y;
    Some(params)
}

const LEAST_SQUARES_SAMPLES_MAX: usize = 8;

pub(crate) fn find_warp_samples(
    grid: &NeighbourMvGrid,
    block: &MvBlockContext,
    target_ref: i8,
) -> FixedStack<[i32; 4], LEAST_SQUARES_SAMPLES_MAX> {
    let mut samples = FixedStack::new();
    let mi_row = block.mi_row as i32;
    let mi_col = block.mi_col as i32;
    let w4 = block.bw4 as i32;
    let h4 = block.bh4 as i32;
    let mi_rows = block.mi_rows as i32;
    let mi_cols = block.mi_cols as i32;
    let add_sample = |samples: &mut FixedStack<[i32; 4], LEAST_SQUARES_SAMPLES_MAX>,
                      delta_row: i32,
                      delta_col: i32| {
        if samples.len() >= LEAST_SQUARES_SAMPLES_MAX {
            return;
        }
        let Some(cell) = grid.get(mi_row + delta_row, mi_col + delta_col) else {
            return;
        };
        let lists = [
            (cell.flags.ref_frame0() == target_ref && cell.flags.is_inter())
                .then_some(cell.motion.mv),
            (cell.flags.ref_frame1() == Some(target_ref)).then_some(cell.motion.mv1),
        ];
        for mv in lists.into_iter().flatten() {
            if samples.len() >= LEAST_SQUARES_SAMPLES_MAX {
                return;
            }
            let mid_y = (cell.motion.base_r * 4 + u32::from(cell.motion.bh4) * 2) as i32 - 1;
            let mid_x = (cell.motion.base_c * 4 + u32::from(cell.motion.bw4) * 2) as i32 - 1;
            let _ =
                samples.try_push([mid_y * 8, mid_x * 8, mid_y * 8 + mv.row, mid_x * 8 + mv.col]);
        }
    };
    let above_sample_stored = |delta_col: i32| -> bool {
        let col = mi_col + delta_col;
        if mi_row < 1 || col < 0 || col >= mi_cols {
            return false;
        }
        let sb_mask = block.sb_h4 as i32 - 1;
        if (mi_row & sb_mask) != 0 {
            return true;
        }
        if col % 2 == 0 {
            return true;
        }
        let src_w4 = grid
            .get(mi_row - 1, col)
            .map_or(0, |cell| cell.motion.bw4 as i32);
        if src_w4 == 1 {
            return false;
        }
        col + 1 < mi_cols
    };
    let mut do_top_left = true;
    let mut do_top_right = true;
    if mi_row > 0 {
        let col_offset = grid
            .get(mi_row - 1, mi_col)
            .map_or(0, |cell| cell.motion.base_c as i32 - mi_col);
        if col_offset < 0 {
            do_top_left = false;
        }
        let mut i = col_offset;
        let limit = w4.min(mi_cols - mi_col);
        while i < limit {
            let src_w = grid
                .get(mi_row - 1, mi_col + i)
                .map_or(1, |cell| (cell.motion.bw4 as i32).max(1));
            if above_sample_stored(i) {
                add_sample(&mut samples, -1, i);
            }
            i += src_w;
        }
        do_top_right = i == w4 && i < (mi_cols - mi_col);
    }
    if mi_col > 0 {
        let row_offset = grid
            .get(mi_row, mi_col - 1)
            .map_or(0, |cell| cell.motion.base_r as i32 - mi_row);
        if row_offset < 0 {
            do_top_left = false;
        }
        let mut i = row_offset;
        let limit = h4.min(mi_rows - mi_row);
        while i < limit {
            let src_h = grid
                .get(mi_row + i, mi_col - 1)
                .map_or(1, |cell| (cell.motion.bh4 as i32).max(1));
            add_sample(&mut samples, i, -1);
            i += src_h;
        }
    }
    if do_top_left && above_sample_stored(-1) {
        add_sample(&mut samples, -1, -1);
    }
    if do_top_right && w4 <= 16 && above_sample_stored(w4) {
        add_sample(&mut samples, -1, w4);
    }
    samples
}

const REF_MV_BANK_SIZE: usize = 4;
const BANK_REFS_PER_FRAME: i32 = 9;
const MAX_RMB_SB_HITS: u32 = 64;
const MAX_PR_NUM: usize = 16;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct RefMvBankEntry {
    key: i32,
    mv0: MotionVector,
    mv1: MotionVector,
    cwp_weight: i16,
}

impl Default for RefMvBankEntry {
    fn default() -> Self {
        Self {
            key: 0,
            mv0: MotionVector::ZERO,
            mv1: MotionVector::ZERO,
            cwp_weight: CWP_EQUAL,
        }
    }
}

#[derive(Clone, PartialEq)]
pub struct RefMvBank {
    entries: [[RefMvBankEntry; REF_MV_BANK_SIZE]; BANK_REFS_PER_FRAME as usize],
    sizes: [usize; BANK_REFS_PER_FRAME as usize],
    sb_hits: u32,
    remain_hits: i32,
    unit_hits: i32,
    current_sb: Option<(usize, usize)>,
}

impl RefMvBank {
    pub fn new() -> Self {
        Self {
            entries: [[RefMvBankEntry::default(); REF_MV_BANK_SIZE]; BANK_REFS_PER_FRAME as usize],
            sizes: [0; BANK_REFS_PER_FRAME as usize],
            sb_hits: 0,
            remain_hits: 0,
            unit_hits: 0,
            current_sb: None,
        }
    }

    pub(crate) fn reset(&mut self) {
        self.sizes.fill(0);
        self.sb_hits = 0;
        self.remain_hits = 0;
        self.unit_hits = 0;
        self.current_sb = None;
    }

    fn list_index(ref_frame0: i8, ref_frame1: Option<i8>) -> usize {
        match (ref_frame0, ref_frame1) {
            (r0, None) if (0..=5).contains(&r0) => r0 as usize,
            (0, Some(0)) => 6,
            (0, Some(1)) => 7,
            _ => 8,
        }
    }

    fn bank_key(ref_frame0: i8, ref_frame1: Option<i8>) -> i32 {
        match ref_frame1 {
            Some(r1) => i32::from(ref_frame0) + (i32::from(r1) + 1) * BANK_REFS_PER_FRAME,
            None => i32::from(ref_frame0),
        }
    }

    #[inline]
    pub fn reset_for_leaf(
        &mut self,
        grid: &NeighbourMvGrid,
        mi_row: usize,
        mi_col: usize,
        sb_size4: usize,
        seed_from_above: bool,
    ) {
        let sb = superblock_of(mi_row, mi_col, sb_size4);
        if self.current_sb != Some(sb) {
            self.enter_superblock(grid, sb, sb_size4, seed_from_above);
        }
    }

    fn enter_superblock(
        &mut self,
        grid: &NeighbourMvGrid,
        sb: (usize, usize),
        sb_size4: usize,
        seed_from_above: bool,
    ) {
        let new_sb_row = self.current_sb.is_none_or(|(row, _)| row != sb.0);
        self.current_sb = Some(sb);
        self.sb_hits = 0;
        self.remain_hits = 0;
        self.unit_hits = 0;
        if new_sb_row {
            self.sizes.fill(0);
        }
        if seed_from_above {
            seed_walk_from_row_above(grid, sb.0 * sb_size4, sb.1 * sb_size4, sb_size4, |cell| {
                self.update(
                    cell.flags.ref_frame0(),
                    cell.flags.ref_frame1(),
                    cell.motion.mv,
                    cell.flags.ref_frame1().map(|_| cell.motion.mv1),
                    cell.motion.cwp_weight,
                    false,
                );
            });
        }
    }

    fn update_unit_budget(
        &mut self,
        mi_row: usize,
        mi_col: usize,
        n4w: usize,
        n4h: usize,
        sb_size4: usize,
    ) {
        let unit_shift = (sb_size4 >> 3).max(1).trailing_zeros();
        let unit_count = ((n4w >> unit_shift).max(1) * (n4h >> unit_shift).max(1)) as i32;
        if (mi_row | mi_col) & sb_size4.wrapping_sub(1) == 0 {
            self.remain_hits = unit_count.max(4);
            self.unit_hits = 0;
        } else if (mi_row | mi_col) & ((1 << unit_shift) - 1) == 0 {
            self.remain_hits += unit_count;
            self.unit_hits = 0;
        }
    }

    #[inline]
    pub fn update_count_for_non_inter(
        &mut self,
        mi_row: usize,
        mi_col: usize,
        n4w: usize,
        n4h: usize,
        sb_size4: usize,
    ) {
        if self.sb_hits >= MAX_RMB_SB_HITS {
            return;
        }
        self.update_unit_budget(mi_row, mi_col, n4w, n4h, sb_size4);
    }

    #[expect(clippy::too_many_arguments)]
    #[inline]
    pub fn update_for_block(
        &mut self,
        ref_frame0: i8,
        ref_frame1: Option<i8>,
        mv: MotionVector,
        mv1: Option<MotionVector>,
        cwp_weight: i16,
        mi_row: usize,
        mi_col: usize,
        n4w: usize,
        n4h: usize,
        sb_size4: usize,
    ) {
        if self.sb_hits >= MAX_RMB_SB_HITS {
            return;
        }
        self.update_unit_budget(mi_row, mi_col, n4w, n4h, sb_size4);
        if self.remain_hits == 0 || self.unit_hits >= 16 {
            return;
        }
        self.remain_hits -= 1;
        self.unit_hits += 1;
        self.update(ref_frame0, ref_frame1, mv, mv1, cwp_weight, true);
    }

    fn update(
        &mut self,
        ref_frame0: i8,
        ref_frame1: Option<i8>,
        mv: MotionVector,
        mv1: Option<MotionVector>,
        cwp_weight: i16,
        from_within_sb: bool,
    ) {
        if from_within_sb {
            self.sb_hits += 1;
        } else {
            self.sb_hits = self.sb_hits.saturating_add(1);
        }
        let list = Self::list_index(ref_frame0, ref_frame1);
        let entry = RefMvBankEntry {
            key: Self::bank_key(ref_frame0, ref_frame1),
            mv0: mv,
            mv1: mv1.unwrap_or(MotionVector::ZERO),
            cwp_weight,
        };
        renew_bank_entry(
            &mut self.entries[list],
            &mut self.sizes[list],
            &entry,
            |kept| {
                (kept.key == entry.key)
                    & (kept.mv0.bits() == entry.mv0.bits())
                    & (kept.mv1.bits() == entry.mv1.bits())
            },
        );
    }

    /// The entries kept for the reference pair, the newest one first.
    fn newest_first(
        &self,
        ref_frame0: i8,
        ref_frame1: Option<i8>,
    ) -> impl Iterator<Item = &RefMvBankEntry> {
        let list = Self::list_index(ref_frame0, ref_frame1);
        let key = Self::bank_key(ref_frame0, ref_frame1);
        let entries = self.entries[list][..self.sizes[list]].iter();
        entries.rev().filter(move |entry| entry.key == key)
    }

    #[inline]
    pub fn intrabc_candidates(&self) -> FixedStack<MotionVector, REF_MV_BANK_SIZE> {
        let entries = self.newest_first(INTRABC_REF_FRAME, None);
        FixedStack::from_entries(entries.map(|entry| entry.mv0))
    }
}

fn mv_in_frame_bounds(block: &MvBlockContext, mv: MotionVector) -> bool {
    let bw = block.bw4 as i32 * MI_SIZE;
    let bh = block.bh4 as i32 * MI_SIZE;
    let ref_y = block.mi_row as i32 * MI_SIZE + mv.row / 8;
    let ref_x = block.mi_col as i32 * MI_SIZE + mv.col / 8;
    ref_x > -bw
        && ref_y > -bh
        && ref_x < block.mi_cols as i32 * MI_SIZE
        && ref_y < block.mi_rows as i32 * MI_SIZE
}

impl Default for RefMvBank {
    fn default() -> Self {
        Self::new()
    }
}

fn seed_walk_from_row_above(
    grid: &NeighbourMvGrid,
    sb_row: usize,
    sb_col: usize,
    sb_size4: usize,
    mut visit: impl FnMut(&NeighbourCell),
) {
    if sb_row == 0 {
        return;
    }
    let cand_row = sb_row as i32 - 1;
    let mut cand_col = sb_col as i32;
    let mut row_hits = 0;
    while (cand_col as usize) < grid.origin_col.saturating_add(grid.mi_cols)
        && (cand_col as usize) < sb_col + sb_size4
        && row_hits < 4
    {
        let cand_col2 = (cand_col >> 1) << 1;
        let mut step = 1i32;
        if let Some(cell) = grid.get(cand_row, cand_col2) {
            if cell.flags.is_inter() {
                row_hits += 1;
                visit(&cell);
            }
            step = (cell.motion.bw4 as i32).max(1);
        }
        cand_col += step;
    }
}

/// Moves the entry `matches` accepts to the end of `entries`, which run from the oldest to the newest one. Without
/// such an entry `entry` goes to the end and a full bank drops its oldest one.
fn renew_bank_entry<T: Copy, const N: usize>(
    entries: &mut [T; N],
    size: &mut usize,
    entry: &T,
    matches: impl Fn(&T) -> bool,
) {
    let mut found = N;
    for (index, kept) in entries.iter().enumerate().rev() {
        found = select_unpredictable(matches(kept), index, found);
    }
    let is_new = found >= *size;
    let newest = *select_unpredictable(is_new, entry, &entries[found.min(N - 1)]);
    let gap = select_unpredictable(is_new, *size % N, found);
    *size = (*size + usize::from(is_new)).min(N);
    for index in 0..N - 1 {
        entries[index] = entries[index + usize::from(index >= gap)];
    }
    entries[*size - 1] = newest;
}

#[cfg(test)]
pub(crate) fn find_mv_stack(
    grid: &NeighbourMvGrid,
    block: &MvBlockContext,
    global_mv: MotionVector,
    bank: Option<(&RefMvBank, usize)>,
    reorder: (DrlReorder, bool),
    (temporal, order_hints): (Option<&TemporalMvContext>, Option<OrderHintMvContext<'_>>),
) -> MvStack {
    let temporal = temporal.map(TemporalMvContext::view);
    let hints = (temporal.as_ref(), order_hints);
    find_mv_stack_upto(grid, block, global_mv, bank, reorder, hints, ALL_CANDIDATES)
}

/// The first `need + 1` candidates of a single-reference block; `reorder` pairs the DRL order with temporal-first.
pub(crate) fn find_mv_stack_upto(
    grid: &NeighbourMvGrid,
    block: &MvBlockContext,
    global_mv: MotionVector,
    bank: Option<(&RefMvBank, usize)>,
    reorder: (DrlReorder, bool),
    (temporal, order_hints): (Option<&TemporalMvView<'_>>, Option<OrderHintMvContext<'_>>),
    need: usize,
) -> MvStack {
    let scan = SpatialScan::new(grid, block, temporal);
    let derive = || derived_singles(&scan, order_hints);
    find_candidates(&scan, &[global_mv], bank, reorder, need, derive)
}

/// The first `need + 1` candidates of a compound block.
pub(crate) fn find_compound_mv_stack_upto(
    grid: &NeighbourMvGrid,
    block: &MvBlockContext,
    global_mvs: [MotionVector; 2],
    bank: Option<(&RefMvBank, usize)>,
    drl_reorder: DrlReorder,
    temporal: Option<&TemporalMvView<'_>>,
    need: usize,
) -> CompoundMvStack {
    let scan = SpatialScan::new(grid, block, temporal);
    let derive = || derived_pairs(&scan, &global_mvs);
    find_candidates(&scan, &global_mvs, bank, (drl_reorder, false), need, derive)
}

fn generate_points_from_corners(
    grid: &NeighbourMvGrid,
    block: &MvBlockContext,
    warp: &mut WarpParamStack,
) {
    let bw4 = block.bw4 as i32;
    let bh4 = block.bh4 as i32;
    let Some(bottom_left) = warp_corner(grid, block, bh4 - 1, -1, 0) else {
        return;
    };
    for iter in 0..2 {
        if iter == 1 && (warp.num_found != 0 || block.bw4 > 16) {
            return;
        }
        let Some(top_left) = warp_corner(grid, block, -1, -1, iter) else {
            continue;
        };
        let Some(top_right) = warp_corner(grid, block, -1, bw4 - 1, iter) else {
            continue;
        };
        let [pts, mvs] = [0, 1].map(|i| [top_left[i], top_right[i], bottom_left[i]]);
        model_from_corners(block, pts, mvs, warp);
    }
}

fn model_from_corners(
    block: &MvBlockContext,
    pts: [[i32; 2]; 3],
    mvs: [[i32; 2]; 3],
    warp: &mut WarpParamStack,
) {
    let mut ref_pts = [[0i64; 2]; 3];
    let mut all_mvs_same = true;
    for n in 0..3 {
        for c in 0..2 {
            ref_pts[n][c] = (i64::from(pts[n][c]) << WARPEDMODEL_PREC_BITS)
                + (i64::from(mvs[n][c]) << GM_TRANS_ONLY_PREC_DIFF);
            if mvs[n][c] != mvs[0][c] {
                all_mvs_same = false;
            }
        }
    }
    if all_mvs_same || ref_pts.iter().flatten().any(|&value| value < 0) {
        return;
    }
    let width_log2 = (block.bw4 as u32 * 4).trailing_zeros();
    let height_log2 = (block.bh4 as u32 * 4).trailing_zeros();
    let y0 = pts[0][0];
    let x0 = pts[0][1];
    let raw_params = [
        (ref_pts[1][1] - ref_pts[0][1]) >> width_log2,
        (ref_pts[2][1] - ref_pts[0][1]) >> height_log2,
        (ref_pts[1][0] - ref_pts[0][0]) >> width_log2,
        (ref_pts[2][0] - ref_pts[0][0]) >> height_log2,
    ];
    let [Ok(wmmat2), Ok(wmmat3), Ok(wmmat4), Ok(wmmat5)] = raw_params.map(i32::try_from) else {
        return;
    };
    let mut wmmat = [0, 0, wmmat2, wmmat3, wmmat4, wmmat5];
    let wmmat0 =
        ref_pts[0][1] - i64::from(wmmat[2]) * i64::from(x0) - i64::from(wmmat[3]) * i64::from(y0);
    let wmmat1 =
        ref_pts[0][0] - i64::from(wmmat[4]) * i64::from(x0) - i64::from(wmmat[5]) * i64::from(y0);
    reduce_warp_model(&mut wmmat);
    let high = WARPEDMODEL_TRANS_CLAMP - (1 << WARP_PARAM_REDUCE_BITS);
    wmmat[0] = wmmat0.clamp(-i64::from(WARPEDMODEL_TRANS_CLAMP), i64::from(high)) as i32;
    wmmat[1] = wmmat1.clamp(-i64::from(WARPEDMODEL_TRANS_CLAMP), i64::from(high)) as i32;
    warp.insert(wmmat);
}

fn warp_corner(
    grid: &NeighbourMvGrid,
    block: &MvBlockContext,
    delta_row: i32,
    delta_col: i32,
    adjust_col: i32,
) -> Option<[[i32; 2]; 2]> {
    let mv_row = block.mi_row as i32 + delta_row;
    let mv_col = block.mi_col as i32 + delta_col;
    let is_sb_border = block.is_sb_border();
    let delta_col = delta_col + adjust_col;
    let mv_col2 = if delta_row < 0 && is_sb_border {
        let mi_col = block.mi_col as i32;
        (mi_col - (mi_col & 1)) + (delta_col - (delta_col & 1))
    } else {
        block.mi_col as i32 + delta_col
    };
    if is_sb_border && delta_col == 0 && block.bw4 <= 2 {
        return None;
    }
    let leaf = grid.probe(mv_row, mv_col2)?;
    let flags = leaf.flags;
    if !flags.is_inter() {
        return None;
    }
    let corner_mv = if flags.ref_frame0() == block.ref_frame0 {
        if flags.is_warp() {
            warp_motion_vector_at(grid.stored_warp(leaf)?, block, mv_row + 1, mv_col + 1)
        } else {
            grid.sub_mv(leaf, 0, (mv_row, mv_col2))
        }
    } else if flags.ref_frame1() == Some(block.ref_frame0) && !flags.is_warp() {
        grid.sub_mv(leaf, 1, (mv_row, mv_col2))
    } else {
        return None;
    };
    Some([
        [(mv_row + 1) * 4, (mv_col + 1) * 4],
        [corner_mv.row, corner_mv.col],
    ])
}

pub(crate) fn warp_sub_mv_at(
    params: [i32; 6],
    block_r: usize,
    block_c: usize,
    rr: usize,
    cc: usize,
) -> MotionVector {
    let i8 = (rr.saturating_sub(block_r)) >> 1;
    let j8 = (cc.saturating_sub(block_c)) >> 1;
    let src_x = (block_c * 4 + j8 * 8 + 4) as i32;
    let src_y = (block_r * 4 + i8 * 8 + 4) as i32;
    let (row, col) = projected_warp_mv(params, src_x, src_y);
    rounded_warp_sub_mv(row, col)
}

#[derive(Clone, Copy)]
pub(super) struct WarpSubMvWalk {
    row: i64,
    col: i64,
    step_row: i64,
    step_col: i64,
}

impl WarpSubMvWalk {
    pub(super) fn new(params: [i32; 6], block_r: usize, block_c: usize, i8: usize) -> Self {
        let src_x = (block_c * 4 + 4) as i32;
        let src_y = (block_r * 4 + i8 * 8 + 4) as i32;
        let (row, col) = projected_warp_mv(params, src_x, src_y);
        Self {
            row,
            col,
            step_row: 8 * i64::from(params[4]),
            step_col: 8 * (i64::from(params[2]) - (1i64 << WARPEDMODEL_PREC_BITS)),
        }
    }

    pub(super) fn next(&mut self) -> MotionVector {
        let mv = rounded_warp_sub_mv(self.row, self.col);
        self.row += self.step_row;
        self.col += self.step_col;
        mv
    }
}

const fn round_warp_projection(value: i64) -> i64 {
    const SHIFT: u32 = WARPEDMODEL_PREC_BITS - 3;
    let magnitude = ((value.unsigned_abs() + (1 << (SHIFT - 1))) >> SHIFT) as i64;
    if value < 0 { -magnitude } else { magnitude }
}

fn rounded_warp_sub_mv(row: i64, col: i64) -> MotionVector {
    let bound = (1 << 16) - 1;
    MotionVector {
        row: round_warp_projection(row).clamp(-bound, bound) as i32,
        col: round_warp_projection(col).clamp(-bound, bound) as i32,
    }
}

fn projected_warp_mv(params: [i32; 6], x: i32, y: i32) -> (i64, i64) {
    let x = i64::from(x);
    let y = i64::from(y);
    let one = 1i64 << WARPEDMODEL_PREC_BITS;
    (
        i64::from(params[4]) * x + (i64::from(params[5]) - one) * y + i64::from(params[1]),
        (i64::from(params[2]) - one) * x + i64::from(params[3]) * y + i64::from(params[0]),
    )
}

fn warp_motion_vector_at(
    params: [i32; 6],
    block: &MvBlockContext,
    pos_row: i32,
    pos_col: i32,
) -> MotionVector {
    let y = pos_row * 4;
    let x = pos_col * 4;
    let (row, col) = projected_warp_mv(params, x, y);
    clip_and_clamp_projected_mv(
        block,
        round_warp_projection(row),
        round_warp_projection(col),
    )
}

fn clip_and_clamp_projected_mv(block: &MvBlockContext, row: i64, col: i64) -> MotionVector {
    let bound = (1 << 16) - 1;
    let row = row.clamp(-bound, bound);
    let col = col.clamp(-bound, bound);
    clamp_mv(
        block,
        MotionVector {
            row: row as i32,
            col: col as i32,
        },
    )
}

pub(crate) fn reduce_warp_model(params: &mut [i32; 6]) {
    let max_value = (1i64 << (WARPEDMODEL_PREC_BITS - 1)) - (1i64 << WARP_PARAM_REDUCE_BITS);
    let min_value = -max_value;
    for (index, param) in params.iter_mut().enumerate().skip(2) {
        let offset = if index == 2 || index == 5 {
            1i64 << WARPEDMODEL_PREC_BITS
        } else {
            0
        };
        let original = i64::from(*param) - offset;
        let clamped = original.clamp(min_value, max_value);
        *param = ((round2_signed(clamped, WARP_PARAM_REDUCE_BITS) << WARP_PARAM_REDUCE_BITS)
            + offset) as i32;
    }
}

fn clamp_mv(block: &MvBlockContext, mv: MotionVector) -> MotionVector {
    let bw4 = block.bw4 as i32;
    let bh4 = block.bh4 as i32;
    let mi_row = block.mi_row as i32;
    let mi_col = block.mi_col as i32;
    let mi_rows = block.mi_rows as i32;
    let mi_cols = block.mi_cols as i32;

    let row_low = -(mi_row + bh4) * MI_SIZE * 8 - MV_BORDER;
    let row_high = (mi_rows - mi_row) * MI_SIZE * 8 + MV_BORDER;
    let col_low = -(mi_col + bw4) * MI_SIZE * 8 - MV_BORDER;
    let col_high = (mi_cols - mi_col) * MI_SIZE * 8 + MV_BORDER;

    MotionVector {
        row: mv.row.max(row_low).min(row_high),
        col: mv.col.max(col_low).min(col_high),
    }
}

#[cfg(test)]
mod bank_tests;
#[cfg(test)]
mod global_motion_tests;
#[cfg(test)]
pub(crate) mod neighbour_state_tests;
#[cfg(test)]
mod tests;
