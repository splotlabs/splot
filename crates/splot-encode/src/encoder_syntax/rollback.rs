// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Region-local snapshots of the encoder facade.
//!
//! A trial on a partition node writes neighbour state only over the node's
//! luma 4x4 rectangle, widened up and left to the origin that the chroma of a
//! has-chroma leaf at an odd 4x4 position in a subsampled axis covers: block publication
//! fills the leaf footprint and its chroma reference block, and the
//! coefficient and partition contexts fill the above and left lines along
//! those blocks. A snapshot saves those cells, and marks a journal that keeps
//! the first contents of each CDF row a trial reaches, so neither cost grows
//! with the frame. The `BlockDecoded` state and the warp bank are
//! superblock-sized and saved whole. Nothing reads the samples of a plane
//! before a block is coded there, so a snapshot saves only the planes with a
//! coded block in its cells, and a rollback leaves the others as the trial
//! wrote them. A snapshot enters the node's superblock
//! row in every windowed grid first, so no trial moves a window.

use core::cell::RefCell;
use core::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use super::samples::Saved;
use super::{EncoderSyntaxError, IntraTileSyntax, PartitionNode, Result};
use splot_decode::codec_shared::tile::SB_ROW_WINDOW_ABOVE_ROWS;
use splot_decode::codec_shared::tile_payload::block_decoded_state::TileBlockDecodedState;
use splot_decode::codec_shared::tile_payload::cdf::TileCdfSubset;
use splot_decode::codec_shared::tile_payload::intra_joint_modes::{
    CollocatedLuma, IntraFacts, LumaPalette,
};

/// The `BlockDecoded` rows of each plane that luma 4x4 `rows` reach.
fn block_decoded_rows(state: &TileBlockDecodedState, rows: &Range<usize>) -> [Range<usize>; 3] {
    let sb_mask = state.sb_size4().saturating_sub(1);
    core::array::from_fn(|plane| {
        if plane >= state.num_planes() || rows.is_empty() || state.plane_rows(plane) == 0 {
            return 0..0;
        }
        let (sub_y, limit) = (state.sub_y(plane), state.plane_rows(plane));
        let start = (rows.start & sb_mask) >> sub_y;
        let end = ((((rows.end - 1) & sb_mask) >> sub_y) + 1).min(limit);
        if start <= end { start..end } else { 0..limit }
    })
}

fn restore_block_decoded_rows(
    state: &mut TileBlockDecodedState,
    rows: &Range<usize>,
    mut words: &[u64],
) {
    for (plane, rows) in block_decoded_rows(state, rows).into_iter().enumerate() {
        let (saved, rest) = words.split_at(rows.len());
        if !rows.is_empty() {
            state.raw_rows_mut(plane)[rows].copy_from_slice(saved);
        }
        words = rest;
    }
}

/// The entries of the longest CDF row.
const ROW_LEN: usize = 9;

/// The contents of one row of the table of the tile CDFs, in the first `len`
/// of [`ROW_LEN`] entries, so each copy of a row has a fixed size.
#[derive(Clone, Copy, Default)]
struct SavedRow {
    /// The offset of the row in the table.
    slot: u32,
    len: u16,
    entries: [u16; ROW_LEN],
}

impl SavedRow {
    /// The row of `cdfs` this copy is of.
    fn row<'a>(&self, cdfs: &'a mut TileCdfSubset) -> Result<&'a mut [u16]> {
        cdfs.encoder_row_at(self.slot as usize, usize::from(self.len))
            .ok_or(STALE)
    }

    fn load(&mut self, row: &[u16]) {
        copy_row(&mut self.entries, row, row.len());
    }

    fn store(&self, row: &mut [u16]) {
        copy_row(row, &self.entries, row.len());
    }
}

/// Copies `len` entries, at most [`ROW_LEN`], in blocks of a fixed size that
/// overlap.
#[inline]
fn copy_row(to: &mut [u16], from: &[u16], len: usize) {
    let (Some(to), Some(from)) = (to.get_mut(..len), from.get(..len)) else {
        return;
    };
    if let (Some(to), Some(from)) = (to.first_chunk_mut::<8>(), from.first_chunk::<8>()) {
        *to = *from;
    } else if let (Some(to), Some(from)) = (to.first_chunk_mut::<4>(), from.first_chunk::<4>()) {
        *to = *from;
    }
    if let (Some(to), Some(from)) = (to.last_chunk_mut::<4>(), from.last_chunk::<4>()) {
        *to = *from;
    } else if let (Some(to), Some(from)) = (to.first_chunk_mut::<3>(), from.first_chunk::<3>()) {
        *to = *from;
    }
}

/// The contents each CDF row had when a trial first reached it after the
/// latest mark; a rollback copies back only those rows.
///
/// A row is logged once per epoch, and every mark and rollback starts one, so
/// the journal past any live mark holds each row reached since then with its
/// contents at the mark as the oldest entry.
pub(super) struct CdfJournal {
    /// The first `len` are logged; the others are free places.
    rows: Vec<SavedRow>,
    len: usize,
    stamps: Vec<u32>,
    epoch: u32,
    generation: u64,
    recording: bool,
    #[cfg(debug_assertions)]
    snapshots: u32,
}

