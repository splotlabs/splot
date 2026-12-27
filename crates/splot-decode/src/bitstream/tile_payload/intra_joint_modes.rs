// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Tile-local AV2 § 5.20.5.3 intra neighbour state.

use std::collections::TryReserveError;
use std::num::NonZeroU32;
use std::ops::Range;
use std::sync::Arc;

use splot_core::symbol::Symbol;

use super::cdf::block_context::{IntraJointMode, IntraYMode, MrlSelection};
use crate::support::decode_buffers::SegmentIdCellPool;
use crate::support::reusable_scratch::{recycle_pooled_vec, take_pooled_vec};
use crate::tile::SbRowWindow;

pub const PALETTE_MAX_SIZE: usize = 8;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MiGrid<T> {
    origin_row: usize,
    origin_col: usize,
    rows: usize,
    cols: usize,
    window: SbRowWindow,
    readable: (usize, usize, usize),
    cells: Vec<T>,
}

impl<T: Copy + Default> MiGrid<T> {
    crate_getters! {
        fn empty() -> Self => Self { origin_row: 0, origin_col: 0, rows: 0, cols: 0, window: SbRowWindow::new(0, SbRowWindow::WHOLE_TILE_SB_H4), readable: (0, 0, 0), cells: Vec::new() };
        pub(crate) fn into_cells(self) -> Vec<T> => self.cells;
        pub(crate) fn window_violated(&self) -> bool => self.window.violated();
    }
    pub_getters! { "Moves the window down to the superblock row holding tile row `row`." fn enter_row(&mut self, row: usize) => { self.enter_block((row, self.origin_col)); }; }

    #[expect(clippy::inline_always, reason = "measured: per-block neighbour reads")]
    #[inline(always)]
    pub(crate) fn cell(&self, row: usize, col: usize) -> Option<T> {
        let (row, col) = (
            row.wrapping_sub(self.origin_row),
            col.wrapping_sub(self.origin_col),
        );
        if row >= self.rows || col >= self.cols {
            return None;
        }
        Some(
            self.plane_row(row)
                .map_or(T::default(), |pr| self.cells[pr * self.cols + col]),
        )
    }

    #[expect(clippy::inline_always, reason = "measured: per-block neighbour reads")]
    #[inline(always)]
    fn plane_row(&self, row: usize) -> Option<usize> {
        let (lo, hi, bias) = self.readable;
        if row.wrapping_sub(lo) < hi.wrapping_sub(lo) {
            return Some(row.wrapping_add(bias));
        }
        self.plane_row_outside_readable_rows(row)
    }

    #[cold]
    #[inline(never)]
    fn plane_row_outside_readable_rows(&self, row: usize) -> Option<usize> {
        self.window.plane_row(row)
    }

    #[inline(never)]
    pub(crate) fn record_block(
        &mut self,
        pos: (usize, usize),
        (n4w, n4h): (usize, usize),
        value: T,
    ) {
        let Some((r, c)) = self.enter_block(pos) else {
            return;
        };
        let (re, ce) = (
            r.saturating_add(n4h).min(self.rows),
            c.saturating_add(n4w).min(self.cols),
        );
        for row in r..re {
            if let Some(pr) = self.plane_row(row) {
                let s = pr * self.cols;
                crate::support::fill_mi_run(&mut self.cells[s + c..s + ce], value);
            }
        }
    }

    /// The window cells of tile row `row` in columns `cols`; `None` for a row above the window.
    fn span(&self, row: usize, cols: &Range<usize>) -> Option<Range<usize>> {
        let row = row
            .checked_sub(self.origin_row)
            .and_then(|r| self.window.plane_row(r))?;
        let local = |col: usize| col.saturating_sub(self.origin_col).min(self.cols);
        Some(row * self.cols + local(cols.start)..row * self.cols + local(cols.end))
    }

    #[inline]
    pub fn visit_cells(
        &mut self,
        rows: Range<usize>,
        cols: &Range<usize>,
        mut visit: impl FnMut(&mut [T]),
    ) {
        for row in rows {
            if let Some(span) = self.span(row, cols)
                && let Some(cells) = self.cells.get_mut(span)
            {
                visit(cells);
            }
        }
    }

