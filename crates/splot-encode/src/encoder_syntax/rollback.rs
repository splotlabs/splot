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
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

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

    /// The parts of the table that hold the first and the last entry.
    fn parts(&self) -> [usize; 2] {
        let first = self.slot as usize;
        [first, first + usize::from(self.len).saturating_sub(1)].map(|entry| entry / CDF_PART)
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
    /// A stamp for each [`CDF_PART`] entries of the table; it names their
    /// contents after [`Self::stamp`].
    parts: Vec<u64>,
    /// For each stamped row the stamp it gave its parts, and theirs before.
    parts_before: Vec<(u64, [u64; 2])>,
    #[cfg(debug_assertions)]
    snapshots: u32,
}

/// The entries of a part of the CDF table that has a stamp.
const CDF_PART: usize = 64;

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
            parts: vec![0; cdfs.rows_span().1.div_ceil(CDF_PART)],
            parts_before: Vec::new(),
            #[cfg(debug_assertions)]
            snapshots: 0,
        }
    }

    /// Gives the parts of the rows logged since the last call the stamp
    /// `stamp`, so that the stamps name the current contents of the table.
    pub(super) fn stamp(&mut self, stamp: u64) {
        for row in &self.rows[self.parts_before.len()..self.len] {
            let parts = row.parts();
            let before = parts.map(|part| self.parts[part]);
            self.parts_before.push((stamp, before));
            for part in parts {
                self.parts[part] = stamp;
            }
        }
        self.next_epoch();
    }

    /// Makes `to`, the table of this journal, equal to `from`, the stamped
    /// table of the journal `other`; copies only parts with other stamps
    /// unless `whole`. No mark of this journal is live after.
    pub(super) fn copy(
        &mut self,
        to: &mut TileCdfSubset,
        (other, from): (&Self, &TileCdfSubset),
        whole: bool,
    ) {
        if whole {
            to.copy_from(from);
        } else if self.parts != other.parts {
            to.copy_parts(from, CDF_PART, |part| self.parts[part] != other.parts[part]);
        }
        self.parts.copy_from_slice(&other.parts);
        self.clear();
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
        self.parts_before.clear();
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
        self.unstamp(mark);
        self.len = self.len.min(mark);
        self.next_epoch();
        Ok(())
    }

    /// Puts the stamps from before the rows after `mark` back. The rows before
    /// `mark` that got the same stamp as one after it lose it too: it names
    /// contents that the table no longer has.
    fn unstamp(&mut self, mark: usize) {
        let mut undone = 0;
        while let Some(&(stamp, before)) = self.parts_before.last()
            && (self.parts_before.len() > mark || stamp == undone)
        {
            undone = stamp;
            self.parts_before.pop();
            let parts = self.rows[self.parts_before.len()].parts();
            for (part, before) in parts.into_iter().zip(before) {
                self.parts[part] = before;
            }
        }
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
    pub(super) fn sample(&mut self) -> bool {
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

/// The unused buffers for the snapshots that a facade lends to other threads.
#[derive(Clone, Default)]
pub(super) struct Lent(Arc<Mutex<Vec<Buffers>>>);

impl Lent {
    fn lock(&self) -> MutexGuard<'_, Vec<Buffers>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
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
    stamps: Stamped,
    region: Arc<Region>,
    #[cfg(debug_assertions)]
    check: Option<Box<WholeState>>,
}

/// How a rollback puts the cell stamps back.
#[derive(Clone, Copy)]
enum Stamped {
    /// To this mark.
    At((usize, u64)),
    /// With this version in every cell of the region, for a [`IntraTileSyntax::snapshot_since`].
    Since(u64),
}

/// What a [`SyntaxSnapshot`] saves besides the CDFs and the SDP state. It
/// never changes, and lives as long as the last snapshot that holds it.
struct Region {
    rows: Range<usize>,
    cols: Range<usize>,
    /// The palettes before the node; [`Buffers::palettes`] follow them.
    palettes: usize,
    buffers: Buffers,
    /// Where the buffers go when another thread drops this region.
    home: Option<Lent>,
    inter: super::inter::InterSnapshot,
    /// The segment counters and active leaf segment.
    segment: super::segment::SegmentSnapshot,
}

impl Drop for Region {
    fn drop(&mut self) {
        let mut buffers = core::mem::take(&mut self.buffers);
        buffers.clear();
        match &self.home {
            Some(home) => home.lock().push(buffers),
            None => {
                let _ = SPARE_BUFFERS.try_with(|spare| spare.borrow_mut().push(buffers));
            }
        }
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
        self.save_since(start, node, Buffers::take())
    }

    fn save_since(
        &mut self,
        start: &SyntaxSnapshot,
        node: PartitionNode,
        mut buffers: Buffers,
    ) -> Result<SyntaxSnapshot> {
        self.check_live(start)?;
        self.journal
            .rows_since(&mut self.cdfs, start.mark, &mut buffers.rows)?;
        self.save(node, start.mark, buffers, Some(start))
    }

    /// [`Self::snapshot_since`] for [`Self::adopt_end`] on another thread.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] when `start` is no longer live.
    pub(crate) fn snapshot_to_lend(
        &mut self,
        start: &SyntaxSnapshot,
        node: PartitionNode,
    ) -> Result<SyntaxSnapshot> {
        let buffers = self.lent.lock().pop().unwrap_or_default();
        let mut end = self.save_since(start, node, buffers)?;
        if let Some(region) = Arc::get_mut(&mut end.region) {
            region.home = Some(self.lent.clone());
        }
        Ok(end)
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
            stamps: start.stamps,
            region: Arc::clone(&start.region),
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
        let kept = matches!(snapshot.stamps, Stamped::At(mark) if self.stamps.holds(mark));
        self.journal.rollback(&mut self.cdfs, snapshot.mark)?;
        self.sdp = snapshot.sdp;
        self.recon.set_leaf(None);
        if !kept {
            self.restore_region(snapshot)?;
        }
        self.inter_restore(&snapshot.region.inter, kept);
        self.restore_segment(snapshot.region.segment);
        #[cfg(debug_assertions)]
        if let Some(whole) = &snapshot.check
            && **whole != self.whole_state(&snapshot.region.rows, &snapshot.region.cols)?
        {
            return Err(EncoderSyntaxError::Rule {
                stage: "rollback",
                source: "a rollback that differs from the saved state".into(),
            });
        }
        Ok(())
    }

    /// Puts back what the leaves in the region of `snapshot` changed.
    fn restore_region(&mut self, snapshot: &SyntaxSnapshot) -> Result<()> {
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
        match snapshot.stamps {
            Stamped::At(mark) => self.stamps.restore(mark),
            Stamped::Since(version) => self.stamps.change(&region.rows, &region.cols, version),
        }
        self.samples.restore(saved.samples.as_ref().ok_or(STALE)?)
    }

    /// Whether another facade can copy the state of `snapshot`.
    #[must_use]
    pub(crate) const fn can_share(&self, snapshot: &SyntaxSnapshot) -> bool {
        self.segments.is_none() && matches!(snapshot.stamps, Stamped::At(_))
    }

    /// The snapshot `start` of another facade as one of this facade, whose
    /// state is that of `start`.
    pub(super) fn adopt(&mut self, start: &SyntaxSnapshot) -> SyntaxSnapshot {
        self.sdp = start.sdp;
        SyntaxSnapshot {
            stamps: Stamped::At(self.stamps.mark()),
            ..self.adopt_end(start)
        }
    }

    /// The state `end` after a shape, a [`Self::snapshot_to_lend`] of another facade that coded it
    /// from the state of this one.
    pub(crate) fn adopt_end(&mut self, end: &SyntaxSnapshot) -> SyntaxSnapshot {
        SyntaxSnapshot {
            generation: self.journal.generation,
            mark: self.journal.mark(),
            sdp: end.sdp,
            stamps: end.stamps,
            region: Arc::clone(&end.region),
            #[cfg(debug_assertions)]
            check: None,
        }
    }

    fn check_live(&self, snapshot: &SyntaxSnapshot) -> Result<()> {
        if snapshot.generation == self.journal.generation && snapshot.mark <= self.journal.len {
            Ok(())
        } else {
            Err(STALE)
        }
    }

    /// The luma 4x4 rows and columns of the cells and samples that the leaves
    /// under `node` change: the node and its chroma reference block, which
    /// every chroma block of such a leaf lies in, from the 8x8 origin.
    pub(super) fn node_cells(&self, node: PartitionNode) -> Result<(Range<usize>, Range<usize>)> {
        let (w, h) = node.dimensions()?;
        let chroma = node.chroma_ref();
        let size = chroma.size();
        let (n4w, n4h) = (size.num_4x4_wide(), size.num_4x4_high());
        let (sub_x, sub_y) = self.subsampling();
        Ok((
            node.row4().min(chroma.row()) & !sub_y..(node.row4() + h / 4).max(chroma.row() + n4h),
            node.col4().min(chroma.col()) & !sub_x..(node.col4() + w / 4).max(chroma.col() + n4w),
        ))
    }

    fn save(
        &mut self,
        node: PartitionNode,
        mark: usize,
        mut buffers: Buffers,
        since: Option<&SyntaxSnapshot>,
    ) -> Result<SyntaxSnapshot> {
        let (w, h) = node.dimensions()?;
        let (x, y) = (node.col4() * 4, node.row4() * 4);
        let (rows, cols) = self.node_cells(node)?;
        self.stamp_planned()?;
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
            stamps: match since {
                Some(_) => Stamped::Since(self.stamps.version),
                None => Stamped::At(self.stamps.mark()),
            },
            region: Arc::new(Region {
                rows,
                cols,
                palettes,
                buffers,
                home: None,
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
    pub(super) fn subsampling(&self) -> (usize, usize) {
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
        Ok(WholeState {
            samples: self.coded_samples(&self.samples, (rows, cols), CHECK_MARGIN)?,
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

    /// The part of `samples` in the luma 4x4 `rows` x `cols`, widened by
    /// `margin`, zero where this facade has no coded block.
    #[cfg(debug_assertions)]
    pub(super) fn coded_samples(
        &self,
        samples: &super::Samples,
        (rows, cols): (&Range<usize>, &Range<usize>),
        margin: usize,
    ) -> Result<Saved> {
        let mut samples = samples.save(cell_area(rows, cols, margin), [true; 3], None)?;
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
        Ok(samples)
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