impl CdfJournal {
    /// A journal for the rows of `cdfs`.
    pub(super) fn new(cdfs: &TileCdfSubset) -> Self {
        Self {
            rows: Vec::new(),
            len: 0,
            stamps: vec![0; cdfs.rows_span().1],
            epoch: 0,
            generation: 0,
            recording: false,
            #[cfg(debug_assertions)]
            snapshots: 0,
        }
    }

    /// Logs `row` of the table at `base`, unless this epoch has.
    ///
    /// The row goes to a free place in each case, and stays there when it is
    /// new: no branch depends on whether a trial has reached the row.
    pub(super) fn log(&mut self, base: usize, row: &[u16]) {
        self.log_with(base, row, SavedRow::load);
    }

    /// [`Self::log`] of a row whose length the caller knows.
    #[expect(clippy::inline_always, reason = "measured: per-coefficient row")]
    #[inline(always)]
    pub(super) fn log_n<const N: usize>(&mut self, base: usize, row: &[u16; N]) {
        self.log_with(base, row, |place, _| {
            if let Some(entries) = place.entries.first_chunk_mut() {
                *entries = *row;
            }
        });
    }

    #[expect(clippy::inline_always, reason = "measured: per-coefficient row")]
    #[inline(always)]
    fn log_with(&mut self, base: usize, row: &[u16], load: impl FnOnce(&mut SavedRow, &[u16])) {
        if !self.recording {
            return;
        }
        let slot = row.as_ptr().addr().wrapping_sub(base) / size_of::<u16>();
        let Some(stamp) = self.stamps.get_mut(slot) else {
            return;
        };
        if self.len == self.rows.len() {
            self.rows.resize(2 * self.len + 64, SavedRow::default());
        }
        let place = &mut self.rows[self.len];
        (place.slot, place.len) = (slot as u32, row.len() as u16);
        load(place, row);
        self.len += usize::from(*stamp != self.epoch);
        *stamp = self.epoch;
    }

    /// Forgets every mark.
    pub(super) fn clear(&mut self) {
        self.len = 0;
        self.generation += 1;
        self.recording = false;
        self.next_epoch();
    }

    fn next_epoch(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        if self.epoch == 0 {
            self.stamps.fill(0);
            self.epoch = 1;
        }
    }

    /// Logs rows from here if `on`; returns whether it did before.
    pub(super) const fn record(&mut self, on: bool) -> bool {
        core::mem::replace(&mut self.recording, on)
    }

    pub(super) fn mark(&mut self) -> usize {
        self.recording = true;
        self.next_epoch();
        self.len
    }

    pub(super) fn rollback(&mut self, cdfs: &mut TileCdfSubset, mark: usize) -> Result<()> {
        for saved in self.rows[mark.min(self.len)..self.len].iter().rev() {
            saved.store(saved.row(cdfs)?);
        }
        self.len = self.len.min(mark);
        self.next_epoch();
        Ok(())
    }

    /// Appends each row reached since `mark` once, with its current contents.
    fn rows_since(
        &mut self,
        cdfs: &mut TileCdfSubset,
        mark: usize,
        rows: &mut Vec<SavedRow>,
    ) -> Result<()> {
        self.next_epoch();
        for saved in &self.rows[mark.min(self.len)..self.len] {
            if let Some(stamp) = self.stamps.get_mut(saved.slot as usize) {
                if *stamp == self.epoch {
                    continue;
                }
                *stamp = self.epoch;
            }
            let mut current = *saved;
            current.load(saved.row(cdfs)?);
            rows.push(current);
        }
        self.next_epoch();
        Ok(())
    }

    /// Writes rows from [`Self::rows_since`] back, logging each.
    fn replay(&mut self, cdfs: &mut TileCdfSubset, rows: &[SavedRow]) -> Result<()> {
        let (base, _) = cdfs.rows_span();
        for saved in rows {
            let row = saved.row(cdfs)?;
            self.log(base, row);
            saved.store(row);
        }
        Ok(())
    }

    /// Whether this snapshot also checks its rollback against a whole copy.
    #[cfg(debug_assertions)]
    fn sample(&mut self) -> bool {
        self.snapshots = self.snapshots.wrapping_add(1);
        self.snapshots.wrapping_mul(0x9E37_79B9) >> 30 == 0
    }
}

/// The luma samples around the snapshot cells that the debug rollback check
/// also compares, so a trial that writes outside its snapshot fails.
#[cfg(debug_assertions)]
const CHECK_MARGIN: usize = 16;

/// The luma rectangle `(x, y, width, height)` of the 4x4 `rows` x `cols`,
/// widened by `margin` samples on each side and clipped at the origin.
fn cell_area(
    rows: &Range<usize>,
    cols: &Range<usize>,
    margin: usize,
) -> (usize, usize, usize, usize) {
    let (x, y) = (
        (cols.start * 4).saturating_sub(margin),
        (rows.start * 4).saturating_sub(margin),
    );
    (x, y, cols.end * 4 + margin - x, rows.end * 4 + margin - y)
}