    /// Copies the cells of `rows` x `cols` from `other`, a grid of the same tile in the same
    /// superblock row.
    pub fn copy_cells(&mut self, other: &Self, rows: Range<usize>, cols: &Range<usize>) {
        for row in rows {
            if let Some(span) = self.span(row, cols)
                && let Some(cells) = self.cells.get_mut(span.clone())
                && let Some(from) = other.cells.get(span)
            {
                cells.copy_from_slice(from);
            }
        }
    }

    #[expect(clippy::inline_always, reason = "measured: once per recorded block")]
    #[inline(always)]
    fn enter_block(&mut self, (r, c): (usize, usize)) -> Option<(usize, usize)> {
        let (r, c) = (
            r.checked_sub(self.origin_row)?,
            c.checked_sub(self.origin_col)?,
        );
        if r >= self.rows || c >= self.cols {
            return None;
        }
        if r >= self.readable.1 {
            self.enter_row_of(r);
        }
        Some((r, c))
    }

    #[cold]
    #[inline(never)]
    fn enter_row_of(&mut self, r: usize) {
        if let Some(slide) = self.window.enter(r) {
            slide.apply(&mut self.cells, self.cols, T::default());
        }
        self.readable = self.window.readable_rows();
    }
}

impl<T: Copy + Default> MiGrid<T> {
    fn new_for_tile<E>(
        (rr, cr): (Range<usize>, Range<usize>),
        sb_h4: usize,
        empty: impl FnOnce(usize, usize) -> E,
        overflow: impl FnOnce(&'static str, usize, usize) -> E,
        alloc: impl FnOnce(TryReserveError) -> E,
        take_cells: impl FnOnce(usize) -> Vec<T>,
        precheck: Result<(), E>,
    ) -> Result<Self, E> {
        let (rows, cols) = (
            rr.end.saturating_sub(rr.start),
            cr.end.saturating_sub(cr.start),
        );
        if rows == 0 || cols == 0 {
            return Err(empty(rows, cols));
        }
        precheck?;
        let window = SbRowWindow::new(rows, sb_h4);
        let len = window
            .plane_rows()
            .checked_mul(cols)
            .ok_or_else(|| overflow("mi_rows * mi_cols", rows, cols))?;
        let mut cells = take_cells(len);
        cells.clear();
        cells.try_reserve_exact(len).map_err(alloc)?;
        cells.resize(len, T::default());
        Ok(Self {
            origin_row: rr.start,
            origin_col: cr.start,
            rows,
            cols,
            window,
            readable: (0, 0, 0),
            cells,
        })
    }
}

macro_rules! mi_grid_new_for_tile {
    ($err:ident, $rows:expr, $cols:expr, $sb_h4:expr, $precheck:expr $(,)?) => {
        MiGrid::new_for_tile(
            ($rows, $cols),
            $sb_h4,
            |mi_rows, mi_cols| $err::EmptyDimensions { mi_rows, mi_cols },
            |operation, left, right| $err::ArithmeticOverflow {
                operation,
                left,
                right,
            },
            |source| $err::Allocation { source },
            take_pooled_vec,
            $precheck,
        )
    };
}

pub_structs! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct LumaPalette { size: u8, colors: [u16; PALETTE_MAX_SIZE] }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct IntraFacts {
        pub(super) palette: Option<NonZeroU32>, joint_mode: IntraJointMode,
        mode: Option<TileIntraYModeFacts>, bits: u8,
    }
    #[derive(Clone, Copy)]
    pub struct IntraNeighbours {
        joint: [IntraJointMode; 2], npos_any: u8, npos_both: u8, above_left_bits: [u8; 2],
    }
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct TileIntraFactsState { grid: MiGrid<CollocatedLuma> }
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct TileSegmentIdState { grid: MiGrid<u8>, predicted: MiGrid<u8> }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) struct TileIntraYModeFacts { pub(crate) y_mode: IntraYMode, pub(crate) angle_delta_y: i8 }
    #[derive(Clone, Debug, Default)]
    pub struct FrameSegmentIdMap {
        mi_rows: usize, mi_cols: usize, cells: Vec<u8>, cell_pool: Option<Arc<SegmentIdCellPool>>,
    }
}

const _: () = assert!(size_of::<IntraFacts>() == 8);

