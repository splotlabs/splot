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
//! superblock-sized and saved whole. A snapshot enters the node's superblock
//! row in every windowed grid first, so no trial moves a window.

use core::cell::RefCell;
use core::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use splot_recon::{PlaneId, PlaneRect};

use super::samples::TileSamples;
use super::{EncoderSyntaxError, IntraTileSyntax, PartitionNode, Result, rule};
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

/// The offset and the length of a row in the table of the tile CDFs.
type RowSpan = (usize, usize);

fn row_at(cdfs: &mut TileCdfSubset, (offset, len): RowSpan) -> Result<&mut [u16]> {
    cdfs.encoder_row_at(offset, len).ok_or(STALE)
}

/// The contents each CDF row had when a trial first reached it after the
/// latest mark; a rollback copies back only those rows.
///
/// A row is logged once per epoch, and every mark and rollback starts one, so
/// the journal past any live mark holds each row reached since then with its
/// contents at the mark as the oldest entry.
pub(super) struct CdfJournal {
    entries: Vec<RowSpan>,
    saved: Vec<u16>,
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
            entries: Vec::new(),
            saved: Vec::new(),
            stamps: vec![0; cdfs.rows_span().1],
            epoch: 0,
            generation: 0,
            recording: false,
            #[cfg(debug_assertions)]
            snapshots: 0,
        }
    }

    /// Whether rollback snapshots are currently recording modified CDF rows.
    #[inline]
    pub(super) const fn is_recording(&self) -> bool {
        self.recording
    }

    /// Logs `row` of the table at `base`, unless this epoch has.
    #[inline]
    pub(super) fn log(&mut self, base: usize, row: &[u16]) {
        if !self.recording {
            return;
        }
        let slot = row.as_ptr().addr().wrapping_sub(base) / size_of::<u16>();
        if let Some(stamp) = self.stamps.get_mut(slot) {
            if *stamp == self.epoch {
                return;
            }
            *stamp = self.epoch;
        }
        self.entries.push((slot, row.len()));
        self.saved.extend_from_slice(row);
    }

    /// Forgets every mark.
    pub(super) fn clear(&mut self) {
        self.entries.clear();
        self.saved.clear();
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

    pub(super) fn mark(&mut self) -> usize {
        self.recording = true;
        self.next_epoch();
        self.entries.len()
    }

    pub(super) fn rollback(&mut self, cdfs: &mut TileCdfSubset, mark: usize) -> Result<()> {
        while self.entries.len() > mark {
            let Some(span) = self.entries.pop() else {
                break;
            };
            let start = self.saved.len().checked_sub(span.1).ok_or(STALE)?;
            row_at(cdfs, span)?.copy_from_slice(&self.saved[start..]);
            self.saved.truncate(start);
        }
        self.next_epoch();
        Ok(())
    }

    /// Appends each row reached since `mark` once, with its current contents.
    fn rows_since(
        &mut self,
        cdfs: &mut TileCdfSubset,
        mark: usize,
        (spans, rows): (&mut Vec<RowSpan>, &mut Vec<u16>),
    ) -> Result<()> {
        self.next_epoch();
        for &span in self.entries.iter().skip(mark) {
            if let Some(stamp) = self.stamps.get_mut(span.0) {
                if *stamp == self.epoch {
                    continue;
                }
                *stamp = self.epoch;
            }
            spans.push(span);
            rows.extend_from_slice(row_at(cdfs, span)?);
        }
        self.next_epoch();
        Ok(())
    }

    /// Writes rows from [`Self::rows_since`] back, logging each.
    fn replay(
        &mut self,
        cdfs: &mut TileCdfSubset,
        spans: &[RowSpan],
        mut rows: &[u16],
    ) -> Result<()> {
        let (base, _) = cdfs.rows_span();
        for &span in spans {
            let row = row_at(cdfs, span)?;
            self.log(base, row);
            let (saved, rest) = rows.split_at_checked(row.len()).ok_or(STALE)?;
            row.copy_from_slice(saved);
            rows = rest;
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

/// The samples of one rectangle of each plane, in plane order.
#[derive(Default, PartialEq)]
pub(crate) struct Samples {
    rects: Vec<(PlaneId, PlaneRect)>,
    data: Vec<u16>,
}

/// The variable-size contents of a snapshot. A dropped set is empty and
/// waits on its thread for the next snapshot, so a search allocates only
/// for its deepest nesting.
#[derive(Default)]
struct Buffers {
    spans: Vec<RowSpan>,
    rows: Vec<u16>,
    cells: Cells,
    palettes: Vec<LumaPalette>,
    block_decoded: Vec<u64>,
    samples: Samples,
}

std::thread_local! {
    static SPARE_BUFFERS: RefCell<Vec<Buffers>> = const { RefCell::new(Vec::new()) };
}

impl Buffers {
    fn take() -> Self {
        SPARE_BUFFERS.with_borrow_mut(Vec::pop).unwrap_or_default()
    }

    fn clear(&mut self) {
        self.spans.clear();
        self.rows.clear();
        self.cells.bytes.clear();
        self.cells.intra_facts.clear();
        self.cells.collocated.clear();
        self.palettes.clear();
        self.block_decoded.clear();
        self.samples.rects.clear();
        self.samples.data.clear();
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
    /// The samples of the snapshot cells widened by [`CHECK_MARGIN`].
    samples: Samples,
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
        let forward = (&mut buffers.spans, &mut buffers.rows);
        self.journal
            .rows_since(&mut self.cdfs, start.mark, forward)?;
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
        if !start.region.buffers.spans.is_empty() {
            return Err(STALE);
        }
        Ok(SyntaxSnapshot {
            generation: start.generation,
            mark: self.journal.mark(),
            sdp: self.sdp,
            region: Rc::clone(&start.region),
            #[cfg(debug_assertions)]
            check: self.check_state(&start.region.rows, &start.region.cols),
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
        self.journal
            .replay(&mut self.cdfs, &saved.spans, &saved.rows)?;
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
        self.samples.restore(&saved.samples)?;
        self.inter_restore(&region.inter);
        self.restore_segment(region.segment);
        #[cfg(debug_assertions)]
        if snapshot
            .check
            .as_ref()
            .is_some_and(|whole| **whole != self.whole_state(&region.rows, &region.cols))
        {
            return Err(EncoderSyntaxError::Rule {
                stage: "rollback",
                source: "a rollback that differs from the saved state".into(),
            });
        }
        Ok(())
    }

    fn check_live(&self, snapshot: &SyntaxSnapshot) -> Result<()> {
        if snapshot.generation == self.journal.generation
            && snapshot.mark <= self.journal.entries.len()
        {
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
        self.samples
            .save(area, (sub_x, sub_y), &mut buffers.samples)?;
        #[cfg(debug_assertions)]
        let check = self.check_state(&rows, &cols);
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
    fn check_state(&mut self, rows: &Range<usize>, cols: &Range<usize>) -> Option<Box<WholeState>> {
        let sampled = self.journal.sample();
        sampled.then(|| Box::new(self.whole_state(rows, cols)))
    }

    #[cfg(debug_assertions)]
    fn whole_state(&self, rows: &Range<usize>, cols: &Range<usize>) -> WholeState {
        let mut samples = Samples::default();
        let area = cell_area(rows, cols, CHECK_MARGIN);
        let _ = self.samples.save(area, self.subsampling(), &mut samples);
        WholeState {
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
        }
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
    samples: Arc<Samples>,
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
    pub(crate) fn samples(&self) -> Arc<Samples> {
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
        let (mut cells, mut samples) = (Cells::default(), Samples::default());
        self.visit_cells(&rows, &cols, Some(&mut cells), &Cells::default());
        let area = (col4 * 4, row4 * 4, w, h);
        self.samples.save(area, self.subsampling(), &mut samples)?;
        Ok(SuperblockEdge {
            samples: Arc::new(samples),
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
    pub(crate) fn import_samples(&mut self, samples: &Arc<Samples>) -> Result<()> {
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

impl TileSamples {
    /// Appends the samples of the luma rectangle `(x, y, width, height)`, clipped
    /// to storage, to `samples`. In a subsampled axis the chroma rectangle starts at the 8-sample
    /// luma origin, which a has-chroma leaf at an odd 4x4 position codes.
    fn save(
        &self,
        (x, y, w, h): (usize, usize, usize, usize),
        (sub_x, sub_y): (usize, usize),
        samples: &mut Samples,
    ) -> Result<()> {
        let planes = if self.workspace.info().pixel_format().is_monochrome() {
            1
        } else {
            3
        };
        for (plane, (sx, sy)) in [
            (PlaneId::Y, (0, 0)),
            (PlaneId::U, (sub_x, sub_y)),
            (PlaneId::V, (sub_x, sub_y)),
        ]
        .into_iter()
        .take(planes)
        {
            let size = self
                .workspace
                .plane(plane)
                .map_err(rule("snapshot plane"))?
                .storage_size();
            let (px, py) = ((x & !(4 * sx)) >> sx, (y & !(4 * sy)) >> sy);
            let pw = (x + w)
                .div_ceil(1 << sx)
                .min(size.width())
                .saturating_sub(px);
            let ph = (y + h)
                .div_ceil(1 << sy)
                .min(size.height())
                .saturating_sub(py);
            if pw == 0 || ph == 0 {
                continue;
            }
            let rect = PlaneRect::new(px, py, pw, ph).map_err(rule("snapshot rect"))?;
            samples.data.reserve(pw * ph);
            for row in self
                .workspace
                .rect_rows(plane, rect)
                .map_err(rule("snapshot rows"))?
            {
                samples.data.extend_from_slice(row);
            }
            samples.rects.push((plane, rect));
        }
        Ok(())
    }

    /// Puts what [`Self::save`] appended back.
    fn restore(&mut self, samples: &Samples) -> Result<()> {
        let mut data = &samples.data[..];
        for &(plane, rect) in &samples.rects {
            let len = rect.width() * rect.height();
            let (saved, rest) = data.split_at_checked(len).ok_or(STALE)?;
            data = rest;
            self.workspace
                .write_rect_with(self.backend, plane, rect, saved, rect.width())
                .map_err(rule("restore rows"))?;
        }
        Ok(())
    }
}