const STALE: EncoderSyntaxError =
    EncoderSyntaxError::Unsupported("a snapshot the facade can no longer restore");

/// The neighbour cells of a node rectangle, in visiting order.
#[derive(Default)]
struct Cells {
    bytes: Vec<u8>,
    intra_facts: Vec<IntraFacts>,
    collocated: Vec<CollocatedLuma>,
}

/// The variable-size contents of a snapshot. A dropped set is empty and
/// waits on its thread for the next snapshot, so a search allocates only
/// for its deepest nesting.
#[derive(Default)]
struct Buffers {
    rows: Vec<SavedRow>,
    cells: Cells,
    palettes: Vec<LumaPalette>,
    block_decoded: Vec<u64>,
    samples: Option<Saved>,
}

std::thread_local! {
    static SPARE_BUFFERS: RefCell<Vec<Buffers>> = const { RefCell::new(Vec::new()) };
}

impl Buffers {
    fn take() -> Self {
        SPARE_BUFFERS.with_borrow_mut(Vec::pop).unwrap_or_default()
    }

    fn clear(&mut self) {
        self.rows.clear();
        self.cells.bytes.clear();
        self.cells.intra_facts.clear();
        self.cells.collocated.clear();
        self.palettes.clear();
        self.block_decoded.clear();
    }
}

/// One direction of a cell copy: into a [`Cells`] list or back out of one.
enum Pass<'a, T> {
    Save(&'a mut Vec<T>),
    Restore(&'a [T], bool),
}

impl<T: Copy> Pass<'_, T> {
    fn visit(&mut self, cells: &mut [T]) {
        match self {
            Self::Save(store) => store.extend_from_slice(cells),
            Self::Restore(saved, ok) => match saved.split_at_checked(cells.len()) {
                Some((head, tail)) => {
                    cells.copy_from_slice(head);
                    *saved = tail;
                }
                None => *ok = false,
            },
        }
    }

    fn done(&self) -> bool {
        match self {
            Self::Save(_) => true,
            Self::Restore(saved, ok) => *ok && saved.is_empty(),
        }
    }
}

/// A saved [`IntraTileSyntax`] context and reconstruction of one node, so a
/// search can code a trial there and roll it back without copying the frame.
pub struct SyntaxSnapshot {
    generation: u64,
    mark: usize,
    sdp: super::SdpPartitionState,
    region: Rc<Region>,
    #[cfg(debug_assertions)]
    check: Option<Box<WholeState>>,
}

/// What a [`SyntaxSnapshot`] saves besides the CDFs and the SDP state. It
/// never changes, and lives as long as the last snapshot that holds it.
struct Region {
    rows: Range<usize>,
    cols: Range<usize>,
    /// The palettes before the node; [`Buffers::palettes`] follow them.
    palettes: usize,
    buffers: Buffers,
    inter: super::inter::InterSnapshot,
    /// The segment counters and active leaf segment.
    segment: super::segment::SegmentSnapshot,
}

impl Drop for Region {
    fn drop(&mut self) {
        let mut buffers = core::mem::take(&mut self.buffers);
        buffers.clear();
        let _ = SPARE_BUFFERS.try_with(|spare| spare.borrow_mut().push(buffers));
    }
}

/// Every piece of state a snapshot saves only in part.
#[cfg(debug_assertions)]
#[derive(PartialEq)]
struct WholeState {
    /// The samples of the snapshot cells widened by [`CHECK_MARGIN`], zero
    /// where no block is coded.
    samples: Saved,
    cdfs: TileCdfSubset,
    coeff: super::TileCoeffContextState,
    mi_sizes: super::TileMiSizeState,
    block_decoded: TileBlockDecodedState,
    intra_facts: super::TileIntraFactsState,
    ref_mv_bank: Option<splot_decode::codec_shared::prediction::inter::RefMvBank>,
    tip_records: Vec<splot_decode::codec_shared::prediction::inter::TemporalMotionBlock>,
    warp: Option<(
        splot_decode::codec_shared::prediction::inter::WarpParamBank,
        Vec<Option<[i32; 6]>>,
    )>,
    intrabc: Option<Vec<Option<splot_decode::codec_shared::prediction::inter::MotionVector>>>,
}

impl IntraTileSyntax {
    /// Saves the coding context and the reconstruction of `node`; a trial
    /// coded at it can roll back with [`Self::restore`] until an older
    /// snapshot is restored or the next superblock begins.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] for a node outside the frame.
    pub fn snapshot(&mut self, node: PartitionNode) -> Result<SyntaxSnapshot> {
        let mark = self.journal.mark();
        self.save(node, mark, Buffers::take(), None)
    }