impl LumaPalette {
    pub_getters! {
        "Builds a 2 through 8 color palette from a `TilePaletteYSizeCdf` symbol."
        fn from_size_symbol(size_symbol: Symbol, colors: [u16; PALETTE_MAX_SIZE]) -> Self => Self { size: size_symbol.get() + 2, colors };
        "Number of active palette colors."
        const fn size(self) -> usize => self.size as usize;
    }
    crate_getters! { pub(crate) fn colors(self) -> [u16; PALETTE_MAX_SIZE] => self.colors; }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(u8)]
pub enum CollocatedLuma {
    #[default]
    Absent,
    IntraBc,
    Intra(IntraYMode, i8, bool),
}

impl IntraFacts {
    const SMOOTH: u8 = 1 << 1;
    const FSC: u8 = 1 << 2;
    const DIP: u8 = 1 << 3;
    const MRL: u8 = 1 << 4;
    const MRL_SECONDARY: u8 = 1 << 5;
    const ABSENT_BIT: u8 = 1 << 7;
    pub(crate) const NONE: Self = Self {
        palette: None,
        joint_mode: IntraJointMode::DC,
        mode: None,
        bits: 0,
    };
    pub(super) const ABSENT: Self = Self {
        bits: Self::ABSENT_BIT,
        ..Self::NONE
    };

    pub(crate) fn luma(
        joint_mode: IntraJointMode,
        y_mode: IntraYMode,
        angle_delta_y: i8,
        fsc_mode: u8,
        mrl: MrlSelection,
    ) -> Self {
        let f = |set: bool, bit: u8| if set { bit } else { 0 };
        Self {
            palette: None,
            joint_mode,
            mode: Some(TileIntraYModeFacts {
                y_mode,
                angle_delta_y,
            }),
            bits: f(y_mode.is_smooth(), Self::SMOOTH)
                | f(fsc_mode != 0, Self::FSC)
                | f(mrl.is_active(), Self::MRL)
                | f(mrl.is_secondary(), Self::MRL_SECONDARY),
        }
    }
    crate_getters! {
        #[must_use] pub(crate) const fn with_dip(self, use_dip: bool) -> Self => Self { bits: self.bits & !Self::DIP | if use_dip { Self::DIP } else { 0 }, ..self };
        pub(crate) fn collocated(self) -> CollocatedLuma => match self.mode { Some(m) => CollocatedLuma::Intra(m.y_mode, m.angle_delta_y, self.bits & Self::FSC != 0), None => CollocatedLuma::IntraBc };
    }
}

impl IntraNeighbours {
    #[expect(clippy::inline_always, reason = "measured: once per intra luma leaf")]
    #[inline(always)]
    pub(super) fn from_probes(probes: [IntraFacts; 4], above_in_row: bool) -> Self {
        let [lb, ar, lt, al] = probes;
        let (mut npos_any, mut npos_both, mut len) = (0, 0, 0);
        for (facts, in_row) in [
            (lb, true),
            (ar, above_in_row),
            (lt, true),
            (al, above_in_row),
        ] {
            if in_row && facts.bits & IntraFacts::ABSENT_BIT == 0 && len < 2 {
                npos_both = npos_any & facts.bits;
                npos_any |= facts.bits;
                len += 1;
            }
        }
        Self {
            joint: [lb.joint_mode, ar.joint_mode],
            npos_any,
            npos_both,
            above_left_bits: [al.bits, lt.bits],
        }
    }
    crate_getters! { const fn npos_sum(self, bit: u8) -> usize => (self.npos_any & bit != 0) as usize + (self.npos_both & bit != 0) as usize; }
    pub_getters! {
        "Left-bottom and above-right joint modes." const fn joint_modes(self) -> [IntraJointMode; 2] => self.joint;
        "Context for `y_mode_index`." const fn y_mode_index_ctx(self) -> usize => self.joint[0].is_directional() as usize + self.joint[1].is_directional() as usize;
        "Context for `fsc_mode`." const fn fsc_mode_ctx(self) -> usize => self.npos_sum(IntraFacts::FSC);
        "Context for `use_dip`." const fn use_dip_ctx(self) -> usize => self.npos_sum(IntraFacts::DIP);
        "Context for `mrl_index`." const fn mrl_index_ctx(self) -> usize => self.npos_sum(IntraFacts::MRL);
        "Context for `mrl_sec_index`." const fn mrl_sec_index_ctx(self) -> usize => self.npos_sum(IntraFacts::MRL_SECONDARY);
        "`(above, left)` smoothness of the luma neighbours." const fn smoothness(self) -> (bool, bool) => (self.above_left_bits[0] & IntraFacts::SMOOTH != 0, self.above_left_bits[1] & IntraFacts::SMOOTH != 0);
    }
}

