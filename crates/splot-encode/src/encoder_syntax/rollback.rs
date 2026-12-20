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

use core::ops::Range;

use splot_recon::{PlaneId, PlaneRect};

use super::intra::Recon;
use super::{EncoderSyntaxError, IntraTileSyntax, PartitionNode, Result, rule};
use splot_decode::codec_shared::tile::SB_ROW_WINDOW_ABOVE_ROWS;
use splot_decode::codec_shared::tile_payload::block_decoded_state::TileBlockDecodedState;
use splot_decode::codec_shared::tile_payload::cdf::coeff_context::CoeffBaseSelection;
use splot_decode::codec_shared::tile_payload::cdf::{
    CoeffBaseRow, CoeffCdfSelector, TileCdfSelector, TileCdfSubset,
};
use splot_decode::codec_shared::tile_payload::intra_joint_modes::{
    CollocatedLuma, IntraFacts, LumaPalette,
};

const BLOCK_DECODED_MAX_PLANES: usize = 3;

struct BlockDecodedSnapshot {
    ranges: [(u8, u8); BLOCK_DECODED_MAX_PLANES],
    words: BlockDecodedWords,
}

enum BlockDecodedWords {
    Inline([u64; 8]),
    Heap(Vec<u64>),
}

#[inline]
fn snapshot_block_decoded_rows(
    state: &TileBlockDecodedState,
    luma_rows: &Range<usize>,
) -> BlockDecodedSnapshot {
    let mut ranges = [(0u8, 0u8); BLOCK_DECODED_MAX_PLANES];
    let mut total = 0usize;
    let sb_mask = state.sb_size4().saturating_sub(1);
    let num_planes = state.num_planes();
    for (plane, range) in ranges.iter_mut().enumerate().take(num_planes) {
        let sub_y = state.sub_y(plane);
        let limit = state.plane_rows(plane);
        let (start, end) = if luma_rows.is_empty() || limit == 0 {
            (0, 0)
        } else {
            let y0 = (luma_rows.start & sb_mask) >> sub_y;
            let y1 = ((((luma_rows.end - 1) & sb_mask) >> sub_y) + 1).min(limit);
            if y0 <= y1 { (y0, y1) } else { (0, limit) }
        };
        *range = (start as u8, end as u8);
        total += end - start;
    }
    let mut words = if total <= 8 {
        BlockDecodedWords::Inline([0; 8])
    } else {
        BlockDecodedWords::Heap(Vec::with_capacity(total))
    };
    let mut pos = 0usize;
    for (plane, &(start, end)) in ranges.iter().enumerate().take(num_planes) {
        let slice = &state.raw_rows(plane)[usize::from(start)..usize::from(end)];
        match &mut words {
            BlockDecodedWords::Inline(buf) => {
                buf[pos..pos + slice.len()].copy_from_slice(slice);
                pos += slice.len();
            }
            BlockDecodedWords::Heap(vec) => vec.extend_from_slice(slice),
        }
    }
    BlockDecodedSnapshot { ranges, words }
}

#[inline]
fn restore_block_decoded_rows(state: &mut TileBlockDecodedState, snapshot: &BlockDecodedSnapshot) {
    let words = match &snapshot.words {
        BlockDecodedWords::Inline(buf) => buf.as_slice(),
        BlockDecodedWords::Heap(vec) => vec.as_slice(),
    };
    let mut pos = 0usize;
    for (plane, &(start, end)) in snapshot.ranges.iter().enumerate().take(state.num_planes()) {
        let dst = &mut state.raw_rows_mut(plane)[usize::from(start)..usize::from(end)];
        dst.copy_from_slice(&words[pos..pos + dst.len()]);
        pos += dst.len();
    }
}

/// A CDF row of the tile, by the accessor that reaches it.
#[derive(Clone, Copy, Debug)]
pub(super) enum CdfRow {
    Tile(TileCdfSelector),
    Coeff(CoeffCdfSelector),
    Base(CoeffBaseSelection, usize, usize),
    Br(usize, bool, usize),
}

impl CdfRow {
    fn get(self, cdfs: &mut TileCdfSubset) -> Result<&mut [u16]> {
        match self {
            Self::Tile(selector) => cdfs.encoder_row_mut(selector).map_err(rule("CDF row")),
            Self::Coeff(selector) => cdfs
                .coeff_rows_mut()
                .row_mut(selector)
                .map_err(rule("coeff_base_eob row")),
            Self::Base(selection, tx_size, quantizer) => Ok(
                match cdfs
                    .coeff_rows_mut()
                    .base_row(selection, tx_size, quantizer)
                    .map_err(rule("coeff_base row"))?
                {
                    CoeffBaseRow::Base(row) => row.as_mut_slice(),
                    CoeffBaseRow::Lf(row) => row.as_mut_slice(),
                },
            ),
            Self::Br(plane, is_lf, ctx) => cdfs
                .coeff_rows_mut()
                .br_row(plane, is_lf, ctx)
                .map(<[u16; _]>::as_mut_slice)
                .map_err(rule("coeff_br row")),
        }
    }
}