    /// [`Self::snapshot`] of the state a trial reached from `start`, a live
    /// snapshot of the same node: it restores after `start` is restored.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] when `start` is no longer live.
    pub fn snapshot_since(
        &mut self,
        start: &SyntaxSnapshot,
        node: PartitionNode,
    ) -> Result<SyntaxSnapshot> {
        self.check_live(start)?;
        let mut buffers = Buffers::take();
        self.journal
            .rows_since(&mut self.cdfs, start.mark, &mut buffers.rows)?;
        self.save(node, start.mark, buffers, Some(start))
    }

    /// [`Self::snapshot`] of a node that has coded only its partition symbols
    /// since `start`, a live snapshot of it: they change no cell and no sample.
    /// `start` holds no CDF rows, because their replay would undo the symbols.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] when `start` is no longer live, or holds
    /// the CDF rows of a [`Self::snapshot_since`].
    pub fn snapshot_after_partition(&mut self, start: &SyntaxSnapshot) -> Result<SyntaxSnapshot> {
        self.check_live(start)?;
        if !start.region.buffers.rows.is_empty() {
            return Err(STALE);
        }
        Ok(SyntaxSnapshot {
            generation: start.generation,
            mark: self.journal.mark(),
            sdp: self.sdp,
            region: Rc::clone(&start.region),
            #[cfg(debug_assertions)]
            check: self.check_state(&start.region.rows, &start.region.cols)?,
        })
    }

    /// Puts a [`Self::snapshot`] back.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] when the snapshot is no longer live.
    pub fn restore(&mut self, snapshot: &SyntaxSnapshot) -> Result<()> {
        self.check_live(snapshot)?;
        self.journal.rollback(&mut self.cdfs, snapshot.mark)?;
        let region = &*snapshot.region;
        let saved = &region.buffers;
        self.journal.replay(&mut self.cdfs, &saved.rows)?;
        if !self.visit_cells(&region.rows, &region.cols, None, &saved.cells) {
            return Err(STALE);
        }
        let palettes = self.mi_sizes.palettes_mut();
        palettes.truncate(region.palettes);
        palettes.extend_from_slice(&saved.palettes);
        restore_block_decoded_rows(
            &mut self.recon.block_decoded,
            &region.rows,
            &saved.block_decoded,
        );
        self.sdp = snapshot.sdp;
        self.recon.set_leaf(None);
        self.samples.restore(saved.samples.as_ref().ok_or(STALE)?)?;
        self.inter_restore(&region.inter);
        self.restore_segment(region.segment);
        #[cfg(debug_assertions)]
        if let Some(whole) = &snapshot.check
            && **whole != self.whole_state(&region.rows, &region.cols)?
        {
            return Err(EncoderSyntaxError::Rule {
                stage: "rollback",
                source: "a rollback that differs from the saved state".into(),
            });
        }
        Ok(())
    }

    fn check_live(&self, snapshot: &SyntaxSnapshot) -> Result<()> {
        if snapshot.generation == self.journal.generation && snapshot.mark <= self.journal.len {
            Ok(())
        } else {
            Err(STALE)
        }
    }

    /// The neighbour cells and the samples cover the node and its chroma
    /// reference block, which every chroma block a leaf under the node codes
    /// lies in, from the 8x8 origin.
    fn save(
        &mut self,
        node: PartitionNode,
        mark: usize,
        mut buffers: Buffers,
        since: Option<&SyntaxSnapshot>,
    ) -> Result<SyntaxSnapshot> {
        let (w, h) = node.dimensions()?;
        let (x, y) = (node.col4() * 4, node.row4() * 4);
        let chroma = node.chroma_ref();
        let size = chroma.size();
        let (n4w, n4h) = (size.num_4x4_wide(), size.num_4x4_high());
        let (sub_x, sub_y) = self.subsampling();
        let rows =
            node.row4().min(chroma.row()) & !sub_y..(node.row4() + h / 4).max(chroma.row() + n4h);
        let cols =
            node.col4().min(chroma.col()) & !sub_x..(node.col4() + w / 4).max(chroma.col() + n4w);
        self.intra_facts.grid_mut().enter_row(rows.start);
        self.visit_cells(&rows, &cols, Some(&mut buffers.cells), &Cells::default());
        let area = cell_area(&rows, &cols, 0);
        let coded = self.coded_planes(&rows, &cols);
        buffers.samples = Some(self.samples.save(area, coded, buffers.samples.take())?);
        #[cfg(debug_assertions)]
        let check = self.check_state(&rows, &cols)?;
        let all = self.mi_sizes.palettes_mut();
        let palettes = since.map_or(all.len(), |start| start.region.palettes.min(all.len()));
        buffers.palettes.extend_from_slice(&all[palettes..]);
        let state = &self.recon.block_decoded;
        for (plane, rows) in block_decoded_rows(state, &rows).into_iter().enumerate() {
            if !rows.is_empty() {
                let words = &state.raw_rows(plane)[rows];
                buffers.block_decoded.extend_from_slice(words);
            }
        }
        Ok(SyntaxSnapshot {
            generation: self.journal.generation,
            mark,
            sdp: self.sdp,
            region: Rc::new(Region {
                rows,
                cols,
                palettes,
                buffers,
                inter: self.inter_snapshot((x, y, w, h), since.map(|start| &start.region.inter)),
                segment: self.segment_snapshot(),
            }),
            #[cfg(debug_assertions)]
            check,
        })
    }

