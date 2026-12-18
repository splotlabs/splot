// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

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

mod derived;
mod extra_search;
mod neighbour_grid;
mod temporal;
mod warp_bank;
use derived::{CompoundScanState, DerivedMvState};
use extra_search::{compound_extra_search, extra_search};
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct RelativeProbe {
    delta_row: i32,
    delta_col: i32,
}

impl RelativeProbe {
    const fn new(delta_row: i32, delta_col: i32) -> Self {
        Self {
            delta_row,
            delta_col,
        }
    }

    fn adjusted_target(self, block: &MvBlockContext) -> (i32, i32, i32) {
        (
            block.mi_row as i32 + self.delta_row,
            block.mi_col as i32 + self.delta_col,
            self.delta_col,
        )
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

/// The leaf under `probe`. A far-column probe gives none when its leaf also covers the column next to the block.
#[expect(clippy::inline_always)]
#[inline(always)]
fn probed_leaf<'g>(
    grid: &'g NeighbourMvGrid,
    block: &MvBlockContext,
    origin: Option<usize>,
    probe: RelativeProbe,
    far: bool,
) -> Option<&'g LeafRecord> {
    let (row, col, _) = probe.adjusted_target(block);
    let leaf = grid.probe_at(origin, (row, col), (probe.delta_row, probe.delta_col))?;
    let left = (row, block.mi_col as i32 - 1);
    let beside = || grid.probe_at(origin, left, (probe.delta_row, -1));
    (!far || beside().is_some_and(|near| near.base_c != leaf.base_c)).then_some(leaf)
}

fn neighbour_matches_ref(cell: NeighbourFlags, ref_frame: i8) -> bool {
    cell.is_inter() && (cell.ref_frame0() == ref_frame || cell.ref_frame1() == Some(ref_frame))
}

