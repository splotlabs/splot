// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Copies of the search state of one tile facade into another facade of the
//! same tile, so another thread can code a trial from the same start.
//!
//! Each 16x16 luma cell of the current superblock has a stamp that names its
//! contents: the cells of the last planned leaf get new stamps when the state is
//! kept, and a rollback puts the stamps of its snapshot back. Cells with equal stamps in
//! two facades hold the same coded state, so a copy moves only the others. The
//! CDF journal keeps such stamps for the parts of the CDF table.

use core::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};

use super::encoder_leaf::InterSearchState;
use super::{IntraTileSyntax, LeafBlock, PartitionNode, Result, Samples, SyntaxSnapshot};
use splot_decode::codec_shared::tile_payload::block_decoded_state::TileBlockDecodedState;
use splot_decode::codec_shared::tile_payload::cdf::TileCdfSubset;

/// The luma 4x4 units along a side of a stamped cell.
const CELL4: usize = 4;
/// The bits of a stamp that count the changes of one facade.
const COUNT_BITS: u32 = 40;

static FACADES: AtomicU64 = AtomicU64::new(1);

/// The state from which a leaf codes; see [`IntraTileSyntax::state_id`].
pub(crate) type StateId = (u64, super::SdpPartitionState);

/// The stamps of the cells of one superblock.
pub(super) struct Stamps {
    /// The last stamp this facade gave; its high bits name the facade.
    last: u64,
    /// The stamp of the state before the first leaf of the superblock.
    base: u64,
    /// The stamp of the state that leaves change, except the CDFs.
    pub(super) version: u64,
    /// Stamped cells along a side of the superblock.
    side: usize,
    /// One stamp for each cell in raster order, `0` where no leaf changed it.
    cells: Vec<u64>,
    /// The cells that got a new stamp in the superblock, each with the stamp before.
    log: Vec<(usize, u64)>,
    /// The nodes of the planned leaves whose cells have no new stamp yet.
    planned: Vec<PartitionNode>,
    /// The luma 4x4 origin `(row, column)` of the superblock.
    origin: (usize, usize),
}

impl Stamps {
    pub(super) fn new(sb_size4: usize) -> Self {
        let side = sb_size4.div_ceil(CELL4);
        Self {
            last: FACADES.fetch_add(1, Ordering::Relaxed) << COUNT_BITS,
            base: 0,
            version: 0,
            side,
            cells: vec![0; side * side],
            log: Vec::new(),
            planned: Vec::new(),
            origin: (0, 0),
        }
    }

    /// Enters the superblock at luma 4x4 `origin`.
    pub(super) fn begin(&mut self, origin: (usize, usize)) {
        self.last += 1;
        (self.base, self.version) = (self.last, self.last);
        self.cells.fill(0);
        self.log.clear();
        self.planned.clear();
        self.origin = origin;
    }

    /// The indexes of the cells that luma 4x4 `rows` x `cols` reach, by row.
    fn reached(
        &self,
        rows: &Range<usize>,
        cols: &Range<usize>,
    ) -> impl Iterator<Item = Range<usize>> + use<> {
        let side = self.side;
        let local = |r: &Range<usize>, origin: usize| {
            (r.start.saturating_sub(origin) / CELL4).min(side)
                ..r.end.saturating_sub(origin).div_ceil(CELL4).min(side)
        };
        let (rows, cols) = (local(rows, self.origin.0), local(cols, self.origin.1));
        rows.map(move |row| row * side + cols.start..row * side + cols.end)
    }

    /// Gives the cells that luma 4x4 `rows` x `cols` reach the stamp `version` of the state.
    pub(super) fn change(&mut self, rows: &Range<usize>, cols: &Range<usize>, version: u64) {
        self.version = version;
        for cells in self.reached(rows, cols) {
            for cell in cells {
                self.log.push((cell, self.cells[cell]));
                self.cells[cell] = version;
            }
        }
    }

    /// The state that [`Self::restore`] puts back.
    pub(super) const fn mark(&self) -> (usize, u64) {
        (self.log.len(), self.version)
    }

    /// Whether no leaf is planned since `mark`, so the cells hold its state.
    pub(super) fn holds(&self, mark: (usize, u64)) -> bool {
        self.planned.is_empty() && self.mark() == mark
    }

    /// Puts the stamps at the time of `mark` back.
    pub(super) fn restore(&mut self, (len, version): (usize, u64)) {
        self.planned.clear();
        self.version = version;
        while self.log.len() > len
            && let Some((cell, before)) = self.log.pop()
        {
            self.cells[cell] = before;
        }
    }