    /// The planes with a coded block in the luma 4x4 `rows` x `cols` of the
    /// superblock.
    fn coded_planes(&self, rows: &Range<usize>, cols: &Range<usize>) -> [bool; 3] {
        let state = &self.recon.block_decoded;
        let sb_mask = state.sb_size4().saturating_sub(1);
        let planes = block_decoded_rows(state, rows);
        core::array::from_fn(|plane| {
            let sub_x = if plane == 0 { 0 } else { self.subsampling().0 };
            let first = (cols.start & sb_mask) >> sub_x;
            let last = ((cols.end - 1) & sb_mask) >> sub_x;
            let cells = (u64::MAX << first) & (u64::MAX >> (63 - last));
            let mut rows = planes[plane].clone();
            rows.any(|row| state.raw_rows(plane)[row] & cells != 0)
        })
    }

    /// `(subsampling_x, subsampling_y)` of the sequence.
    fn subsampling(&self) -> (usize, usize) {
        let (x, y) = self.chroma.subsampling();
        (usize::from(x), usize::from(y))
    }

    /// Copies the cells of luma rows `rows` x columns `cols` into `save`, or
    /// back from `saved` without it; `false` when `saved` does not fit.
    fn visit_cells(
        &mut self,
        rows: &Range<usize>,
        cols: &Range<usize>,
        save: Option<&mut Cells>,
        saved: &Cells,
    ) -> bool {
        let (mut bytes, mut intra_facts, mut collocated) = match save {
            Some(c) => (
                Pass::Save(&mut c.bytes),
                Pass::Save(&mut c.intra_facts),
                Pass::Save(&mut c.collocated),
            ),
            None => (
                Pass::Restore(&saved.bytes, true),
                Pass::Restore(&saved.intra_facts, true),
                Pass::Restore(&saved.collocated, true),
            ),
        };
        self.mi_sizes.visit_region(
            rows.clone(),
            cols,
            |c| bytes.visit(c),
            |c| intra_facts.visit(c),
        );
        self.coeff
            .visit_region(rows, cols, self.subsampling(), |c| bytes.visit(c));
        self.intra_facts
            .grid_mut()
            .visit_cells(rows.clone(), cols, |c| collocated.visit(c));
        if let Some(segments) = &mut self.segments {
            segments
                .ids
                .visit_cells(rows.clone(), cols, |c| bytes.visit(c));
        }
        bytes.done() && intra_facts.done() && collocated.done()
    }

    /// The state that a sampled snapshot compares after its rollback.
    #[cfg(debug_assertions)]
    fn check_state(
        &mut self,
        rows: &Range<usize>,
        cols: &Range<usize>,
    ) -> Result<Option<Box<WholeState>>> {
        let sampled = self.journal.sample();
        let state = sampled.then(|| self.whole_state(rows, cols).map(Box::new));
        state.transpose()
    }

    #[cfg(debug_assertions)]
    fn whole_state(&self, rows: &Range<usize>, cols: &Range<usize>) -> Result<WholeState> {
        let area = cell_area(rows, cols, CHECK_MARGIN);
        let mut samples = self.samples.save(area, [true; 3], None)?;
        let (state, (sub_x, _)) = (&self.recon.block_decoded, self.subsampling());
        let first = [cols.start, rows.start].map(|cell| cell - cell % state.sb_size4());
        samples.keep_cells(|plane, x4, y4| {
            let sub_x = if plane == 0 { 0 } else { sub_x };
            let row = y4.checked_sub(first[1] >> state.sub_y(plane));
            let row = row.filter(|&row| row < state.plane_rows(plane));
            let col = x4.checked_sub(first[0] >> sub_x);
            let col = col.filter(|&col| col < state.sb_size4() >> sub_x);
            let cell = row.zip(col);
            cell.is_none_or(|(row, col)| state.raw_rows(plane)[row] >> col & 1 != 0)
        });
        Ok(WholeState {
            samples,
            cdfs: self.cdfs.clone(),
            coeff: self.coeff.clone(),
            mi_sizes: self.mi_sizes.clone(),
            block_decoded: self.recon.block_decoded.clone(),
            intra_facts: self.intra_facts.clone(),
            ref_mv_bank: self
                .inter
                .as_ref()
                .and_then(|inter| inter.tile.ref_mv_bank().cloned()),
            tip_records: self
                .inter
                .as_ref()
                .map(|inter| inter.tile.tip_records().to_vec())
                .unwrap_or_default(),
            warp: self
                .inter
                .as_ref()
                .map(|inter| inter.tile.warp_debug_state()),
            intrabc: self
                .inter
                .as_ref()
                .and_then(|inter| inter.tile.intrabc_debug_state()),
        })
    }
}