impl TileIntraFactsState {
    pub fn new_for_tile(
        rows: Range<usize>,
        cols: Range<usize>,
        sb_size4: usize,
    ) -> Result<Self, TileIntraFactsStateError> {
        let pre = (sb_size4 != 0)
            .then_some(())
            .ok_or(TileIntraFactsStateError::EmptySuperblockSize);
        let grid = mi_grid_new_for_tile!(TileIntraFactsStateError, rows, cols, sb_size4, pre)?;
        Ok(Self { grid })
    }
    pub_getters! {
        "Whether the leaf at `(r, c)` uses FSC." fn uses_fsc_at(&self, r: usize, c: usize) -> bool => matches!(self.grid.cell(r, c), Some(CollocatedLuma::Intra(_, _, true)));
        "Backing MI grid." fn grid(&self) -> &MiGrid<CollocatedLuma> => &self.grid;
        "Mutable backing MI grid." fn grid_mut(&mut self) -> &mut MiGrid<CollocatedLuma> => &mut self.grid;
    }
    crate_getters! {
        pub(crate) fn disabled() -> Self => Self { grid: MiGrid::empty() };
        pub(crate) fn y_mode_facts_at(&self, r: usize, c: usize) -> Option<TileIntraYModeFacts> => match self.grid.cell(r, c)? {
            CollocatedLuma::Absent => None,
            CollocatedLuma::IntraBc => Some(TileIntraYModeFacts { y_mode: IntraYMode::Dc, angle_delta_y: 0 }),
            CollocatedLuma::Intra(y_mode, angle_delta_y, _) => Some(TileIntraYModeFacts { y_mode, angle_delta_y }),
        };
        pub(crate) fn window_violated(&self) -> bool => self.grid.window_violated();
        pub(crate) fn recycle(self) => recycle_pooled_vec(self.grid.into_cells());
    }
}

impl Drop for TileSegmentIdState {
    fn drop(&mut self) {
        recycle_pooled_vec(core::mem::take(&mut self.grid.cells));
        recycle_pooled_vec(core::mem::take(&mut self.predicted.cells));
    }
}

impl TileSegmentIdState {
    pub fn new_for_tile(
        mi_rows: Range<usize>,
        mi_cols: Range<usize>,
        prediction_rows: Option<usize>,
    ) -> Result<Self, TileSegmentIdStateError> {
        let new_grid = |height| {
            mi_grid_new_for_tile!(
                TileSegmentIdStateError,
                mi_rows.clone(),
                mi_cols.clone(),
                height,
                Ok(())
            )
        };
        let grid = new_grid(SbRowWindow::WHOLE_TILE_SB_H4)?;
        let predicted = match prediction_rows {
            Some(height) => new_grid(height)?,
            None => MiGrid::empty(),
        };
        Ok(Self { grid, predicted })
    }
    crate_getters! { pub(crate) fn disabled() -> Self => Self { grid: MiGrid::empty(), predicted: MiGrid::empty() }; }
    pub_getters! {
        "Segment id at `(r, c)`." fn cell(&self, r: usize, c: usize) -> Option<u8> => self.grid.cell(r, c);
        "Records a block's segment id." fn record_block(&mut self, r: usize, c: usize, w: usize, h: usize, id: u8) => { if self.grid.rows != 0 { self.grid.record_block((r, c), (w, h), id); } };
        "Records a block's predicted flag." fn record_predicted(&mut self, row: usize, col: usize, w: usize, h: usize, pred: bool) => { if self.predicted.rows != 0 { self.predicted.record_block((row, col), (w, h), u8::from(pred)); } };
        "Temporal prediction context at `(r, c)`." fn predicted_context(&self, r: usize, c: usize) -> usize =>
            usize::from(r.checked_sub(1).and_then(|r| self.predicted.cell(r, c)).unwrap_or(0))
                + usize::from(c.checked_sub(1).and_then(|c| self.predicted.cell(r, c)).unwrap_or(0));
    }