    /// Takes the stamps of `from`; returns the luma 4x4 rows and columns of
    /// each run of cells whose stamps differ.
    fn take(&mut self, from: &Self) -> Vec<(Range<usize>, Range<usize>)> {
        self.log.clear();
        let mut runs = Vec::new();
        for row in 0..self.side {
            let cells = row * self.side..(row + 1) * self.side;
            let row4 = self.origin.0 + row * CELL4;
            let mut open = false;
            for (col, (cell, from)) in self.cells[cells.clone()]
                .iter_mut()
                .zip(&from.cells[cells])
                .enumerate()
            {
                let col4 = self.origin.1 + col * CELL4;
                if core::mem::replace(cell, *from) == *from {
                    open = false;
                } else if let Some((_, cols)) = runs.last_mut().filter(|_| open) {
                    let cols: &mut Range<usize> = cols;
                    cols.end = col4 + CELL4;
                } else {
                    runs.push((row4..row4 + CELL4, col4..col4 + CELL4));
                    open = true;
                }
            }
        }
        runs
    }
}

/// The state of a tile facade that a leaf trial starts from, borrowed for
/// [`IntraTileSyntax::copy_search_state`] on any thread.
pub(crate) struct SearchState<'a> {
    start: &'a SyntaxSnapshot,
    stamps: &'a Stamps,
    cdfs: (&'a super::CdfJournal, &'a TileCdfSubset),
    coeff: &'a super::TileCoeffContextState,
    mi_sizes: &'a super::TileMiSizeState,
    intra_facts: &'a super::TileIntraFactsState,
    block_decoded: &'a TileBlockDecodedState,
    samples: &'a Samples,
    inter: Option<InterSearchState<'a>>,
    mv_rate: Option<&'a super::mv_rate::MvRateLut>,
    delta_q: super::delta_q::DeltaQ,
    qindex: u32,
}