/// What the superblock row below reads of a coded superblock, taken from
/// one facade and published into another facade of the same tile: the
/// neighbour cells of its last luma 4x4 rows that the row window keeps, its
/// reconstruction, and its CDFs after its last leaf.
pub struct SuperblockEdge {
    rows: Range<usize>,
    cols: Range<usize>,
    cells: Cells,
    samples: Arc<Saved>,
    inter: Option<super::encoder_leaf::GridEdge>,
    cdfs: TileCdfSubset,
}

impl SuperblockEdge {
    /// Whether `other` holds the same reconstruction.
    #[must_use]
    pub fn same_reconstruction(&self, other: &Self) -> bool {
        self.samples == other.samples
    }

    /// The reconstruction, for [`IntraTileSyntax::import_samples`].
    pub(crate) fn samples(&self) -> Arc<Saved> {
        Arc::clone(&self.samples)
    }
}

impl IntraTileSyntax {
    /// The [`SuperblockEdge`] of the coded superblock of `root`; call it
    /// before the next superblock begins.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] for a node outside the frame.
    pub fn superblock_edge(&mut self, root: PartitionNode) -> Result<SuperblockEdge> {
        let (w, h) = root.dimensions()?;
        let (row4, col4) = (root.row4(), root.col4());
        let end = row4 + h / 4;
        let rows = end.saturating_sub(SB_ROW_WINDOW_ABOVE_ROWS).max(row4)..end;
        let cols = col4..col4 + w / 4;
        let mut cells = Cells::default();
        self.visit_cells(&rows, &cols, Some(&mut cells), &Cells::default());
        let area = (col4 * 4, row4 * 4, w, h);
        Ok(SuperblockEdge {
            samples: Arc::new(self.samples.save(area, [true; 3], None)?),
            inter: self
                .inter
                .as_ref()
                .map(|inter| inter.tile.edge(rows.clone(), cols.clone())),
            cdfs: self.cdfs.clone(),
            rows,
            cols,
            cells,
        })
    }

    /// Publishes `edge`, taken from another facade of the same tile, as if
    /// this facade had coded its superblock; call it after
    /// [`Self::begin_superblock`] of a superblock in the next superblock row,
    /// before any leaf of it. The CDFs stay.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Unsupported`] when the edge does not fit
    /// this facade's row windows.
    pub fn import_edge(&mut self, edge: &SuperblockEdge) -> Result<()> {
        self.intra_facts.grid_mut().enter_row(edge.rows.end);
        if !self.visit_cells(&edge.rows, &edge.cols, None, &edge.cells) {
            return Err(EncoderSyntaxError::Unsupported(
                "a superblock edge outside the row windows",
            ));
        }
        self.recon.set_leaf(None);
        self.samples.restore(&edge.samples)?;
        if let (Some(inter), Some(grid)) = (&mut self.inter, &edge.inter) {
            inter.tile.import_edge(grid);
        }
        Ok(())
    }

    /// Publishes the reconstruction of a superblock further up than the row
    /// above, which IntraBC copies from.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] for samples of another frame size.
    pub(crate) fn import_samples(&mut self, samples: &Saved) -> Result<()> {
        self.samples.restore(samples)
    }

    /// Sets the CDFs to those of `edge`, or with `blend` to three parts the
    /// current CDFs and one part those of `edge`; call it between superblocks.
    pub fn take_edge_cdfs(&mut self, edge: &SuperblockEdge, blend: bool) {
        if blend {
            self.cdfs.blend_three_to_one(&edge.cdfs);
        } else {
            self.cdfs.copy_from(&edge.cdfs);
        }
    }

    /// Whether `self` can be synced into parallel leaf-trial workers.
    #[must_use]
    pub(crate) const fn can_sync_for_trial(&self) -> bool {
        self.segments.is_none()
    }

    /// Baseline inter checkpoint of an untouched tile facade (`leaves = 1`).
    #[must_use]
    pub(crate) fn empty_inter_sync(&self) -> EmptyInterSync {
        EmptyInterSync(self.inter_snapshot((0, 0, 0, 0), None))
    }

    /// Snapshots `leaf`'s partition node on a worker facade.
    pub(crate) fn snapshot_leaf(&mut self, leaf: &super::LeafBlock) -> Result<SyntaxSnapshot> {
        self.snapshot(PartitionNode(
            leaf.call,
            leaf.frontier.chroma_ref_geometry(),
        ))
    }