fn mode_ctx_match_newmv(
    cell: NeighbourFlags,
    block: &MvBlockContext,
    tip_ref_pair: Option<(i8, i8)>,
) -> Option<bool> {
    if !cell.is_inter() {
        return None;
    }
    let Some(ref1) = block.ref_frame1 else {
        return if cell.ref_frame0() == block.ref_frame0 {
            Some(cell.newmv_for_list0())
        } else if cell.ref_frame1() == Some(block.ref_frame0) {
            Some(cell.newmv_for_list1())
        } else {
            None
        };
    };
    if cell.ref_frame0() == TIP_REF_FRAME
        && cell.ref_frame1().is_none()
        && tip_ref_pair == Some((block.ref_frame0, ref1))
    {
        Some(cell.newmv_for_list0())
    } else if cell.ref_frame0() == block.ref_frame0 && cell.ref_frame1() == Some(ref1) {
        Some(cell.newmv_for_list0() || cell.newmv_for_list1())
    } else {
        None
    }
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
pub(crate) fn new_mv_ctx_from_neighbours(
    block: &MvBlockContext,
    tip_ref_pair: Option<(i8, i8)>,
    neighbours: &BlockNeighbourContext,
) -> usize {
    let (mut found, mut newmv) = (0u32, false);
    for (index, &cell) in neighbours.immediate.iter().enumerate() {
        if let Some(is_newmv) = mode_ctx_match_newmv(cell, block, tip_ref_pair) {
            found |= 1 << index;
            newmv |= is_newmv;
        }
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

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MvStack {
    stack: FixedStack<(MotionVector, (i32, i32)), MAX_REF_MV_STACK_SIZE>,
    warp: Option<WarpParamStack>,
}

impl MvStack {
    #[inline]
    pub(crate) fn candidate(&self, idx: usize) -> MotionVector {
        self.stack.get(idx).map_or(MotionVector::ZERO, |e| e.0)
    }

    /// The candidates in stack order.
    pub fn candidates(&self) -> impl Iterator<Item = MotionVector> + '_ {
        self.stack.iter().map(|&(mv, _)| mv)
    }

    pub(crate) fn candidate_offsets(&self, idx: usize) -> (i32, i32) {
        self.stack.get(idx).map_or((0, 0), |e| e.1)
    }

    pub(crate) fn warp_candidate(&self, idx: usize) -> [i32; 6] {
        self.warp
            .as_ref()
            .and_then(|warp| warp.slots.get(idx).copied())
            .unwrap_or(IDENTITY_WARP_PARAMS)
    }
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CompoundMvCandidate {
    pub(crate) mvs: [MotionVector; 2],
    pub(crate) cwp_weight: i16,
}

impl Default for CompoundMvCandidate {
    fn default() -> Self {
        Self {
            mvs: [MotionVector::ZERO; 2],
            cwp_weight: CWP_EQUAL,
        }
    }
}

pub(crate) struct CompoundMvStack {
    stack: FixedStack<CompoundMvCandidate, MAX_REF_MV_STACK_SIZE>,
}

impl CompoundMvStack {
    #[cfg(test)]
    pub(crate) fn from_candidates(stack: Vec<CompoundMvCandidate>) -> Self {
        Self {
            stack: FixedStack::from_entries(stack),
        }
    }

    #[inline]
    pub(crate) fn candidate(&self, idx: usize) -> CompoundMvCandidate {
        self.stack.get(idx).copied().unwrap_or_default()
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
    starts: [usize; BANK_REFS_PER_FRAME as usize],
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
            starts: [0; BANK_REFS_PER_FRAME as usize],
            sb_hits: 0,
            remain_hits: 0,
            unit_hits: 0,
            current_sb: None,
        }
    }

    pub(crate) fn reset(&mut self) {
        self.sizes.fill(0);
        self.starts.fill(0);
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
        (self.sb_hits, self.remain_hits, self.unit_hits) = (0, 0, 0);
        if new_sb_row {
            self.sizes.fill(0);
            self.starts.fill(0);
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
        bank_ring_update(
            &mut self.entries[list],
            &mut self.sizes[list],
            &mut self.starts[list],
            entry,
            |c| c.key == entry.key && c.mv0 == entry.mv0 && c.mv1 == entry.mv1,
        );
    }

    fn fill_entries<E>(
        &self,
        block: &MvBlockContext,
        entries: &mut FixedStack<E, MAX_REF_MV_STACK_SIZE>,
        (max_ref_mv_count, prune_count): (usize, &mut usize),
        mut matches: impl FnMut(&E, RefMvBankEntry) -> bool,
        mut in_frame: impl FnMut(RefMvBankEntry) -> bool,
        mut build: impl FnMut(RefMvBankEntry) -> E,
    ) {
        let list = Self::list_index(block.ref_frame0, block.ref_frame1);
        let key = Self::bank_key(block.ref_frame0, block.ref_frame1);
        let count = self.sizes[list];
        let start = self.starts[list];
        for i in (0..count).rev() {
            if entries.len() >= max_ref_mv_count {
                return;
            }
            let candidate = self.entries[list][(start + i) % REF_MV_BANK_SIZE];
            if candidate.key != key {
                continue;
            }
            let mut duplicate = false;
            if *prune_count < MAX_PR_NUM {
                for entry in entries.iter() {
                    *prune_count += 1;
                    if matches(entry, candidate) {
                        duplicate = true;
                        break;
                    }
                }
            }
            if duplicate || !in_frame(candidate) {
                continue;
            }
            if !entries.try_push(build(candidate)) {
                return;
            }
        }
    }

    fn fill(
        &self,
        block: &MvBlockContext,
        entries: &mut FixedStack<MvStackEntry, MAX_REF_MV_STACK_SIZE>,
        max_ref_mv_count: usize,
        prune_count: &mut usize,
    ) {
        self.fill_entries(
            block,
            entries,
            (max_ref_mv_count, prune_count),
            |entry, cand| entry.mv == cand.mv0,
            |cand| mv_in_frame_bounds(block, cand.mv0),
            |cand| MvStackEntry {
                mv: cand.mv0,
                weight: 0,
                offsets: (0, 0),
            },
        );
    }

    #[inline]
    pub fn intrabc_candidates(&self) -> FixedStack<MotionVector, REF_MV_BANK_SIZE> {
        let list = Self::list_index(INTRABC_REF_FRAME, None);
        let key = Self::bank_key(INTRABC_REF_FRAME, None);
        let count = self.sizes[list];
        let start = self.starts[list];
        let mut candidates = FixedStack::new();
        for i in (0..count).rev() {
            let candidate = self.entries[list][(start + i) % REF_MV_BANK_SIZE];
            if candidate.key != key {
                continue;
            }
            if !candidates.try_push(candidate.mv0) {
                break;
            }
        }
        candidates
    }

    fn fill_compound(
        &self,
        block: &MvBlockContext,
        entries: &mut FixedStack<CompoundMvStackEntry, MAX_REF_MV_STACK_SIZE>,
        max_ref_mv_count: usize,
        prune_count: &mut usize,
    ) {
        self.fill_entries(
            block,
            entries,
            (max_ref_mv_count, prune_count),
            |entry, cand| entry.candidate.mvs == [cand.mv0, cand.mv1],
            |cand| mv_in_frame_bounds(block, cand.mv0) && mv_in_frame_bounds(block, cand.mv1),
            |cand| CompoundMvStackEntry {
                candidate: CompoundMvCandidate {
                    mvs: [cand.mv0, cand.mv1],
                    cwp_weight: cand.cwp_weight,
                },
                weight: 0,
            },
        );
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

fn bank_ring_update<T: Copy>(
    entries: &mut [T],
    size: &mut usize,
    start: &mut usize,
    entry: T,
    matches: impl Fn(&T) -> bool,
) {
    let (cap, count) = (entries.len(), *size);
    if let Some(found) = (0..count).find(|&i| matches(&entries[(*start + i) % cap])) {
        let kept = entries[(*start + found) % cap];
        for i in found..count - 1 {
            entries[(*start + i) % cap] = entries[(*start + i + 1) % cap];
        }
        entries[(*start + count - 1) % cap] = kept;
    } else if count < cap {
        entries[(*start + count) % cap] = entry;
        *size = count + 1;
    } else {
        entries[*start] = entry;
        *start = (*start + 1) % cap;
    }
}

#[expect(clippy::too_many_arguments)]
#[cfg(test)]
pub(crate) fn find_mv_stack(
    grid: &NeighbourMvGrid,
    block: &MvBlockContext,
    global_mv: MotionVector,
    bank: Option<(&RefMvBank, usize)>,
    warp_bank: &WarpParamBank,
    derive_wrl: bool,
    drl_reorder: DrlReorder,
    use_temporal_first: bool,
) -> MvStack {
    find_mv_stack_with_temporal(
        grid,
        block,
        global_mv,
        IDENTITY_WARP_PARAMS,
        bank,
        warp_bank,
        derive_wrl,
        drl_reorder,
        None,
        None,
        use_temporal_first,
    )
}

#[expect(clippy::too_many_arguments)]
#[cfg(test)]
pub(crate) fn find_mv_stack_with_temporal(
    grid: &NeighbourMvGrid,
    block: &MvBlockContext,
    global_mv: MotionVector,
    global_warp_params: [i32; 6],
    bank: Option<(&RefMvBank, usize)>,
    warp_bank: &WarpParamBank,
    derive_wrl: bool,
    drl_reorder: DrlReorder,
    temporal: Option<&TemporalMvContext>,
    order_hints: Option<OrderHintMvContext<'_>>,
    use_temporal_first: bool,
) -> MvStack {
    let temporal_view = temporal.map(TemporalMvContext::view);
    find_mv_stack_upto(
        grid,
        block,
        global_mv,
        global_warp_params,
        bank,
        warp_bank,
        derive_wrl,
        drl_reorder,
        temporal_view.as_ref(),
        order_hints,
        use_temporal_first,
        ALL_CANDIDATES,
    )
}

#[inline]
fn scan_spatial_stages<S>(
    grid: &NeighbourMvGrid,
    block: &MvBlockContext,
    (drl_reorder, need, force_scan): (DrlReorder, usize, bool),
    state: &mut S,
    mut on_stage1: impl FnMut(&mut S),
    mut len: impl FnMut(&S) -> usize,
    mut on_probe: impl FnMut(&mut S, RelativeProbe, &LeafRecord),
) -> usize {
    let (rows, cols, enabled) = mv_stack_spatial_probes(block);
    let origin = grid.probe_origin(block);
    let mut num_nearest = usize::MAX;
    for (stage, span) in [0..6, 6..7, 7..9].into_iter().enumerate() {
        if stage == 1 {
            on_stage1(state);
        }
        if stage == 2 {
            num_nearest = len(state);
        }
        let constrained = stage == 1 && drl_reorder == DrlReorder::Constraint;
        if stage != 0 && !(len(state) <= need || force_scan) && !constrained {
            break;
        }
        for (i, (&row, &col)) in span.clone().zip(rows[span.clone()].iter().zip(&cols[span])) {
            let probe = RelativeProbe::new(row, col);
            if enabled >> i & 1 != 0
                && let Some(leaf) = probed_leaf(grid, block, origin, probe, stage == 2)
            {
                on_probe(state, probe, leaf);
            }
        }
    }
    num_nearest.min(len(state))
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn find_mv_stack_upto(
    grid: &NeighbourMvGrid,
    block: &MvBlockContext,
    global_mv: MotionVector,
    global_warp_params: [i32; 6],
    bank: Option<(&RefMvBank, usize)>,
    warp_bank: &WarpParamBank,
    derive_wrl: bool,
    drl_reorder: DrlReorder,
    temporal: Option<&TemporalMvView<'_>>,
    order_hints: Option<OrderHintMvContext<'_>>,
    use_temporal_first: bool,
    need: usize,
) -> MvStack {
    let mut state = (
        FixedStack::new(),
        0usize,
        DerivedMvState::new(temporal, order_hints, global_mv),
        derive_wrl.then(WarpParamStack::new),
    );
    if let Some(warp) = state.3.as_mut() {
        generate_points_from_corners(grid, block, warp);
    }
    if use_temporal_first {
        scan_temporal_mv_stack(grid, block, temporal, &mut state.0, &mut state.1);
    }
    let num_nearest = scan_spatial_stages(
        grid,
        block,
        (drl_reorder, need, derive_wrl),
        &mut state,
        |s| {
            if !use_temporal_first {
                scan_temporal_mv_stack(grid, block, temporal, &mut s.0, &mut s.1);
            }
        },
        |s| s.0.len(),
        |s, probe, leaf| {
            scan_mv_stack_probe(
                grid,
                block,
                probe,
                leaf,
                &mut s.0,
                &mut s.1,
                &mut s.2,
                s.3.as_mut(),
            );
        },
    );
    let (mut entries, mut prune_count, mut derived, mut warp) = state;
    reorder_drl_front(
        &mut entries,
        num_nearest,
        drl_reorder,
        use_temporal_first,
        |entry| entry.weight,
    );
    if entries.len() <= need {
        let max_ref_mv_count = bank
            .map_or(MAX_REF_MV_STACK_SIZE, |(_, count)| count)
            .min(need.saturating_add(1));
        if let Some((bank, _)) = bank {
            bank.fill(block, &mut entries, max_ref_mv_count, &mut prune_count);
        }
        derived.fill(block, &mut entries, max_ref_mv_count, &mut prune_count);
        if entries.len() <= need {
            extra_search(block, global_mv, &mut entries, &mut prune_count);
        }
    }
    if let Some(warp) = warp.as_mut() {
        warp_bank.fill(block.ref_frame0, warp);
        warp.insert(global_warp_params);
        warp.insert(IDENTITY_WARP_PARAMS);
        warp.insert(IDENTITY_WARP_PARAMS);
    }
    let stack = FixedStack::from_entries(
        entries
            .iter()
            .take(need.saturating_add(1))
            .map(|entry| (clamp_mv(block, entry.mv), entry.offsets)),
    );
    MvStack { stack, warp }
}

#[cfg(test)]
pub(crate) fn find_compound_mv_stack_with_temporal(
    grid: &NeighbourMvGrid,
    block: &MvBlockContext,
    global_mvs: [MotionVector; 2],
    bank: Option<(&RefMvBank, usize)>,
    drl_reorder: DrlReorder,
    temporal: Option<&TemporalMvContext>,
) -> CompoundMvStack {
    let temporal_view = temporal.map(TemporalMvContext::view);
    find_compound_mv_stack_upto(
        grid,
        block,
        global_mvs,
        bank,
        drl_reorder,
        temporal_view.as_ref(),
        ALL_CANDIDATES,
    )
}

pub(crate) fn find_compound_mv_stack_upto(
    grid: &NeighbourMvGrid,
    block: &MvBlockContext,
    global_mvs: [MotionVector; 2],
    bank: Option<(&RefMvBank, usize)>,
    drl_reorder: DrlReorder,
    temporal: Option<&TemporalMvView<'_>>,
    need: usize,
) -> CompoundMvStack {
    let mut state = CompoundScanState::new(global_mvs);
    let num_nearest = scan_spatial_stages(
        grid,
        block,
        (drl_reorder, need, false),
        &mut state,
        |s| scan_compound_temporal_mv_stack(grid, block, temporal, s),
        |s| s.entries.len(),
        |s, probe, leaf| scan_compound_mv_stack_probe(grid, block, probe, leaf, temporal, s),
    );
    reorder_drl_front(
        &mut state.entries,
        num_nearest,
        drl_reorder,
        false,
        |entry| entry.weight,
    );
    if state.entries.len() <= need {
        let max_ref_mv_count = bank
            .map_or(MAX_REF_MV_STACK_SIZE, |(_, count)| count)
            .min(need.saturating_add(1));
        state.derived.fill(
            block,
            state.global_mvs,
            temporal,
            &mut state.entries,
            max_ref_mv_count,
            &mut state.prune_count,
        );
        if let Some((bank, _)) = bank {
            bank.fill_compound(
                block,
                &mut state.entries,
                max_ref_mv_count,
                &mut state.prune_count,
            );
        }
        if state.entries.len() <= need {
            compound_extra_search(
                block,
                global_mvs,
                &mut state.entries,
                &mut state.prune_count,
            );
        }
    }
    let stack =
        FixedStack::from_entries(state.entries.iter().take(need.saturating_add(1)).map(|e| {
            CompoundMvCandidate {
                mvs: e.candidate.mvs.map(|mv| clamp_mv(block, mv)),
                cwp_weight: e.candidate.cwp_weight,
            }
        }));
    CompoundMvStack { stack }
}

#[derive(Clone, Copy, Debug, Default)]
struct CompoundMvStackEntry {
    candidate: CompoundMvCandidate,
    weight: u32,
}

fn reorder_drl_front<E>(
    entries: &mut FixedStack<E, MAX_REF_MV_STACK_SIZE>,
    num_nearest: usize,
    drl_reorder: DrlReorder,
    use_temporal_first: bool,
    weight_of: impl Fn(&E) -> u32,
) {
    let use_sort = match drl_reorder {
        DrlReorder::Always => true,
        DrlReorder::Constraint => !use_temporal_first && num_nearest >= 4,
        DrlReorder::Disabled => false,
    };
    if use_sort && num_nearest > 1 {
        let max_idx = entries
            .iter()
            .take(num_nearest)
            .enumerate()
            .max_by_key(|(idx, entry)| (weight_of(entry), core::cmp::Reverse(*idx)))
            .map_or(0, |(idx, _)| idx);
        if max_idx != 0 && max_idx < entries.len {
            entries.entries.swap(0, max_idx);
        }
    }
}

fn scan_compound_mv_stack_probe(
    grid: &NeighbourMvGrid,
    block: &MvBlockContext,
    probe: RelativeProbe,
    leaf: &LeafRecord,
    temporal: Option<&TemporalMvView<'_>>,
    state: &mut CompoundScanState,
) {
    let Some(ref_frame1) = block.ref_frame1 else {
        return;
    };
    let (row, col, delta_col) = probe.adjusted_target(block);
    let flags = leaf.flags;
    if !flags.is_inter() {
        return;
    }
    let (ref0, ref1) = (flags.ref_frame0(), flags.ref_frame1());
    let zero_weight = (probe.delta_row == -1 && delta_col == -1) || delta_col < -1;
    let weight = u32::from(!zero_weight);
    let candidate = if ref0 == block.ref_frame0 && ref1 == Some(ref_frame1) {
        CompoundMvCandidate {
            mvs: core::array::from_fn(|list| {
                if grid.is_global_mv(leaf, list) {
                    state.global_mvs[list]
                } else {
                    grid.sub_mv(leaf, list, (row, col))
                }
            }),
            cwp_weight: leaf.cwp_weight(),
        }
    } else if ref0 == TIP_REF_FRAME {
        let Some(temporal) = temporal else {
            return;
        };
        let Some(tip_refs) = temporal.tip_references() else {
            return;
        };
        if ref1.is_some()
            || (tip_refs.past_ref, tip_refs.future_ref) != (block.ref_frame0, ref_frame1)
        {
            return;
        }
        let Some(mvs) = grid
            .get(row, col)
            .and_then(|cell| temporal.tip_spatial_mvs(grid, block, probe, &cell))
        else {
            return;
        };
        CompoundMvCandidate {
            mvs,
            cwp_weight: CWP_EQUAL,
        }
    } else {
        let sub_mvs = grid.sub_mvs(leaf, (row, col));
        state.derived.add_spatial(
            block,
            [Some((ref0, sub_mvs[0])), ref1.map(|r| (r, sub_mvs[1]))],
            [grid.is_global_mv(leaf, 0), grid.is_global_mv(leaf, 1)],
            state.global_mvs,
            temporal,
        );
        return;
    };
    insert_compound_mv_stack_entry(
        &mut state.entries,
        &mut state.prune_count,
        candidate,
        weight,
    );
}

fn temporal_sample_coords(
    grid: &NeighbourMvGrid,
    block: &MvBlockContext,
) -> [Option<(usize, usize)>; 2] {
    let (row_end, col_end) = (block.bh4.min(16), block.bw4.min(16));
    let (step_h4, step_w4) = (
        if block.bh4 >= 16 { 4 } else { 2 },
        if block.bw4 >= 16 { 4 } else { 2 },
    );
    [
        (row_end >= step_h4 && col_end >= step_w4).then(|| (row_end - step_h4, col_end - step_w4)),
        (row_end >= 3 * step_h4 || col_end >= 3 * step_w4).then_some((row_end >> 1, col_end >> 1)),
    ]
    .map(|pos| {
        pos.map(|(dr, dc)| {
            (
                block.mi_row.saturating_add(dr),
                block.mi_col.saturating_add(dc),
            )
        })
        .filter(|&(r, c)| grid.is_inside(r, c))
    })
}

fn scan_compound_temporal_mv_stack(
    grid: &NeighbourMvGrid,
    block: &MvBlockContext,
    temporal: Option<&TemporalMvView<'_>>,
    state: &mut CompoundScanState,
) {
    let (Some(temporal), Some(ref_frame1)) = (temporal, block.ref_frame1) else {
        return;
    };
    for (mv_row, mv_col) in temporal_sample_coords(grid, block).into_iter().flatten() {
        let (Some(mv0), Some(mv1)) = (
            temporal.motion_field_mv(block.ref_frame0, mv_row >> 1, mv_col >> 1),
            temporal.motion_field_mv(ref_frame1, mv_row >> 1, mv_col >> 1),
        ) else {
            continue;
        };
        let cand = CompoundMvCandidate {
            mvs: [mv0, mv1],
            cwp_weight: CWP_EQUAL,
        };
        if insert_compound_mv_stack_entry(&mut state.entries, &mut state.prune_count, cand, 1)
            == StackInsert::Inserted
        {
            break;
        }
    }
}

#[inline]
fn insert_stack_entry<E, const SKIP_WHEN_FULL: bool>(
    entries: &mut FixedStack<E, MAX_REF_MV_STACK_SIZE>,
    prune_count: &mut usize,
    entry: E,
    mut matches: impl FnMut(&E) -> bool,
    mut add_weight: impl FnMut(&mut E),
) -> StackInsert {
    if SKIP_WHEN_FULL && entries.len() >= MAX_REF_MV_STACK_SIZE {
        return StackInsert::Skipped;
    }
    if *prune_count < MAX_PR_NUM {
        for cur in entries.iter_mut() {
            *prune_count += 1;
            if matches(cur) {
                add_weight(cur);
                return StackInsert::Updated;
            }
        }
    }
    if entries.try_push(entry) {
        StackInsert::Inserted
    } else {
        StackInsert::Skipped
    }
}

fn insert_compound_mv_stack_entry(
    entries: &mut FixedStack<CompoundMvStackEntry, MAX_REF_MV_STACK_SIZE>,
    prune_count: &mut usize,
    candidate: CompoundMvCandidate,
    weight: u32,
) -> StackInsert {
    insert_stack_entry::<_, true>(
        entries,
        prune_count,
        CompoundMvStackEntry { candidate, weight },
        |e| e.candidate.mvs == candidate.mvs,
        |e| e.weight = e.weight.saturating_add(weight),
    )
}

#[derive(Clone, Copy, Debug, Default)]
struct MvStackEntry {
    mv: MotionVector,
    weight: u32,
    offsets: (i32, i32),
}

#[expect(clippy::inline_always, clippy::too_many_arguments)]
#[inline(always)]
fn scan_mv_stack_probe(
    grid: &NeighbourMvGrid,
    block: &MvBlockContext,
    probe: RelativeProbe,
    leaf: &LeafRecord,
    entries: &mut FixedStack<MvStackEntry, MAX_REF_MV_STACK_SIZE>,
    prune_count: &mut usize,
    derived: &mut DerivedMvState<'_>,
    warp: Option<&mut WarpParamStack>,
) {
    let (row, col, adjusted_delta_col) = probe.adjusted_target(block);
    let flags = leaf.flags;
    if let Some(warp) = warp {
        warp.insert_neighbour(block.ref_frame0, grid, leaf);
    }

    if entries.len() >= MAX_REF_MV_STACK_SIZE {
        return;
    }

    let zero_weight =
        (probe.delta_row == -1 && adjusted_delta_col == -1) || adjusted_delta_col < -1;
    let weight = u32::from(!zero_weight);
    let offsets = (probe.delta_row, adjusted_delta_col);
    if flags.ref_frame0() == TIP_REF_FRAME
        && flags.ref_frame1().is_none()
        && block.ref_frame0 != TIP_REF_FRAME
    {
        scan_tip_spatial_probe(grid, block, probe, entries, prune_count, derived, weight);
    }
    let lists = if flags.ref_frame1().is_some() { 2 } else { 1 };
    for list in 0..lists {
        let candidate_ref = flags.list_ref_frame(list);
        if candidate_ref == block.ref_frame0 {
            let candidate_mv = if grid.is_global_mv(leaf, list) {
                derived.global_mv()
            } else {
                grid.sub_mv(leaf, list, (row, col))
            };
            insert_mv_stack_entry(entries, prune_count, candidate_mv, weight, offsets);
        } else if candidate_ref >= 0 && candidate_ref != TIP_REF_FRAME {
            let sub_mv = grid.sub_mv(leaf, list, (row, col));
            derived.add_spatial(block, candidate_ref, sub_mv, flags, || {
                grid.sub_mvs(leaf, (row, col))
            });
        }
    }
}

#[inline(never)]
fn scan_tip_spatial_probe(
    grid: &NeighbourMvGrid,
    block: &MvBlockContext,
    probe: RelativeProbe,
    entries: &mut FixedStack<MvStackEntry, MAX_REF_MV_STACK_SIZE>,
    prune_count: &mut usize,
    derived: &mut DerivedMvState<'_>,
    weight: u32,
) {
    let (row, col, adjusted_delta_col) = probe.adjusted_target(block);
    let Some(cell) = grid.get(row, col) else {
        return;
    };
    let offsets = (probe.delta_row, adjusted_delta_col);
    if let Some(temporal) = derived.temporal()
        && let Some(candidates) = temporal.tip_spatial_single_candidates(grid, block, probe, &cell)
    {
        for (candidate_ref, candidate_mv) in candidates {
            if candidate_ref == block.ref_frame0 {
                insert_mv_stack_entry(entries, prune_count, candidate_mv, weight, offsets);
            } else {
                derived.add_spatial(block, candidate_ref, candidate_mv, cell.flags, || {
                    [cell.motion.sub_mv, cell.motion.sub_mv1]
                });
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StackInsert {
    Inserted,
    Updated,
    Skipped,
}

fn insert_mv_stack_entry(
    entries: &mut FixedStack<MvStackEntry, MAX_REF_MV_STACK_SIZE>,
    prune_count: &mut usize,
    mv: MotionVector,
    weight: u32,
    offsets: (i32, i32),
) -> StackInsert {
    insert_stack_entry::<_, false>(
        entries,
        prune_count,
        MvStackEntry {
            mv,
            weight,
            offsets,
        },
        |e| e.mv == mv,
        |e| e.weight = e.weight.saturating_add(weight),
    )
}

fn scan_temporal_mv_stack(
    grid: &NeighbourMvGrid,
    block: &MvBlockContext,
    temporal: Option<&TemporalMvView<'_>>,
    entries: &mut FixedStack<MvStackEntry, MAX_REF_MV_STACK_SIZE>,
    prune_count: &mut usize,
) {
    let Some(temporal) = temporal.filter(|_| block.ref_frame1.is_none()) else {
        return;
    };
    let Some(weight) = temporal.single_ref_weight(block.ref_frame0) else {
        return;
    };
    for (mv_row, mv_col) in temporal_sample_coords(grid, block).into_iter().flatten() {
        if entries.len() >= MAX_REF_MV_STACK_SIZE {
            return;
        }
        if let Some(mv) = temporal.motion_field_mv(block.ref_frame0, mv_row >> 1, mv_col >> 1)
            && insert_mv_stack_entry(entries, prune_count, mv, weight, (0, 0))
                == StackInsert::Inserted
        {
            break;
        }
    }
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
    let (row, col) = projected_warp_mv(params, pos_col * 4, pos_row * 4);
    clip_and_clamp_projected_mv(
        block,
        round_warp_projection(row),
        round_warp_projection(col),
    )
}

fn clip_and_clamp_projected_mv(block: &MvBlockContext, row: i64, col: i64) -> MotionVector {
    let bound = (1 << 16) - 1;
    clamp_mv(
        block,
        MotionVector {
            row: row.clamp(-bound, bound) as i32,
            col: col.clamp(-bound, bound) as i32,
        },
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