    #[inline]
    pub fn visit_cells(
        &mut self,
        rows: Range<usize>,
        cols: &Range<usize>,
        mut visit: impl FnMut(&mut [u8]),
    ) {
        self.grid.enter_row(rows.start);
        self.grid.visit_cells(rows.clone(), cols, &mut visit);
        self.predicted.enter_row(rows.start);
        self.predicted.visit_cells(rows, cols, visit);
    }

    pub fn predictor_and_ctx(
        &self,
        row: usize,
        col: usize,
        avail_u: bool,
        avail_l: bool,
    ) -> (u8, usize) {
        let cell = |rr, cc| self.cell(rr, cc).map_or(-1i16, i16::from);
        let (ru, cl) = (
            avail_u.then(|| row.checked_sub(1)).flatten(),
            avail_l.then(|| col.checked_sub(1)).flatten(),
        );
        let (ul, up, lt) = (
            ru.zip(cl).map_or(-1, |(r0, c0)| cell(r0, c0)),
            ru.map_or(-1, |r0| cell(r0, col)),
            cl.map_or(-1, |c0| cell(row, c0)),
        );
        let pred = if up == -1 {
            if lt == -1 { 0 } else { lt }
        } else if lt == -1 || ul == up {
            up
        } else {
            lt
        };
        let ctx = if ul < 0 {
            0
        } else if ul == up && ul == lt {
            2
        } else {
            usize::from(ul == up || ul == lt || up == lt)
        };
        (u8::try_from(pred.max(0)).unwrap_or(0), ctx)
    }
}

impl PartialEq for FrameSegmentIdMap {
    fn eq(&self, other: &Self) -> bool {
        self.mi_rows == other.mi_rows && self.mi_cols == other.mi_cols && self.cells == other.cells
    }
}
impl Eq for FrameSegmentIdMap {}
impl Drop for FrameSegmentIdMap {
    fn drop(&mut self) {
        self.clear_empty();
    }
}

impl FrameSegmentIdMap {
    crate_getters! {
        #[cfg(test)] pub(crate) fn new(mi_rows: usize, mi_cols: usize) -> Result<Self, TileSegmentIdStateError> { let mut m = Self::default(); m.reset(mi_rows, mi_cols)?; Ok(m) }
        pub(crate) fn empty_pooled(cell_pool: Option<Arc<SegmentIdCellPool>>) -> Self => Self { mi_rows: 0, mi_cols: 0, cells: Vec::new(), cell_pool };
        pub(crate) fn set_cell_pool(&mut self, pool: Arc<SegmentIdCellPool>) => self.cell_pool = Some(pool);
        #[cfg(test)] pub(crate) fn fill(&mut self, value: u8) => self.cells.fill(value);
    }
    pub_getters! { "Frame MI dimensions." fn dimensions(&self) -> (usize, usize) => (self.mi_rows, self.mi_cols); }

    fn ensure_pooled_cells(&mut self, count: usize) {
        if self.cells.capacity() == 0 && count > 0 {
            self.cells = self
                .cell_pool
                .as_deref()
                .and_then(|p| p.lock().pop())
                .unwrap_or_else(|| take_pooled_vec(count));
        }
    }

    pub(crate) fn clear_empty(&mut self) {
        (self.mi_rows, self.mi_cols) = (0, 0);
        let mut cells = core::mem::take(&mut self.cells);
        if cells.capacity() == 0 {
            return;
        }
        if let Some(pool) = self.cell_pool.as_deref() {
            cells.clear();
            pool.lock().push(cells);
        } else {
            recycle_pooled_vec(cells);
        }
    }