    /// Saves causal state for `leaf` into `slot`: once per superblock for tile
    /// state outside the superblock, and a superblock-local delta per leaf.
    #[inline(never)]
    pub(crate) fn save_trial_sync(
        &mut self,
        leaf: &super::LeafBlock,
        need_inter: bool,
        empty: &EmptyInterSync,
        next_id: impl Fn() -> u64,
        slot: &mut Option<TrialSync>,
    ) -> Result<()> {
        let sb4 = self.sb_size4;
        let (sb_r, sb_c) = (
            leaf.row4() - leaf.row4() % sb4,
            leaf.col4() - leaf.col4() % sb4,
        );
        let sb_rows = sb_r..(sb_r + sb4).min(self.tile.0.end);
        let sb_cols = sb_c..(sb_c + sb4).min(self.tile.1.end);
        self.intra_facts.grid_mut().enter_row(sb_rows.start);
        let cur_palettes = self.mi_sizes.palettes_mut().len();
        let refresh_base = slot.as_ref().is_none_or(|s| {
            s.local_gen != self.journal.generation
                || s.sb_rows != sb_rows
                || s.sb_cols != sb_cols
                || cur_palettes < s.base_palettes
        });
        let sync = match slot {
            Some(s) => s,
            None => slot.insert(TrialSync::new(&self.cdfs, &self.recon.block_decoded, self)),
        };
        if refresh_base {
            let (x0, y0) = (
                (sb_c * 4).saturating_sub(16) & !7,
                (sb_r * 4).saturating_sub(16) & !7,
            );
            let border = (
                x0,
                y0,
                (sb_c + sb4 * 2) * 4 + 16 - x0,
                (sb_r + sb4) * 4 + 16 - y0,
            );
            sync.base_samples = Some(self.samples.save(
                border,
                [true; 3],
                sync.base_samples.take(),
            )?);
            sync.base_bd.clone_from(&self.recon.block_decoded);
            sync.base_coeff.clone_from(&self.coeff);
            sync.base_mi_sizes.clone_from(&self.mi_sizes);
            sync.base_intra_facts.clone_from(&self.intra_facts);
            let tile_area = (
                self.tile.1.start * 4,
                self.tile.0.start * 4,
                self.tile.1.len() * 4,
                self.tile.0.len() * 4,
            );
            sync.base_inter = self.inter_snapshot(tile_area, Some(&empty.0));
            sync.base_palettes = cur_palettes;
            sync.local_gen = self.journal.generation;
            sync.sb_rows = sb_rows.clone();
            sync.sb_cols = sb_cols.clone();
            sync.sb_id = next_id();
        }
        sync.leaf.clear();
        self.visit_cells(
            &sb_rows,
            &sb_cols,
            Some(&mut sync.leaf.cells),
            &Cells::default(),
        );
        let sb_area = (sb_c * 4, sb_r * 4, sb_cols.len() * 4, sb_rows.len() * 4);
        let coded = self.coded_planes(&sb_rows, &sb_cols);
        sync.leaf.samples = Some(
            self.samples
                .save(sb_area, coded, sync.leaf.samples.take())?,
        );
        let palettes = &self.mi_sizes.palettes_mut()[sync.base_palettes..];
        sync.leaf.palettes.extend_from_slice(palettes);
        let state = &self.recon.block_decoded;
        for (plane, rows) in block_decoded_rows(state, &sb_rows).into_iter().enumerate() {
            if !rows.is_empty() {
                sync.leaf
                    .block_decoded
                    .extend_from_slice(&state.raw_rows(plane)[rows]);
            }
        }
        sync.cdfs.copy_from(&self.cdfs);
        sync.has_inter = need_inter && self.inter.is_some();
        if sync.has_inter {
            sync.leaf_inter = self.inter_snapshot(sb_area, Some(&empty.0));
            sync.luma_only = self.inter.as_ref().is_some_and(|i| i.tile.luma_only);
        }
        sync.sdp = self.sdp;
        sync.delta_q = self.delta_q;
        sync.tools_qindex = self.tools.qindex;
        sync.scalar_trial = self.tools.scalar_trial;
        sync.flags = self.trial_flags();
        sync.palette_map.clone_from(&self.palette_map);
        sync.palette_unit.clone_from(&self.palette_unit);
        sync.call_id = next_id();
        Ok(())
    }

    /// Loads `sync` into a worker facade in place before evaluating leaf trials.
    #[inline(never)]
    pub(crate) fn load_trial_sync(&mut self, sync: &TrialSync, synced_sb: &mut u64) -> Result<()> {
        if *synced_sb != sync.sb_id {
            self.enter_inter_superblock(sync.sb_rows.start);
            self.intra_facts.grid_mut().enter_row(sync.sb_rows.start);
            self.samples
                .restore(sync.base_samples.as_ref().ok_or(STALE)?)?;
            self.recon.block_decoded.clone_from(&sync.base_bd);
            self.coeff.clone_from(&sync.base_coeff);
            self.mi_sizes.clone_from(&sync.base_mi_sizes);
            self.intra_facts.clone_from(&sync.base_intra_facts);
            self.inter_restore(&sync.base_inter);
            *synced_sb = sync.sb_id;
        }
        self.cdfs.copy_from(&sync.cdfs);
        if !self.visit_cells(&sync.sb_rows, &sync.sb_cols, None, &sync.leaf.cells) {
            return Err(STALE);
        }
        let palettes = self.mi_sizes.palettes_mut();
        palettes.truncate(sync.base_palettes);
        palettes.extend_from_slice(&sync.leaf.palettes);
        restore_block_decoded_rows(
            &mut self.recon.block_decoded,
            &sync.sb_rows,
            &sync.leaf.block_decoded,
        );
        self.samples
            .restore(sync.leaf.samples.as_ref().ok_or(STALE)?)?;
        if sync.has_inter {
            self.inter_restore(&sync.leaf_inter);
            if let Some(inter) = &mut self.inter {
                inter.tile.luma_only = sync.luma_only;
            }
        }
        self.recon.set_leaf(None);
        self.journal.clear();
        self.sdp = sync.sdp;
        self.delta_q = sync.delta_q;
        self.tools.qindex = sync.tools_qindex;
        self.tools.scalar_trial = sync.scalar_trial;
        if let Some(inter) = &mut self.inter {
            inter.tile.set_qindex(sync.tools_qindex);
        }
        self.set_trial_flags(sync.flags);
        self.palette_map.clone_from(&sync.palette_map);
        self.palette_unit.clone_from(&sync.palette_unit);
        Ok(())
    }

