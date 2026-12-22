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
    ModeContext {
        new_mv_context: new_mv_ctx_from_neighbours(block, tip_ref_pair, &neighbours),
        ..warp_ctx_from_neighbours(grid, block, &neighbours)
    }
}

#[expect(clippy::inline_always, reason = "runs for each inter block")]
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

#[expect(clippy::inline_always, reason = "runs for each inter block")]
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
        if neighbour_matches_ref(cell, block.ref_frame0) {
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

    #[inline]
    fn cells(&self) -> &[NeighbourFlags] {
        &self.cells[..self.cell_count.min(self.cells.len())]
    }
    #[inline]
    fn npos(&self) -> &[NeighbourFlags] {
        &self.npos_cells[..self.npos_count.min(self.npos_cells.len())]
    }
    #[inline]
    fn count_npos(&self, f: impl FnMut(&&NeighbourFlags) -> bool) -> usize {
        self.npos().iter().filter(f).count()
    }

    pub fn is_inter_ctx(&self) -> usize {
        let intra = |n: usize| self.cell_count > n && !self.cells[n].is_inter();
        match (self.cell_count, intra(0), intra(1)) {
            (2, true, true) => 3,
            (2, first, second) => usize::from(first || second),
            (_, first, _) => 2 * usize::from(first),
        }
    }

    pub fn skip_mode_ctx(&self) -> usize {
        usize::from(self.cells[0].skip_mode()) + usize::from(self.cells[1].skip_mode())
    }

    pub fn skip_ctx(&self) -> usize {
        usize::from(self.cells[0].skip()) + usize::from(self.cells[1].skip())
    }

    /// The § 8.3.2 `count_refs` of references `0..7`, one per nibble.
    #[inline]
    pub fn ref_counts(&self) -> u32 {
        let mut ref_counts = 0u32;
        for cell in self.cells().iter().filter(|c| c.is_inter()) {
            for r in [cell.ref_frame0(), cell.ref_frame1().unwrap_or(-1)] {
                if (r as u8 as usize) < Self::MAX_NEIGHBOUR_REFS {
                    ref_counts += 1 << (4 * r as u8);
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
        for cell in self.cells() {
            let r0 = cell.ref_frame0();
            if r0 < 0 {
                continue;
            }
            if r0 == TIP_REF_FRAME {
                return tip_ref_pair.map_or(default, |(a, b)| (a.min(b), a.max(b)));
            }
            if let Some(r1) = cell.ref_frame1().filter(|&r| r >= 0) {
                return (r0, r1);
            }
            break;
        }
        default
    }

    pub fn tip_mode_ctx(&self) -> usize {
        self.cells()
            .iter()
            .filter(|c| c.ref_frame0() == TIP_REF_FRAME)
            .count()
    }

    /// The § 8.3.2 comp-mode context; `backward`r` says whether logical reference `r` lies after the current frame.
    #[inline]
    pub fn comp_mode_ctx(&self, backward: &[bool]) -> usize {
        let is_bwd = |c| is_backward_ref_frame(c, backward);
        match self.cells() {
            [] => 1,
            [c] if c.ref_frame1().is_some() => 3,
            [c] => usize::from(is_bwd(*c)),
            [a, b, ..] => match (a.ref_frame1().is_some(), b.ref_frame1().is_some()) {
                (false, false) => usize::from(is_bwd(*a) ^ is_bwd(*b)),
                (false, true) => 2 + usize::from(is_bwd(*a) || !a.is_inter()),
                (true, false) => 2 + usize::from(is_bwd(*b) || !b.is_inter()),
                (true, true) => 4,
            },
        }
    }

    pub(crate) fn compound_group_idx_ctx(
        &self,
        equal_ref_distance: bool,
        furthest_future_ref: Option<i8>,
    ) -> usize {
        let one = |i: usize| {
            self.cells().get(i).filter(|c| c.is_inter()).map_or(0, |c| {
                if c.ref_frame1().is_some() {
                    usize::from(c.masked_compound())
                } else {
                    2 * usize::from(Some(c.ref_frame0()) == furthest_future_ref)
                }
            })
        };
        let (c0, c1) = (one(0), one(1));
        c0 + c1 + usize::from(c0 != 0 && c1 != 0) + usize::from(equal_ref_distance) * 6
    }

    #[inline]
    pub fn interp_filter_ctx(&self, ref_frame0: i8, ref_frame1_is_inter: bool) -> usize {
        let mut nf = [SWITCHABLE_FILTERS; 2];
        for (slot, cell) in self.npos().iter().enumerate() {
            if neighbour_matches_ref(*cell, ref_frame0) {
                nf[slot] = cell.interp_filter();
            }
        }
        let add = match nf {
            [a, b] if a == b || b == SWITCHABLE_FILTERS => a,
            [SWITCHABLE_FILTERS, b] => b,
            _ => SWITCHABLE_FILTERS,
        };
        usize::from(ref_frame1_is_inter) * INTER_FILTER_COMP_OFFSET + usize::from(add)
    }

    pub fn amvd_ctx(&self, ref_frame0: i8) -> usize {
        self.cells()
            .iter()
            .filter(|c| c.is_inter() && c.ref_frame0() == ref_frame0 && c.use_amvd())
            .count()
    }

    pub fn use_extend_warp_ctx(&self) -> usize {
        self.count_npos(|c| c.is_warp())
    }

    #[inline]
    pub fn use_local_warp_ctx(&self) -> usize {
        usize::from(self.npos().iter().any(|c| c.is_warp()))
            + self.count_npos(|c| c.is_local_warp())
    }

    /// The § 8.3.2 `use_intrabc` context.
    pub fn intrabc_ctx(&self) -> usize {
        self.count_npos(|c| c.ref_frame0() == INTRABC_REF_FRAME)
    }

    /// The § 8.3.2 `morph_pred` context.
    pub fn morph_pred_ctx(&self) -> usize {
        self.count_npos(|c| c.morph_pred())
    }

    pub(crate) fn most_probable_precision_ctx(&self) -> usize {
        self.count_npos(|c| c.use_most_probable_precision())
    }

    #[inline]
    pub(crate) fn pb_mv_precision_ctx(&self, frame_precision: u8) -> usize {
        usize::from(
            self.npos()
                .iter()
                .any(|c| c.mv_precision() < frame_precision),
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

#[expect(clippy::inline_always, reason = "runs for each inter block")]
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
        (WARPEDMODEL_PREC_BITS - 3, 1i64)
    } else {
        (WARPEDMODEL_PREC_BITS - 2, 2i64)
    };
    let c = |v| (round2_signed(v, shift) * scale).clamp(-0xffff, 0xffff) as i32;
    let mv = clamp_mv(
        block,
        MotionVector {
            row: c(row),
            col: c(col),
        },
    );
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
    params[0] = mv.col.checked_shl(WARPEDMODEL_PREC_BITS - 3)?;
    params[1] = mv.row.checked_shl(WARPEDMODEL_PREC_BITS - 3)?;
    Some(params)
}

const LEAST_SQUARES_SAMPLES_MAX: usize = 8;

pub(crate) fn find_warp_samples(
    grid: &NeighbourMvGrid,
    block: &MvBlockContext,
    target_ref: i8,
) -> FixedStack<[i32; 4], LEAST_SQUARES_SAMPLES_MAX> {
    let mut samples = FixedStack::new();
    let (mi_row, mi_col) = (block.mi_row as i32, block.mi_col as i32);
    let (w4, h4) = (block.bw4 as i32, block.bh4 as i32);
    let (mi_rows, mi_cols) = (block.mi_rows as i32, block.mi_cols as i32);
    let add_sample = |samples: &mut FixedStack<[i32; 4], LEAST_SQUARES_SAMPLES_MAX>, dr, dc| {
        let Some(cell) = (samples.len() < LEAST_SQUARES_SAMPLES_MAX)
            .then(|| grid.get(mi_row + dr, mi_col + dc))
            .flatten()
        else {
            return;
        };
        let lists = [
            (cell.flags.ref_frame0() == target_ref && cell.flags.is_inter())
                .then_some(cell.motion.mv),
            (cell.flags.ref_frame1() == Some(target_ref)).then_some(cell.motion.mv1),
        ];
        for mv in lists.into_iter().flatten() {
            let my = (cell.motion.base_r * 4 + u32::from(cell.motion.bh4) * 2) as i32 - 1;
            let mx = (cell.motion.base_c * 4 + u32::from(cell.motion.bw4) * 2) as i32 - 1;
            if !samples.try_push([my * 8, mx * 8, my * 8 + mv.row, mx * 8 + mv.col]) {
                return;
            }
        }
    };
    let above_stored = |dc: i32| -> bool {
        let col = mi_col + dc;
        if mi_row < 1 || col < 0 || col >= mi_cols {
            return false;
        }
        if (mi_row & (block.sb_h4 as i32 - 1)) != 0 || col % 2 == 0 {
            return true;
        }
        grid.get(mi_row - 1, col).is_none_or(|c| c.motion.bw4 != 1) && col + 1 < mi_cols
    };
    let (mut do_tl, mut do_tr) = (true, true);
    if mi_row > 0 {
        let mut i = grid
            .get(mi_row - 1, mi_col)
            .map_or(0, |c| c.motion.base_c as i32 - mi_col);
        do_tl &= i >= 0;
        let limit = w4.min(mi_cols - mi_col);
        while i < limit {
            let step = grid
                .get(mi_row - 1, mi_col + i)
                .map_or(1, |c| (c.motion.bw4 as i32).max(1));
            if above_stored(i) {
                add_sample(&mut samples, -1, i);
            }
            i += step;
        }
        do_tr = i == w4 && i < mi_cols - mi_col;
    }
    if mi_col > 0 {
        let mut i = grid
            .get(mi_row, mi_col - 1)
            .map_or(0, |c| c.motion.base_r as i32 - mi_row);
        do_tl &= i >= 0;
        let limit = h4.min(mi_rows - mi_row);
        while i < limit {
            let step = grid
                .get(mi_row + i, mi_col - 1)
                .map_or(1, |c| (c.motion.bh4 as i32).max(1));
            add_sample(&mut samples, i, -1);
            i += step;
        }
    }
    if do_tl && above_stored(-1) {
        add_sample(&mut samples, -1, -1);
    }
    if do_tr && w4 <= 16 && above_stored(w4) {
        add_sample(&mut samples, -1, w4);
    }
    samples
}

const REF_MV_BANK_SIZE: usize = 4;
const BANK_REFS_PER_FRAME: i16 = 9;
const MAX_RMB_SB_HITS: u8 = 64;
const MAX_PR_NUM: usize = 16;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct RefMvBankEntry {
    key: i16,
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

#[derive(Clone, Default, PartialEq)]
pub struct RefMvBank {
    entries: [[RefMvBankEntry; REF_MV_BANK_SIZE]; BANK_REFS_PER_FRAME as usize],
    sizes: [u8; BANK_REFS_PER_FRAME as usize],
    sb_hits: u8,
    remain_hits: i32,
    unit_hits: u8,
    current_sb: Option<(usize, usize)>,
}

impl RefMvBank {
    pub fn new() -> Self {
        Self::default()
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

    fn bank_key(ref_frame0: i8, ref_frame1: Option<i8>) -> i16 {
        match ref_frame1 {
            Some(r1) => i16::from(ref_frame0) + (i16::from(r1) + 1) * BANK_REFS_PER_FRAME,
            None => i16::from(ref_frame0),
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
        (self.sb_hits, self.remain_hits, self.unit_hits) = (0, 0, 0);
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
        if self.sb_hits < MAX_RMB_SB_HITS {
            self.update_unit_budget(mi_row, mi_col, n4w, n4h, sb_size4);
        }
    }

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
        self.update(ref_frame0, ref_frame1, mv, mv1, cwp_weight);
    }

    fn update(
        &mut self,
        ref_frame0: i8,
        ref_frame1: Option<i8>,
        mv: MotionVector,
        mv1: Option<MotionVector>,
        cwp_weight: i16,
    ) {
        self.sb_hits = self.sb_hits.saturating_add(1);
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
        let entries = self.entries[list][..usize::from(self.sizes[list])].iter();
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
    size: &mut u8,
    entry: &T,
    matches: impl Fn(&T) -> bool,
) {
    const { assert!(N > 0 && N <= u8::MAX as usize) };
    let mut found = N;
    for (index, kept) in entries.iter().enumerate().rev() {
        found = select_unpredictable(matches(kept), index, found);
    }
    let count = usize::from(*size);
    let is_new = found >= count;
    let newest = *select_unpredictable(is_new, entry, &entries[found.min(N - 1)]);
    let gap = select_unpredictable(is_new, count % N, found);
    let count = (count + usize::from(is_new)).min(N);
    *size = count as u8;
    for index in 0..N - 1 {
        entries[index] = entries[index + usize::from(index >= gap)];
    }
    entries[count - 1] = newest;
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

/// Resolves single-reference candidate vectors for both lists of an independent-DRL compound block from one spatial scan.
pub(crate) fn find_independent_list_candidates(
    grid: &NeighbourMvGrid,
    block: &MvBlockContext,
    refs: [i8; 2],
    global_mvs: [MotionVector; 2],
    bank: Option<(&RefMvBank, usize)>,
    drl_reorder: DrlReorder,
    temporal_first: [bool; 2],
    (temporal, order_hints): (Option<&TemporalMvView<'_>>, Option<OrderHintMvContext<'_>>),
    indices: [usize; 2],
) -> [MotionVector; 2] {
    let scan = SpatialScan::new(grid, block, temporal);
    core::array::from_fn(|list| {
        let single = MvBlockContext {
            ref_frame0: refs[list],
            ref_frame1: None,
            ..*block
        };
        let list_scan = scan.with_block(&single);
        find_candidates(
            &list_scan,
            &[global_mvs[list]],
            bank,
            (drl_reorder, temporal_first[list]),
            indices[list],
            || derived_singles(&list_scan, order_hints),
        )
        .candidate(indices[list])
    })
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
    let ref_pts: [[i64; 2]; 3] = core::array::from_fn(|n| {
        core::array::from_fn(|c| {
            (i64::from(pts[n][c]) << WARPEDMODEL_PREC_BITS)
                + (i64::from(mvs[n][c]) << GM_TRANS_ONLY_PREC_DIFF)
        })
    });
    if mvs.iter().all(|&mv| mv == mvs[0]) || ref_pts.iter().flatten().any(|&v| v < 0) {
        return;
    }
    let (wl2, hl2) = (
        (block.bw4 as u32 * 4).trailing_zeros(),
        (block.bh4 as u32 * 4).trailing_zeros(),
    );
    let [y0, x0] = pts[0];
    let raw = [
        (ref_pts[1][1] - ref_pts[0][1]) >> wl2,
        (ref_pts[2][1] - ref_pts[0][1]) >> hl2,
        (ref_pts[1][0] - ref_pts[0][0]) >> wl2,
        (ref_pts[2][0] - ref_pts[0][0]) >> hl2,
    ];
    let [Ok(m2), Ok(m3), Ok(m4), Ok(m5)] = raw.map(i32::try_from) else {
        return;
    };
    let mut wmmat = [0, 0, m2, m3, m4, m5];
    let wmmat0 = ref_pts[0][1] - i64::from(m2) * i64::from(x0) - i64::from(m3) * i64::from(y0);
    let wmmat1 = ref_pts[0][0] - i64::from(m4) * i64::from(x0) - i64::from(m5) * i64::from(y0);
    reduce_warp_model(&mut wmmat);
    let high = i64::from(WARPEDMODEL_TRANS_CLAMP - (1 << WARP_PARAM_REDUCE_BITS));
    let low = -i64::from(WARPEDMODEL_TRANS_CLAMP);
    wmmat[0] = wmmat0.clamp(low, high) as i32;
    wmmat[1] = wmmat1.clamp(low, high) as i32;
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
            let (row, col) =
                projected_warp_mv(grid.splat(leaf, 0)?, (mv_col + 1) * 4, (mv_row + 1) * 4);
            clamp_mv(block, rounded_warp_sub_mv(row, col))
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

pub(crate) fn reduce_warp_model(params: &mut [i32; 6]) {
    let max_v = (1i64 << (WARPEDMODEL_PREC_BITS - 1)) - (1i64 << WARP_PARAM_REDUCE_BITS);
    for (i, param) in params.iter_mut().enumerate().skip(2) {
        let off = if i == 2 || i == 5 {
            1i64 << WARPEDMODEL_PREC_BITS
        } else {
            0
        };
        let clamped = (i64::from(*param) - off).clamp(-max_v, max_v);
        *param = ((round2_signed(clamped, WARP_PARAM_REDUCE_BITS) << WARP_PARAM_REDUCE_BITS) + off)
            as i32;
    }
}

fn clamp_mv(block: &MvBlockContext, mv: MotionVector) -> MotionVector {
    let (r, c) = (block.mi_row as i32, block.mi_col as i32);
    let row_low = -(r + block.bh4 as i32) * MI_SIZE * 8 - MV_BORDER;
    let row_high = (block.mi_rows as i32 - r) * MI_SIZE * 8 + MV_BORDER;
    let col_low = -(c + block.bw4 as i32) * MI_SIZE * 8 - MV_BORDER;
    let col_high = (block.mi_cols as i32 - c) * MI_SIZE * 8 + MV_BORDER;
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