impl IntraTileSyntax {
    /// Puts `start` back and lends its state to trials on other facades of
    /// this tile.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] when `start` is no longer live.
    pub(crate) fn search_state<'a>(
        &'a mut self,
        start: &'a SyntaxSnapshot,
    ) -> Result<SearchState<'a>> {
        self.restore(start)?;
        self.stamps.last += 1;
        self.journal.stamp(self.stamps.last);
        Ok(SearchState {
            start,
            stamps: &self.stamps,
            cdfs: (&self.journal, &self.cdfs),
            coeff: &self.coeff,
            mi_sizes: &self.mi_sizes,
            intra_facts: &self.intra_facts,
            block_decoded: &self.recon.block_decoded,
            samples: &self.samples,
            inter: self.inter.as_ref().map(|inter| inter.tile.search_state()),
            mv_rate: self.inter.as_ref().map(|inter| &inter.mv_rate),
            delta_q: self.delta_q,
            qindex: self.tools.qindex,
        })
    }

    /// Notes that the state changes in the cells of `leaf`.
    #[inline]
    pub(super) fn plan_stamps(&mut self, leaf: &LeafBlock) {
        let node = PartitionNode(leaf.call, leaf.frontier.chroma_ref_geometry());
        if self.stamps.planned.last() != Some(&node) {
            self.stamps.planned.push(node);
        }
    }

    /// Gives the cells of the planned leaves a new stamp.
    pub(super) fn stamp_planned(&mut self) -> Result<()> {
        self.stamps.last += 1;
        self.name_state(self.stamps.last)
    }

    /// Names the state after the planned leaves `version`, which another facade gave to it.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for a leaf outside the frame.
    pub(crate) fn name_state(&mut self, version: u64) -> Result<()> {
        while let Some(node) = self.stamps.planned.pop() {
            let (rows, cols) = self.node_cells(node)?;
            self.stamps.change(&rows, &cols, version);
        }
        Ok(())
    }

    /// The name of the state from which the next leaf codes: the version that the leaves before it
    /// left, which does not name the CDFs of partition symbols, and the SDP state.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for a leaf outside the frame.
    pub(crate) fn state_id(&mut self) -> Result<StateId> {
        self.stamp_planned()?;
        Ok((self.stamps.version, self.sdp))
    }

    /// Whether this facade has a state of the superblock of `from`.
    pub(crate) fn is_in(&self, from: &SearchState<'_>) -> bool {
        self.stamps.base == from.stamps.base
    }

    /// Makes the search state of this facade that of `from`, a facade of the
    /// same tile, and returns the snapshot of it, the only one that is live.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for a facade of another frame.
    #[inline(never)]
    pub(crate) fn copy_search_state(&mut self, from: &SearchState<'_>) -> Result<SyntaxSnapshot> {
        let whole = self.stamps.base != from.stamps.base;
        self.stamps.planned.clear();
        self.recon.set_leaf(None);
        self.clear_inter_plan();
        self.journal.copy(&mut self.cdfs, from.cdfs, whole);
        (self.delta_q, self.tools.qindex) = (from.delta_q, from.qindex);
        if let (Some(inter), Some(from)) = (&mut self.inter, &from.inter) {
            inter.tile.copy_search_banks(from);
        }
        if let (Some(inter), Some(mv_rate)) = (&mut self.inter, from.mv_rate) {
            inter.mv_rate.clone_from(mv_rate);
        }
        if self.stamps.version != from.stamps.version {
            self.copy_cells(from, whole)?;
        }
        #[cfg(debug_assertions)]
        if self.journal.sample() {
            self.check_search_state(from)?;
        }
        Ok(self.adopt(from.start))
    }

    /// Copies what the leaves of the superblock change, and with `whole` what
    /// the superblocks before it left too.
    fn copy_cells(&mut self, from: &SearchState<'_>, whole: bool) -> Result<()> {
        self.stamps.origin = from.stamps.origin;
        (self.stamps.base, self.stamps.version) = (from.stamps.base, from.stamps.version);
        let changed = self.stamps.take(from.stamps);
        let (rows, cols) = self.superblock_cells();
        if whole {
            self.coeff.clone_from(from.coeff);
            self.mi_sizes.clone_from(from.mi_sizes);
            self.intra_facts.clone_from(from.intra_facts);
            let start = |at4: usize| (at4 * 4).saturating_sub(16) & !7;
            let (x, y) = (start(cols.start), start(rows.start));
            let right = (cols.start + self.sb_size4 * 2) * 4;
            let bottom = rows.end * 4;
            let area = (x, y, right - x, bottom - y);
            self.samples
                .copy_area(from.samples, area, &mut self.copied)?;
        } else {
            let subsampling = self.subsampling();
            self.coeff
                .copy_region(from.coeff, &rows, &cols, subsampling);
            self.mi_sizes.copy_region(from.mi_sizes, &rows, &cols);
            for (rows, cols) in &changed {
                let grid = self.intra_facts.grid_mut();
                grid.copy_cells(from.intra_facts.grid(), rows.clone(), cols);
                let area = (
                    cols.start * 4,
                    rows.start * 4,
                    cols.len() * 4,
                    rows.len() * 4,
                );
                self.samples
                    .copy_area(from.samples, area, &mut self.copied)?;
            }
        }
        if let (Some(inter), Some(from)) = (&mut self.inter, &from.inter) {
            let cells = (!whole).then_some(changed.as_slice());
            inter
                .tile
                .copy_search_state(from, (rows.start, self.tools.qindex), cells);
        }
        self.recon.block_decoded.clone_from(from.block_decoded);
        Ok(())
    }

    /// The coded superblocks of the tile that an IntraBC leaf of this superblock can copy from,
    /// each with its number in raster order and its luma samples.
    pub(crate) fn copy_sources(&self) -> impl Iterator<Item = (usize, super::LumaRect)> + use<> {
        let (side, (tops, lefts)) = (self.sb_size4, self.tile.clone());
        let (row, col) = self.superblock_at();
        let cols = lefts.len().div_ceil(side);
        let further = self.copy_reach(row + 1);
        let above = usize::from(self.copies_globally());
        let ends = core::iter::once(col)
            .chain(core::iter::repeat_n(col + 2, above))
            .chain(further.into_iter().map(move |reach| col + reach + 1));
        let rows = (0..=row).rev().zip(ends);
        rows.flat_map(move |(row, end)| {
            (0..end.min(cols)).map(move |col| {
                let at = |start: usize, at: usize| (start + at * side) * 4;
                let area = (
                    at(lefts.start, col),
                    at(tops.start, row),
                    side * 4,
                    side * 4,
                );
                (row * cols + col, area)
            })
        })
    }

    /// The row and the column of the superblock in the tile.
    fn superblock_at(&self) -> (usize, usize) {
        let (row, col) = self.stamps.origin;
        let (tops, lefts) = &self.tile;
        (
            (row - tops.start) / self.sb_size4,
            (col - lefts.start) / self.sb_size4,
        )
    }

    /// The number of the superblock in raster order.
    pub(crate) fn superblock_index(&self) -> usize {
        let (row, col) = self.superblock_at();
        row * self.tile.1.len().div_ceil(self.sb_size4) + col
    }

    /// The reconstruction of `area`, for [`Self::import_samples`].
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for an area outside the frame.
    pub(crate) fn save_samples(&self, area: super::LumaRect) -> Result<super::Saved> {
        self.samples.save(area, [true; 3], None)
    }

    /// The luma 4x4 rows and columns of the superblock, also past the tile.
    fn superblock_cells(&self) -> (Range<usize>, Range<usize>) {
        let (row, col) = self.stamps.origin;
        (row..row + self.sb_size4, col..col + self.sb_size4)
    }

    /// Fails where this facade still differs from `from` in the superblock.
    #[cfg(debug_assertions)]
    fn check_search_state(&self, from: &SearchState<'_>) -> Result<()> {
        let (rows, cols) = self.superblock_cells();
        let inter = self.inter.as_ref().map(|inter| inter.tile.search_state());
        let equal = self.cdfs == *from.cdfs.1
            && self.coeff == *from.coeff
            && self.mi_sizes == *from.mi_sizes
            && self.intra_facts == *from.intra_facts
            && self.recon.block_decoded == *from.block_decoded
            && self.coded_samples(&self.samples, (&rows, &cols), 0)?
                == self.coded_samples(from.samples, (&rows, &cols), 0)?
            && inter
                .zip(from.inter.as_ref())
                .is_none_or(|(to, from)| to.same(from));
        equal.then_some(()).ok_or(super::EncoderSyntaxError::Rule {
            stage: "search state copy",
            source: "a copy that differs from its source".into(),
        })
    }
}