    const fn trial_flags(&self) -> TrialFlags {
        TrialFlags {
            cctx_leaf: self.cctx_leaf,
            fsc_leaf: self.fsc_leaf,
            dpcm_leaf: self.dpcm_leaf,
            next_dpcm: self.next_dpcm,
            lossless_tx_size_leaf: self.lossless_tx_size_leaf,
            next_lossless_tx_size: self.next_lossless_tx_size,
            skip_pixel_recon: self.skip_pixel_recon,
        }
    }

    fn set_trial_flags(&mut self, flags: TrialFlags) {
        self.cctx_leaf = flags.cctx_leaf;
        self.fsc_leaf = flags.fsc_leaf;
        self.dpcm_leaf = flags.dpcm_leaf;
        self.next_dpcm = flags.next_dpcm;
        self.lossless_tx_size_leaf = flags.lossless_tx_size_leaf;
        self.next_lossless_tx_size = flags.next_lossless_tx_size;
        self.skip_pixel_recon = flags.skip_pixel_recon;
    }
}

/// Baseline inter checkpoint of a fresh tile facade (`leaves = 1`).
pub(crate) struct EmptyInterSync(super::inter::InterSnapshot);

#[derive(Clone, Copy)]
struct TrialFlags {
    cctx_leaf: bool,
    fsc_leaf: bool,
    dpcm_leaf: [Option<splot_recon::DpcmDirection>; 2],
    next_dpcm: super::dpcm::Dpcm,
    lossless_tx_size_leaf: bool,
    next_lossless_tx_size: bool,
    skip_pixel_recon: bool,
}

/// Reusable two-tier causal state synced into parallel leaf-trial workers.
pub(crate) struct TrialSync {
    pub(crate) sb_id: u64,
    pub(crate) call_id: u64,
    local_gen: u64,
    sb_rows: Range<usize>,
    sb_cols: Range<usize>,
    base_samples: Option<Saved>,
    base_bd: TileBlockDecodedState,
    base_coeff: super::TileCoeffContextState,
    base_mi_sizes: super::TileMiSizeState,
    base_intra_facts: super::TileIntraFactsState,
    base_inter: super::inter::InterSnapshot,
    base_palettes: usize,
    leaf: Buffers,
    cdfs: TileCdfSubset,
    leaf_inter: super::inter::InterSnapshot,
    has_inter: bool,
    luma_only: bool,
    sdp: super::SdpPartitionState,
    delta_q: super::delta_q::DeltaQ,
    tools_qindex: u32,
    scalar_trial: bool,
    flags: TrialFlags,
    palette_map: Vec<u8>,
    palette_unit: Vec<u8>,
}

impl TrialSync {
    fn new(cdfs: &TileCdfSubset, bd: &TileBlockDecodedState, s: &IntraTileSyntax) -> Self {
        Self {
            sb_id: 0,
            call_id: 0,
            local_gen: u64::MAX,
            sb_rows: 0..0,
            sb_cols: 0..0,
            base_samples: None,
            base_bd: bd.clone(),
            base_coeff: s.coeff.clone(),
            base_mi_sizes: s.mi_sizes.clone(),
            base_intra_facts: s.intra_facts.clone(),
            base_inter: None,
            base_palettes: 0,
            leaf: Buffers::default(),
            cdfs: cdfs.clone(),
            leaf_inter: None,
            has_inter: false,
            luma_only: false,
            sdp: s.sdp,
            delta_q: s.delta_q,
            tools_qindex: s.tools.qindex,
            scalar_trial: s.tools.scalar_trial,
            flags: s.trial_flags(),
            palette_map: Vec::new(),
            palette_unit: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_rows_keep_every_entry_of_each_row_length() {
        for len in 3..=ROW_LEN {
            let row: Vec<u16> = (1..=len as u16).collect();
            let mut saved = SavedRow::default();
            saved.load(&row);
            let mut restored = vec![0; len];
            saved.store(&mut restored);
            assert_eq!(restored, row);
        }
    }
}