/// The contents each CDF row had when a trial first reached it after the
/// latest mark; a rollback copies back only those rows.
///
/// A row is logged once per epoch, and every mark and rollback starts one, so
/// the journal past any live mark holds each row reached since then with its
/// contents at the mark as the oldest entry.
pub(super) struct CdfJournal {
    entries: Vec<(CdfRow, usize)>,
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

    /// The row of `key`, logged first.
    fn row<'a>(&mut self, cdfs: &'a mut TileCdfSubset, key: CdfRow) -> Result<&'a mut [u16]> {
        let recording = self.recording;
        let base = if recording { cdfs.rows_span().0 } else { 0 };
        let row = key.get(cdfs)?;
        if recording {
            self.log(base, key, row);
        }
        Ok(row)
    }

    /// Logs `row`, the row of `key` in the table at `base`, unless this epoch has.
    #[inline]
    pub(super) fn log(&mut self, base: usize, key: CdfRow, row: &[u16]) {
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
        self.entries.push((key, self.saved.len()));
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
            let Some((key, start)) = self.entries.pop() else {
                break;
            };
            let row = key.get(cdfs)?;
            row.copy_from_slice(self.saved.get(start..start + row.len()).ok_or(STALE)?);
            self.saved.truncate(start);
        }
        self.next_epoch();
        Ok(())
    }

    /// Each row reached since `mark` once, with its current contents.
    fn rows_since(
        &mut self,
        cdfs: &mut TileCdfSubset,
        mark: usize,
    ) -> Result<(Vec<CdfRow>, Vec<u16>)> {
        self.next_epoch();
        let (base, _) = cdfs.rows_span();
        let (mut keys, mut rows) = (Vec::new(), Vec::new());
        for index in mark..self.entries.len() {
            let key = self.entries[index].0;
            let row = key.get(cdfs)?;
            let slot = row.as_ptr().addr().wrapping_sub(base) / size_of::<u16>();
            if let Some(stamp) = self.stamps.get_mut(slot) {
                if *stamp == self.epoch {
                    continue;
                }
                *stamp = self.epoch;
            }
            keys.push(key);
            rows.extend_from_slice(row);
        }
        self.next_epoch();
        Ok((keys, rows))
    }

    /// Writes rows from [`Self::rows_since`] back, logging each.
    fn replay(&mut self, cdfs: &mut TileCdfSubset, keys: &[CdfRow], rows: &[u16]) -> Result<()> {
        let mut rows = rows;
        for &key in keys {
            let row = self.row(cdfs, key)?;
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
    forward: (Vec<CdfRow>, Vec<u16>),
    rows: Range<usize>,
    cols: Range<usize>,
    cells: Cells,
    palettes: (usize, Vec<LumaPalette>),
    block_decoded: BlockDecodedSnapshot,
    sdp: super::SdpPartitionState,
    samples: Vec<(PlaneId, PlaneRect, Vec<u16>)>,
    inter: super::inter::InterSnapshot,
    /// The segment counters and active leaf segment.
    segment: super::segment::SegmentSnapshot,
    #[cfg(debug_assertions)]
    check: Option<Box<WholeState>>,
}

/// Every piece of state a snapshot saves only in part.
#[cfg(debug_assertions)]
#[derive(PartialEq)]
struct WholeState {
    /// The samples of the snapshot cells widened by [`CHECK_MARGIN`].
    samples: Vec<(PlaneId, PlaneRect, Vec<u16>)>,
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
        self.save(node, mark, (Vec::new(), Vec::new()), None, None)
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
        let forward = self.journal.rows_since(&mut self.cdfs, start.mark)?;
        self.save(
            node,
            start.mark,
            forward,
            Some(&start.inter),
            Some(start.palettes.0),
        )
    }

    /// Puts a [`Self::snapshot`] back.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] when the snapshot is no longer live.
    pub fn restore(&mut self, snapshot: &SyntaxSnapshot) -> Result<()> {
        self.check_live(snapshot)?;
        self.journal.rollback(&mut self.cdfs, snapshot.mark)?;
        let (keys, rows) = &snapshot.forward;
        self.journal.replay(&mut self.cdfs, keys, rows)?;
        if !self.visit_cells(&snapshot.rows, &snapshot.cols, None, &snapshot.cells) {
            return Err(STALE);
        }
        let palettes = self.mi_sizes.palettes_mut();
        palettes.truncate(snapshot.palettes.0);
        palettes.extend_from_slice(&snapshot.palettes.1);
        restore_block_decoded_rows(&mut self.recon.block_decoded, &snapshot.block_decoded);
        self.sdp = snapshot.sdp;
        self.recon
            .restore_samples(self.backend, &snapshot.samples)?;
        self.inter_restore(&snapshot.inter);
        self.restore_segment(snapshot.segment);
        #[cfg(debug_assertions)]
        if snapshot
            .check
            .as_ref()
            .is_some_and(|whole| **whole != self.whole_state(&snapshot.rows, &snapshot.cols))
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
        forward: (Vec<CdfRow>, Vec<u16>),
        since: Option<&super::inter::InterSnapshot>,
        palettes_since: Option<usize>,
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
        let mut cells = Cells::default();
        self.visit_cells(&rows, &cols, Some(&mut cells), &Cells::default());
        let samples = self
            .recon
            .save_samples(cell_area(&rows, &cols, 0), (sub_x, sub_y))?;
        #[cfg(debug_assertions)]
        let check = self
            .journal
            .sample()
            .then(|| Box::new(self.whole_state(&rows, &cols)));
        let palettes = {
            let all = self.mi_sizes.palettes_mut();
            match palettes_since {
                Some(kept) if kept <= all.len() => (kept, all[kept..].to_vec()),
                _ => (all.len(), Vec::new()),
            }
        };
        let block_decoded = snapshot_block_decoded_rows(&self.recon.block_decoded, &rows);
        Ok(SyntaxSnapshot {
            generation: self.journal.generation,
            mark,
            forward,
            rows,
            cols,
            cells,
            palettes,
            block_decoded,
            sdp: self.sdp,
            samples,
            inter: self.inter_snapshot((x, y, w, h), since),
            segment: self.segment_snapshot(),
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

    #[cfg(debug_assertions)]
    fn whole_state(&self, rows: &Range<usize>, cols: &Range<usize>) -> WholeState {
        WholeState {
            samples: self
                .recon
                .save_samples(cell_area(rows, cols, CHECK_MARGIN), self.subsampling())
                .unwrap_or_default(),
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
    samples: Vec<(PlaneId, PlaneRect, Vec<u16>)>,
    inter: Option<super::encoder_leaf::GridEdge>,
    cdfs: TileCdfSubset,
}

impl SuperblockEdge {
    /// Whether `other` holds the same reconstruction.
    #[must_use]
    pub fn same_reconstruction(&self, other: &Self) -> bool {
        self.samples == other.samples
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
        Ok(SuperblockEdge {
            samples: self
                .recon
                .save_samples((col4 * 4, row4 * 4, w, h), self.subsampling())?,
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
        self.recon.restore_samples(self.backend, &edge.samples)?;
        if let (Some(inter), Some(grid)) = (&mut self.inter, &edge.inter) {
            inter.tile.import_edge(grid);
        }
        Ok(())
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

impl Recon {
    /// The samples of the luma rectangle `(x, y, width, height)`, clipped to
    /// storage. In a subsampled axis the chroma rectangle starts at the 8-sample
    /// luma origin, which a has-chroma leaf at an odd 4x4 position codes.
    fn save_samples(
        &self,
        (x, y, w, h): (usize, usize, usize, usize),
        (sub_x, sub_y): (usize, usize),
    ) -> Result<Vec<(PlaneId, PlaneRect, Vec<u16>)>> {
        let mut samples = Vec::with_capacity(3);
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
            let mut saved = Vec::with_capacity(pw * ph);
            for row in self
                .workspace
                .rect_rows(plane, rect)
                .map_err(rule("snapshot rows"))?
            {
                saved.extend_from_slice(row);
            }
            samples.push((plane, rect, saved));
        }
        Ok(samples)
    }

    /// Puts [`Self::save_samples`] back and drops the planned leaf.
    fn restore_samples(
        &mut self,
        backend: splot_core::simd::SimdBackend,
        samples: &[(PlaneId, PlaneRect, Vec<u16>)],
    ) -> Result<()> {
        self.set_leaf(None);
        for (plane, rect, samples) in samples {
            self.workspace
                .write_rect_with(backend, *plane, *rect, samples, rect.width())
                .map_err(rule("restore rows"))?;
        }
        Ok(())
    }
}