    pub fn reset(&mut self, mi_rows: usize, mi_cols: usize) -> Result<(), TileSegmentIdStateError> {
        let cells =
            mi_rows
                .checked_mul(mi_cols)
                .ok_or(TileSegmentIdStateError::ArithmeticOverflow {
                    operation: "frame segment-id map size",
                    left: mi_rows,
                    right: mi_cols,
                })?;
        if mi_rows == 0 || mi_cols == 0 {
            return Err(TileSegmentIdStateError::EmptyDimensions { mi_rows, mi_cols });
        }
        self.ensure_pooled_cells(cells);
        self.cells
            .try_reserve(cells.saturating_sub(self.cells.len()))
            .map_err(|source| TileSegmentIdStateError::Allocation { source })?;
        self.cells.clear();
        self.cells.resize(cells, 0);
        (self.mi_rows, self.mi_cols) = (mi_rows, mi_cols);
        Ok(())
    }

    pub(crate) fn copy_from(&mut self, source: &Self) -> Result<(), TileSegmentIdStateError> {
        self.ensure_pooled_cells(source.cells.len());
        self.cells
            .try_reserve(source.cells.len().saturating_sub(self.cells.len()))
            .map_err(|source| TileSegmentIdStateError::Allocation { source })?;
        (self.mi_rows, self.mi_cols) = (source.mi_rows, source.mi_cols);
        self.cells.clone_from(&source.cells);
        Ok(())
    }

    pub fn block_min(&self, r: usize, c: usize, n4w: usize, n4h: usize) -> u8 {
        if r >= self.mi_rows || c >= self.mi_cols {
            return 0;
        }
        let (re, ce) = (
            r.saturating_add(n4h).min(self.mi_rows),
            c.saturating_add(n4w).min(self.mi_cols),
        );
        (r..re)
            .flat_map(|row| {
                self.cells[row * self.mi_cols + c.min(self.mi_cols)..row * self.mi_cols + ce]
                    .iter()
                    .copied()
            })
            .min()
            .unwrap_or(0)
    }

    pub fn merge_tile(&mut self, tile: &TileSegmentIdState) {
        let grid = &tile.grid;
        let width = grid.cols.min(self.mi_cols.saturating_sub(grid.origin_col));
        if width == 0 || grid.origin_row >= self.mi_rows {
            return;
        }
        let rows = self
            .cells
            .chunks_exact_mut(self.mi_cols)
            .skip(grid.origin_row);
        for (src, dst) in grid.cells.chunks_exact(grid.cols).zip(rows) {
            // splot-copy-ok: publish one tile's segment-id rows into the frame map
            dst[grid.origin_col..grid.origin_col + width].copy_from_slice(&src[..width]);
        }
    }
}

pub fn neg_deinterleave(diff: i32, reference: i32, max: i32) -> i32 {
    if reference == 0 {
        return diff;
    }
    if reference >= max - 1 {
        return max - diff - 1;
    }
    let (limit, fallback) = if 2 * reference < max {
        (2 * reference, diff)
    } else {
        (2 * (max - reference - 1), max - (diff + 1))
    };
    if diff > limit {
        return fallback;
    }
    if diff & 1 != 0 {
        reference + ((diff + 1) >> 1)
    } else {
        reference - (diff >> 1)
    }
}

pub_enums! {
    #[derive(Debug, thiserror::Error)]
    pub enum TileSegmentIdStateError {
        #[error("intra SegmentIds state requires non-empty MI dimensions, got {mi_rows}x{mi_cols}")]
        EmptyDimensions { mi_rows: usize, mi_cols: usize },
        #[error("intra SegmentIds state arithmetic overflow in {operation}: {left} * {right}")]
        ArithmeticOverflow { operation: &'static str, left: usize, right: usize },
        #[error("intra SegmentIds state allocation failed: {source}")]
        Allocation { source: TryReserveError },
    }
    #[derive(Debug, thiserror::Error)]
    pub enum TileIntraFactsStateError {
        #[error("intra mode facts state requires non-empty MI dimensions, got {mi_rows}x{mi_cols}")]
        EmptyDimensions { mi_rows: usize, mi_cols: usize },
        #[error("intra mode facts state requires non-empty superblock size")]
        EmptySuperblockSize,
        #[error("intra mode facts state arithmetic overflow in {operation}: {left} * {right}")]
        ArithmeticOverflow { operation: &'static str, left: usize, right: usize },
        #[error("intra mode facts state allocation failed: {source}")]
        Allocation { source: TryReserveError },
    }
}

#[cfg(test)]
#[path = "intra_joint_modes_tests.rs"]
mod tests;
