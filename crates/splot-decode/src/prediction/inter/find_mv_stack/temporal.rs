// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use fearless_simd::{Simd, f32x4, i32x4, prelude::*, u8x16, u32x4};
use splot_core::headers::frame::{RESTRICTED_ORDER_HINT, ReferenceOrder, ReferenceOrderEntry};
use splot_core::simd::SimdBackend;
use splot_recon::math::{round2_signed, round2_signed_i32};
use std::ops::Range;
use std::sync::Arc;

use super::super::CompoundOrderHint;
use super::{
    MotionVector, MvBlockContext, NeighbourCell, NeighbourMvGrid, RelativeProbe, TIP_REF_FRAME,
    WarpSubMvWalk,
};
use crate::support::decode_buffers::{DecodeBuffers, TemporalCellPool};
use band::BandCells;
pub use band::TemporalMotionBand;
pub use band_plan::{BandTrajectoriesGuard, TemporalBandPlan, TemporalMvView};
use band_plan::{
    BandedTemporalContext, ScheduledTemporalProjection, TemporalBandSlot, TrajectoryView,
};
use scan::{
    ChunkLanes, ProjectionTarget, TARGETS, project_component, project_temporal_motion_field,
};
use selection::projection_queue;
use tip_field::prepare_tip_field;
#[cfg(test)]
use trajectory::TrajectoryMotionField;
use trajectory::{OwnedTrajectoryBand, SPARE_REFERENCE, TrajectoryBand, TrajectoryState};
pub use trajectory::{OwnedTrajectoryFields, OwnedTrajectoryScratch};

mod band;
mod band_plan;
mod scan;
mod selection;
mod tip_field;
mod trajectory;

const MAX_FRAME_DISTANCE: i32 = 31;
const REFMVS_LIMIT: i32 = (1 << 11) - 1;
const MV_LIMIT: i32 = (1 << 16) - 1;
const INVALID_TEMPORAL_REF: u8 = u8::MAX;
const MAX_SORTED_REFS: usize = TIP_REF_FRAME as usize + 1;
const RESTRICTED_TEMPORAL_REF: u8 = MAX_SORTED_REFS as u8;
const DIV_MULT: [i32; 32] = [
    0, 16384, 8192, 5461, 4096, 3276, 2730, 2340, 2048, 1820, 1638, 1489, 1365, 1260, 1170, 1092,
    1024, 963, 910, 862, 819, 780, 744, 712, 682, 655, 630, 606, 585, 564, 546, 528,
];

/// One 8x8 unit of a motion field: `ref0, row0, col0, ref1, row1, col1`.
pub type StoredTemporalCell = [u8; 6];
/// The half of a cell without a reference: its list has no motion.
const NO_REFERENCE: [u8; 2] = [INVALID_TEMPORAL_REF, 2];
const STORED_EMPTY: StoredTemporalCell = [INVALID_TEMPORAL_REF, 0, 0, INVALID_TEMPORAL_REF, 0, 0];
pub(crate) type RefOrderHints = crate::reference::buffer::RefSlots<Option<u32>>;
type PreparedProjections<'a> = splot_core::tile::InlineVec<
    Option<PreparedTemporalProjection<'a>>,
    { selection::MFMV_STACK_SIZE },
>;

pub_structs! {
    /// Stored reference motion field for one decoded frame.
    #[derive(Clone, Debug)]
    pub struct TemporalMotionField {
        width8: usize, height8: usize, band_rows8: usize, storage: TemporalMotionStorage,
        is_inter: bool, is_switch: bool, frame_size: Option<(usize, usize)>,
        ref_order_hints: RefOrderHints, spare_bands: Vec<TemporalMotionBand>,
        cell_pool: Option<Arc<TemporalCellPool>>,
    }
    /// Fixed geometry of one frame's motion-field publication.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct MotionFieldLayout { width8: usize, height8: usize, band_rows8: usize }
    /// Semantic metadata required to select and project a reference field.
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct TemporalMotionFieldMetadata {
        is_inter: bool, is_switch: bool, frame_size: Option<(usize, usize)>, ref_order_hints: RefOrderHints,
    }
    /// One run of 8x8 units that store the same motion in the frame's temporal motion field.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct TemporalMotionBlock { rows8: [u16; 2], cols8: [u16; 2], cell: StoredTemporalCell }
    /// A reference as the motion field names it: its order hint, and the first list that has the same one.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct StoredRef { order_hint: u32, slot: u8 }
    /// The references a block's motion is stored under: the `[slot, list]` that fills each half of a cell.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct TemporalRefs { halves: [[u8; 2]; 2] }
    /// A row of units on its way into records, with the run of equal cells at its end.
    #[derive(Debug)]
    pub struct TemporalRecordRow<'a> { records: &'a mut Vec<TemporalMotionBlock>, run: TemporalMotionBlock }
    /// Past/future reference pair for TIP temporal projection.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct TipReferencePair {
        pub past_ref: i8, pub future_ref: i8,
        pub(crate) past_offset: i32, pub(crate) future_offset: i32, pub(crate) ref_offset: i32,
    }
    /// Frame temporal motion-vector context and optional banded projection state.
    #[derive(Debug)]
    pub struct TemporalMvContext {
        current_order_hint: u32, ref_order_hints: Vec<Option<u32>>, restricted_refs: u8,
        field: ProjectedTemporalMotionField, trajectories: Option<TrajectoryState>,
        trajectory_scratch: Option<TrajectoryState>, tip: Option<(TipReferencePair, [i64; 2])>,
        banded: Option<BandedTemporalContext>, buffers: Option<Arc<DecodeBuffers>>,
    }
    /// Order-hint context for spatial MV scaling without full temporal trajectories.
    #[derive(Clone, Copy)]
    pub struct OrderHintMvContext<'a> {
        current_order_hint: u32, ref_order_hints: &'a [Option<u32>], restricted_refs: u8,
    }
    /// Configuration parameters for temporal motion-field projection.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct TemporalProjectionConfig {
        pub(crate) frame_size: (usize, usize), pub(crate) step: usize, pub(crate) unit_size8: usize,
        pub(crate) enable_tip: bool, pub(crate) enable_trajectory: bool,
        pub(crate) reduced: bool, pub(crate) bru_ref: Option<usize>,
    }
}

fms_structs! {
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    struct ProjectedTemporalMotionCell { valid: bool, ref_offset: i16, mv: [i16; 2] }
    #[derive(Clone, Debug, Default, Eq, PartialEq)]
    struct ProjectedTemporalMotionField { width8: usize, height8: usize, cells: Vec<ProjectedTemporalMotionCell> }
    struct ProjectedFieldBand['a] { cells: &'a mut [ProjectedTemporalMotionCell], width8: usize, height8: usize, row_base: usize }
    struct PreparedTemporalProjection['a] { source: TemporalProjectionSource, field: &'a TemporalMotionField }
    struct TemporalProjectionSource {
        source_width8: usize, source_height8: usize, source_ref: usize, side: usize,
        source_to_current: i32, targets: [ProjectionTarget; TARGETS],
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum TemporalMotionStorage {
    Contiguous(Vec<StoredTemporalCell>),
    Bands(Vec<TemporalMotionBand>),
}
impl Default for TemporalMotionStorage {
    fn default() -> Self {
        Self::Contiguous(Vec::new())
    }
}

impl PartialEq for TemporalMotionField {
    fn eq(&self, o: &Self) -> bool {
        (
            self.width8,
            self.height8,
            self.band_rows8,
            &self.storage,
            self.is_inter,
            self.is_switch,
            self.frame_size,
            &self.ref_order_hints,
            &self.spare_bands,
        ) == (
            o.width8,
            o.height8,
            o.band_rows8,
            &o.storage,
            o.is_inter,
            o.is_switch,
            o.frame_size,
            &o.ref_order_hints,
            &o.spare_bands,
        )
    }
}
impl Eq for TemporalMotionField {}
impl Drop for TemporalMotionField {
    fn drop(&mut self) {
        if let TemporalMotionStorage::Contiguous(c) = core::mem::take(&mut self.storage) {
            recycle_temporal_motion_cells(self.cell_pool.as_deref(), c);
        }
    }
}

impl MotionFieldLayout {
    fms_fns! {
        /// Builds a validated motion-field layout from MI dimensions and superblock height.
        pub fn new(mi_rows: usize, mi_cols: usize, sb_h4: usize) -> Option<Self> => {
            let (width8, height8, band_rows8) = (mi_cols.div_ceil(2), mi_rows.div_ceil(2), sb_h4.checked_div(2)?);
            (width8 > 0 && height8 > 0 && matches!(band_rows8, 8 | 16 | 32)).then_some(Self { width8, height8, band_rows8 })
        };
        pub(crate) const fn width8(self) -> usize => self.width8;
        pub(crate) const fn height8(self) -> usize => self.height8;
        pub(crate) const fn band_rows8(self) -> usize => self.band_rows8;
        pub(crate) fn band_count(self) -> usize => self.height8.div_ceil(self.band_rows8);
        pub(crate) fn rows8(self, index: usize) -> Range<usize> => {
            let start = index.saturating_mul(self.band_rows8).min(self.height8);
            start..start.saturating_add(self.band_rows8).min(self.height8)
        };
    }
}

impl TemporalMotionField {
    fms_fns! {
        pub(crate) fn empty() -> Self => Self {
            width8: 0, height8: 0, band_rows8: 8, storage: TemporalMotionStorage::Contiguous(Vec::new()),
            is_inter: false, is_switch: false, frame_size: None, ref_order_hints: RefOrderHints::default(),
            spare_bands: Vec::new(), cell_pool: None,
        };
        pub(crate) fn new_with_metadata(mi_rows: usize, mi_cols: usize, is_inter: bool, frame_size: (usize, usize), hints: &[Option<u32>]) -> Option<Self> => {
            Self::new_with_metadata_in(mi_rows, mi_cols, is_inter, frame_size, hints, None)
        };
        pub(crate) fn new_with_metadata_in(mi_rows: usize, mi_cols: usize, is_inter: bool, frame_size: (usize, usize), hints: &[Option<u32>], cell_pool: Option<Arc<TemporalCellPool>>) -> Option<Self> => {
            let (width8, height8, cells) = allocate_temporal_grid(mi_rows, mi_cols, STORED_EMPTY, cell_pool.as_deref())?;
            let mut f = Self::empty();
            (f.width8, f.height8, f.storage, f.is_inter, f.frame_size, f.cell_pool) = (width8, height8, TemporalMotionStorage::Contiguous(cells), is_inter, Some(frame_size), cell_pool);
            f.ref_order_hints.extend_within(hints.iter().copied());
            Some(f)
        };
        pub(crate) fn set_switch(&mut self, is_switch: bool) => { self.is_switch = is_switch; };
        pub(crate) fn set_band_rows8(&mut self, band_rows8: usize) => { debug_assert!(matches!(band_rows8, 8 | 16 | 32)); self.band_rows8 = band_rows8; };
        pub(crate) const fn layout(&self) -> MotionFieldLayout => MotionFieldLayout { width8: self.width8, height8: self.height8, band_rows8: self.band_rows8 };
        pub(crate) fn metadata(&self) -> TemporalMotionFieldMetadata => TemporalMotionFieldMetadata {
            is_inter: self.is_inter, is_switch: self.is_switch, frame_size: self.frame_size, ref_order_hints: self.ref_order_hints,
        };
        pub(crate) fn shared_bands(field: &Arc<Self>, mut sink: impl FnMut(TemporalMotionBand)) => {
            let (layout, metadata) = (field.layout(), field.metadata());
            let stride = layout.width8.saturating_mul(layout.band_rows8).max(1);
            let TemporalMotionStorage::Contiguous(cells) = &field.storage else {
                if let TemporalMotionStorage::Bands(bands) = &field.storage { bands.iter().cloned().for_each(sink); }
                return;
            };
            for (i, chunk) in cells.chunks(stride).enumerate() {
                let start = i.saturating_mul(stride);
                sink(TemporalMotionBand { layout, metadata: metadata.clone(), row_base8: i.saturating_mul(layout.band_rows8), cells: BandCells::Shared(Arc::clone(field), start..start + chunk.len()) });
            }
        };
        fn contiguous_cells(&self) -> &[StoredTemporalCell] => match &self.storage { TemporalMotionStorage::Contiguous(c) => c, TemporalMotionStorage::Bands(_) => &[] };
        pub(crate) fn retire_bands(&mut self) => {
            match &mut self.storage {
                TemporalMotionStorage::Bands(b) => b.clear(),
                TemporalMotionStorage::Contiguous(_) => {
                    let bands = TemporalMotionStorage::Bands(core::mem::take(&mut self.spare_bands));
                    if let TemporalMotionStorage::Contiguous(c) = core::mem::replace(&mut self.storage, bands) {
                        recycle_temporal_motion_cells(self.cell_pool.take().as_deref(), c);
                    }
                }
            }
        };
        pub(crate) fn replace_keeping_bands(&mut self, mut field: Self) => {
            field.spare_bands = match &mut self.storage {
                TemporalMotionStorage::Bands(b) => core::mem::take(b),
                TemporalMotionStorage::Contiguous(_) => core::mem::take(&mut self.spare_bands),
            };
            field.spare_bands.clear();
            *self = field;
        };
        pub(crate) fn reset_from_bands(&mut self, layout: MotionFieldLayout, m: &TemporalMotionFieldMetadata, bands: impl Iterator<Item = TemporalMotionBand>) -> bool => {
            self.retire_bands();
            let TemporalMotionStorage::Bands(storage) = &mut self.storage else { return false; };
            storage.extend(bands.map(TemporalMotionBand::into_shared));
            if storage.iter().try_fold(0usize, |n, b| n.checked_add(b.cells.cells().len())) != layout.width8.checked_mul(layout.height8) { return false; }
            (self.width8, self.height8, self.band_rows8) = (layout.width8, layout.height8, layout.band_rows8);
            (self.is_inter, self.is_switch, self.frame_size, self.ref_order_hints) = (m.is_inter, m.is_switch, m.frame_size, m.ref_order_hints);
            true
        };
        pub(crate) fn metadata_only(layout: MotionFieldLayout, is_inter: bool, frame_size: (usize, usize), hints: &[Option<u32>]) -> Self => {
            let mut f = Self::empty();
            (f.width8, f.height8, f.band_rows8, f.is_inter, f.frame_size) = (layout.width8, layout.height8, layout.band_rows8, is_inter, Some(frame_size));
            f.ref_order_hints.extend_within(hints.iter().copied());
            f
        };
        pub(crate) fn record_block(&mut self, block: TemporalMotionBlock) => { self.record_blocks(core::slice::from_ref(&block)); };
        /// Records a batch of inter motion blocks into this contiguous motion field.
        pub fn record_blocks(&mut self, blocks: &[TemporalMotionBlock]) => {
            let (w8, h8) = (self.width8, self.height8);
            let cells = match &mut self.storage { TemporalMotionStorage::Contiguous(c) => c.as_mut_slice(), TemporalMotionStorage::Bands(_) => &mut [] };
            record_motion_cells(cells, w8, 0..h8, blocks);
        };
    }

    #[cfg(test)]
    pub fn new(mi_rows: usize, mi_cols: usize) -> Option<Self> {
        let (width8, height8, cells) =
            allocate_temporal_grid(mi_rows, mi_cols, STORED_EMPTY, None)?;
        let mut f = Self::empty();
        f.width8 = width8;
        f.height8 = height8;
        f.storage = TemporalMotionStorage::Contiguous(cells);
        Some(f)
    }

    #[cfg(test)]
    pub(crate) fn set_reference_metadata(
        &mut self,
        is_inter: bool,
        frame_size: (usize, usize),
        ref_order_hints: &[Option<u32>],
    ) {
        self.is_inter = is_inter;
        self.frame_size = Some(frame_size);
        self.ref_order_hints = RefOrderHints::default();
        self.ref_order_hints
            .extend_within(ref_order_hints.iter().copied());
    }

    #[cfg(test)]
    pub(crate) fn into_bands(mut self) -> Vec<TemporalMotionBand> {
        let layout = self.layout();
        let metadata = self.metadata();
        let stride = layout.width8.saturating_mul(layout.band_rows8).max(1);
        let cells = match core::mem::take(&mut self.storage) {
            TemporalMotionStorage::Contiguous(cells) => cells,
            TemporalMotionStorage::Bands(bands) => return bands,
        };
        cells
            .chunks(stride)
            .enumerate()
            .map(|(index, cells)| TemporalMotionBand {
                layout,
                metadata: metadata.clone(),
                row_base8: index.saturating_mul(layout.band_rows8),
                cells: BandCells::Owned(cells.to_vec()),
            })
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn from_bands(
        layout: MotionFieldLayout,
        metadata: &TemporalMotionFieldMetadata,
        bands: Vec<TemporalMotionBand>,
    ) -> Option<Self> {
        let cells = bands.iter().try_fold(0usize, |cells, band| {
            cells.checked_add(band.cells.cells().len())
        })?;
        if cells != layout.width8.checked_mul(layout.height8)? {
            return None;
        }
        Some(Self {
            width8: layout.width8,
            height8: layout.height8,
            band_rows8: layout.band_rows8,
            storage: TemporalMotionStorage::Bands(
                bands
                    .into_iter()
                    .map(TemporalMotionBand::into_shared)
                    .collect(),
            ),
            is_inter: metadata.is_inter,
            is_switch: metadata.is_switch,
            frame_size: metadata.frame_size,
            ref_order_hints: metadata.ref_order_hints,
            spare_bands: Vec::new(),
            cell_pool: None,
        })
    }

    #[cfg(test)]
    fn cell(&self, y8: usize, x8: usize) -> Option<TemporalMotionCell> {
        self.row(y8)?.get(x8).copied().map(TemporalMotionCell::load)
    }

    #[cfg(test)]
    pub(in crate::prediction::inter) fn stored_cell(
        &self,
        y8: usize,
        x8: usize,
    ) -> Option<[u8; 6]> {
        self.row(y8)?.get(x8).copied()
    }

    #[cfg(test)]
    pub(in crate::prediction::inter) fn stored_ref_order_hint(&self, index: usize) -> Option<u32> {
        self.ref_order_hints.get(index).copied().flatten()
    }

    #[cfg(test)]
    fn set_cell(&mut self, y8: usize, x8: usize, cell: TemporalMotionCell) {
        if let Some(index) = temporal_grid_index(self.width8, self.height8, y8, x8)
            && let TemporalMotionStorage::Contiguous(cells) = &mut self.storage
            && let Some(target) = cells.get_mut(index)
        {
            *target = cell.store();
        }
    }
}

impl StoredRef {
    fms_fns! {
        /// Finds the list of `lists` that stands for `order_hint`.
        pub(crate) fn new(order_hint: u32, lists: &[Option<u32>]) -> Self => {
            let unlisted = if order_hint == RESTRICTED_ORDER_HINT { RESTRICTED_TEMPORAL_REF } else { INVALID_TEMPORAL_REF };
            Self { order_hint, slot: lists.iter().position(|&l| l == Some(order_hint)).and_then(|i| u8::try_from(i).ok()).unwrap_or(unlisted) }
        };
    }
}

impl TemporalRefs {
    fms_fns! {
        pub(crate) fn new(current_order_hint: u32, refs: [Option<StoredRef>; 2]) -> Self => {
            let hint = |h: u32| i32::try_from(h).unwrap_or(i32::MAX);
            let swap = matches!(refs, [Some(a), Some(b)] if temporal_lists_swap(hint(a.order_hint), hint(b.order_hint), hint(current_order_hint)));
            let [a, b] = [0, 1].map(|half| { let list = half ^ u8::from(swap); refs[usize::from(list)].map(|r| [r.slot, list]) });
            Self { halves: [a.or(b), b.or(a)].map(|half| half.unwrap_or(NO_REFERENCE)) }
        };
        /// These references with the motion of `list` in both halves.
        pub(crate) fn only(self, list: u8) -> Self => Self { halves: [self.halves.into_iter().find(|half| half[1] == list).unwrap_or(NO_REFERENCE); 2] };
        /// The stored cell of a unit without motion.
        pub(crate) const fn still(self) -> StoredTemporalCell => [self.halves[0][0], 0, 0, self.halves[1][0], 0, 0];
        /// The stored cell of a unit with motion `mvs`: a list beyond the stored range leaves both halves to the other one.
        #[inline(always)]
        pub(crate) fn cell[S: Simd](self, simd: S, mvs: [MotionVector; 2]) -> StoredTemporalCell => {
            let lanes = i32x4::from_slice(simd, &[mvs[0].row, mvs[0].col, mvs[1].row, mvs[1].col]);
            let size = lanes.abs();
            let beyond = size.simd_gt(REFMVS_LIMIT).to_bitmask();
            let refs = if beyond == 0 { self } else { [0, 1].into_iter().filter(|list| beyond >> (2 * list) & 3 != 0).fold(self, |refs, list| refs.only(1 - list)) };
            // From 16 up, a float holds the shift and the four bits below the leading one side by side.
            let size = ((size.to_float::<f32x4<S>>().bitcast::<i32x4<S>>() >> 19) - ((127 + 3) << 4)).max(size.min(15));
            let sign = lanes >> 31;
            let bytes = ((size ^ sign) - sign).bitcast::<u8x16<S>>().swizzle_dyn(u8x16::from_fn(simd, |lane| lane as u8 * 4 % 16));
            let [bytes, ..] = <[u32; 4]>::from(bytes.bitcast::<u32x4<S>>());
            let half = |[slot, list]: [u8; 2]| u64::from(slot) | (u64::from(bytes) >> (16 * u32::from(list)) & 0xffff) << 8;
            let [r0, y0, x0, r1, y1, x1, ..] = (half(refs.halves[0]) | half(refs.halves[1]) << 24).to_le_bytes();
            [r0, y0, x0, r1, y1, x1]
        };
        #[cfg(test)]
        pub(crate) fn stored(self, mvs: [MotionVector; 2]) -> StoredTemporalCell => crate::test_support::with_auto_backend!(b => splot_core::with_simd!(b, simd => self.cell(simd, mvs)));
    }
}

impl TemporalMotionBlock {
    fms_fns! {
        /// The `(row, column)` of the record's top-left 8x8 unit.
        pub fn origin8(&self) -> (usize, usize) => (usize::from(self.rows8[0]), usize::from(self.cols8[0]));
        /// The 8x8 units that `len` mode-info units from `start` touch; those beyond the frame are dropped when the record is stored.
        const fn units8(start: usize, len: usize) -> [u16; 2] => [(start >> 1) as u16, ((start >> 1) + len.div_ceil(2)) as u16];
        /// The record of the mode-info rectangle `[row, col, n4w, n4h]` with one cell throughout.
        #[inline]
        pub(crate) const fn new([row, col, n4w, n4h]: [usize; 4], cell: StoredTemporalCell) -> Self => Self { rows8: Self::units8(row, n4h), cols8: Self::units8(col, n4w), cell };
        /// A record that empties the units of `rect`.
        pub const fn clear(rect: [usize; 4]) -> Self => Self::new(rect, STORED_EMPTY);
        /// Appends the records of the block at `rect`: one, or with a warp model those of its 8x8 units.
        pub fn append(backend: SimdBackend, records: &mut Vec<Self>, rect: [usize; 4], refs: TemporalRefs, mvs: [MotionVector; 2], warp: [Option<[i32; 6]>; 2]) => splot_core::with_simd!(backend, simd => {
            if warp == [None, None] { records.push(Self::new(rect, refs.cell(simd, mvs))); return; }
            let [row, col, n4w, n4h] = rect;
            for i8 in 0..n4h.div_ceil(2) {
                let mut walks = warp.map(|w| w.map(|params| WarpSubMvWalk::new(params, row, col, i8)));
                let mut units = TemporalRecordRow::new(records, [row + i8 * 2, col, 2]);
                for _ in 0..n4w.div_ceil(2) {
                    let [a, b] = walks.each_mut();
                    units.push(1, refs.cell(simd, [a.as_mut().map_or(mvs[0], WarpSubMvWalk::next), b.as_mut().map_or(mvs[1], WarpSubMvWalk::next)]));
                }
                units.finish();
            }
        });
    }
}

impl<'a> TemporalRecordRow<'a> {
    fms_fns! {
        /// The units of the `n4h` mode-info rows from `row`, starting at column `col`.
        pub(crate) fn new(records: &'a mut Vec<TemporalMotionBlock>, [row, col, n4h]: [usize; 3]) -> Self => Self { records, run: TemporalMotionBlock::new([row, col, 0, n4h], STORED_EMPTY) };
        /// Adds `units8` columns of 8x8 units that store `cell`.
        #[inline(always)]
        pub(crate) fn push(&mut self, units8: usize, cell: StoredTemporalCell) => {
            if cell != self.run.cell {
                self.finish();
                (self.run.cols8[0], self.run.cell) = (self.run.cols8[1], cell);
            }
            self.run.cols8[1] += units8 as u16;
        };
        /// Appends the last run.
        pub(crate) fn finish(&mut self) => if self.run.cols8[0] != self.run.cols8[1] { self.records.push(self.run); };
    }
}

impl ProjectedTemporalMotionCell {
    fms_fns! {
        fn new(valid: bool, mv: MotionVector, ref_offset: i32) -> Self => {
            debug_assert!(i16::try_from(mv.row).is_ok() && i16::try_from(mv.col).is_ok() && i16::try_from(ref_offset).is_ok());
            Self { valid, ref_offset: ref_offset as i16, mv: [mv.row as i16, mv.col as i16] }
        };
        fn mv(self) -> MotionVector => MotionVector { row: i32::from(self.mv[0]), col: i32::from(self.mv[1]) };
        fn ref_offset(self) -> i32 => i32::from(self.ref_offset);
    }
}

impl Drop for ProjectedTemporalMotionField {
    fn drop(&mut self) {
        crate::support::reusable_scratch::recycle_pooled_vec(core::mem::take(&mut self.cells));
    }
}

impl ProjectedTemporalMotionField {
    #[cfg(test)]
    pub fn new(mi_rows: usize, mi_cols: usize) -> Option<Self> {
        let (width8, height8, cells) = allocate_temporal_grid(
            mi_rows,
            mi_cols,
            ProjectedTemporalMotionCell::default(),
            None,
        )?;
        Some(Self {
            width8,
            height8,
            cells,
        })
    }

    #[cfg(test)]
    fn set(&mut self, y8: usize, x8: usize, mv: MotionVector, ref_offset: i32, valid: bool) {
        let Some(index) = temporal_grid_index(self.width8, self.height8, y8, x8) else {
            return;
        };
        if let Some(cell) = self.cells.get_mut(index) {
            *cell = ProjectedTemporalMotionCell::new(valid, mv, ref_offset);
        }
    }

    fms_fns! {
        fn reset(&mut self, mi_rows: usize, mi_cols: usize) -> crate::Result<()> => {
            (self.width8, self.height8) = (mi_cols.div_ceil(2), mi_rows.div_ceil(2));
            let cells = self.width8.checked_mul(self.height8).ok_or(crate::DecodeHeaderStateError::InvalidInterTemporalMotionState)?;
            if self.cells.capacity() == 0 { self.cells = crate::support::reusable_scratch::take_pooled_vec(cells); }
            self.cells.try_reserve_exact(cells.saturating_sub(self.cells.len())).map_err(|_| crate::DecodeError::from(splot_recon::ReconError::WorkspaceAllocationFailed { plane: splot_recon::PlaneId::Y, context: "inter projected temporal motion field" }))?;
            self.cells.clear();
            self.cells.resize(cells, ProjectedTemporalMotionCell::default());
            Ok(())
        };
        fn cell(&self, y8: usize, x8: usize) -> Option<ProjectedTemporalMotionCell> => self.cells.get(temporal_grid_index(self.width8, self.height8, y8, x8)?).copied();
        fn row(&self, y8: usize) -> Option<&[ProjectedTemporalMotionCell]> => { let s = temporal_grid_index(self.width8, self.height8, y8, 0)?; self.cells.get(s..s + self.width8) };
        fn bands(&mut self, band_rows: usize) -> impl Iterator<Item = ProjectedFieldBand<'_>> => {
            let (w8, h8) = (self.width8, self.height8);
            self.cells.chunks_mut(band_rows.saturating_mul(w8).max(1)).enumerate().map(move |(i, cells)| ProjectedFieldBand { cells, width8: w8, height8: h8, row_base: i * band_rows })
        };
    }
}

impl<'a> OrderHintMvContext<'a> {
    fms_fns! {
        /// Builds a frame order-hint MV context with restricted reference mask.
        pub const fn new(current_order_hint: u32, ref_order_hints: &'a [Option<u32>], restricted_refs: u8) -> Self => Self { current_order_hint, ref_order_hints, restricted_refs };
        pub(super) fn derive_spatial_mv(self, dst_ref: i8, cand_ref: i8, cand_mv: MotionVector) -> Option<MotionVector> => {
            let cur = CompoundOrderHint::current(self.current_order_hint);
            let dist = |r: i8| list_ref_order_hint(self.ref_order_hints, self.restricted_refs, usize::try_from(r).ok()?).map(|h| h.frame_distance_from(cur));
            let (dd, cd) = (dist(dst_ref)?, dist(cand_ref)?);
            ((dd > 0 && cd > 0) || (dd < 0 && cd < 0)).then(|| project_mv(cand_mv, dd.abs(), cd.abs()))
        };
    }
}

impl TemporalMvContext {
    fms_fns! {
        /// Creates an empty temporal MV context.
        pub fn empty() -> Self => Self {
            current_order_hint: 0, ref_order_hints: Vec::new(), restricted_refs: 0,
            field: ProjectedTemporalMotionField::default(), trajectories: None,
            trajectory_scratch: None, tip: None, banded: None, buffers: None,
        };
        pub(crate) fn set_decode_buffers(&mut self, buffers: &Arc<DecodeBuffers>) => {
            if !self.buffers.as_ref().is_some_and(|e| Arc::ptr_eq(e, buffers)) { self.buffers = Some(Arc::clone(buffers)); }
        };
        /// Returns a read-only view of this context.
        pub fn view(&self) -> TemporalMvView<'_> => TemporalMvView {
            context: self,
            trajectories: match &self.trajectories { Some(s) => TrajectoryView::Whole(s), None => TrajectoryView::None },
        };
        pub(crate) fn acquire_band_trajectories(&self, band: usize) -> BandTrajectoriesGuard<'_> => BandTrajectoriesGuard {
            context: self, band,
            trajectories: self.banded.as_ref().and_then(|b| b.bands.get(band)).and_then(|s| s.trajectories.lock().take()),
        };

        #[expect(clippy::too_many_arguments)]
        pub(crate) fn refresh_from_references(
            &mut self, backend: splot_core::simd::SimdBackend, mi_dims: (usize, usize), current_order_hint: u32,
            config: TemporalProjectionConfig, ref_frame_idx: &[u32],
            ref_state: &splot_core::headers::frame::ReferenceHeaderState, ref_motion_fields: &[Option<Arc<TemporalMotionField>>],
        ) -> crate::Result<()> => {
            let err = || crate::DecodeHeaderStateError::InvalidInterTemporalMotionState;
            self.field.reset(mi_dims.0, mi_dims.1)?;
            self.ref_order_hints.clear();
            self.ref_order_hints.extend(ref_frame_idx.iter().map(|&s| reference_order_hint(s, ref_state)));
            self.restricted_refs = restricted_reference_mask(ref_frame_idx, ref_state);
            let mut meta = crate::reference::buffer::RefSlots::<Option<TemporalMotionFieldMetadata>>::default();
            meta.extend_within(ref_motion_fields.iter().map(|f| f.as_ref().map(|f| f.metadata())));
            let mut layouts = crate::reference::buffer::RefSlots::<Option<MotionFieldLayout>>::default();
            layouts.extend_within(ref_motion_fields.iter().map(|f| f.as_ref().map(|f| f.layout())));
            let projections = projection_queue(mi_dims, current_order_hint, config, ref_frame_idx, &self.ref_order_hints, &meta, &layouts);
            let mut trajectories = if config.enable_trajectory {
                Some(match self.trajectories.take().or_else(|| self.trajectory_scratch.take()) {
                    Some(mut t) => { t.reset(mi_dims, self.ref_order_hints.len(), config.step, config.unit_size8).ok_or_else(err)?; t }
                    None => TrajectoryState::new(mi_dims, self.ref_order_hints.len(), config.step, config.unit_size8).ok_or_else(err)?,
                })
            } else {
                self.trajectory_scratch = self.trajectories.take().or_else(|| self.trajectory_scratch.take());
                None
            };
            let mut prepared = PreparedProjections::default();
            for p in projections.iter().copied() {
                let slot = *ref_frame_idx.get(p.ref_index).ok_or_else(err)? as usize;
                let sh = self.ref_order_hints.get(p.ref_index).copied().flatten().ok_or_else(err)?;
                let (sf, sm) = (ref_motion_fields.get(slot).and_then(Option::as_deref).ok_or_else(err)?, meta.get(slot).and_then(Option::as_ref).ok_or_else(err)?);
                let source = TemporalProjectionSource::new(sm, sf.layout(), sh, current_order_hint, p.ref_index, p.side, p.target_ref, &self.ref_order_hints).ok_or_else(err)?;
                prepared.push(Some(PreparedTemporalProjection { source, field: sf })).ok_or_else(err)?;
            }
            run_band_projections(backend, &prepared, config, trajectories.as_mut(), &mut self.field)?;
            (self.current_order_hint, self.trajectories, self.tip, self.banded) = (current_order_hint, trajectories, None, None);
            Ok(())
        };

        #[expect(clippy::too_many_arguments)]
        pub(crate) fn begin_banded_refresh(
            &mut self, target_layout: MotionFieldLayout, current_order_hint: u32, config: TemporalProjectionConfig,
            ref_frame_idx: &[u32], ref_state: &splot_core::headers::frame::ReferenceHeaderState,
            ref_motion_metadata: &[Option<TemporalMotionFieldMetadata>], ref_motion_layouts: &[Option<MotionFieldLayout>],
            tip: Option<TipReferencePair>, tip_mode: bool, fill_tip_holes: bool,
        ) -> Option<TemporalBandPlan> => {
            let mi_dims = (target_layout.height8().checked_mul(2)?, target_layout.width8().checked_mul(2)?);
            (self.field.width8, self.field.height8) = (target_layout.width8(), target_layout.height8());
            self.field.cells.clear();
            self.ref_order_hints.clear();
            self.ref_order_hints.extend(ref_frame_idx.iter().map(|&s| reference_order_hint(s, ref_state)));
            self.restricted_refs = restricted_reference_mask(ref_frame_idx, ref_state);
            let projections = projection_queue(mi_dims, current_order_hint, config, ref_frame_idx, &self.ref_order_hints, ref_motion_metadata, ref_motion_layouts);
            let mut prepared = splot_core::tile::InlineVec::default();
            for p in projections.iter().copied() {
                let slot = usize::try_from(*ref_frame_idx.get(p.ref_index)?).ok()?;
                let sh = self.ref_order_hints.get(p.ref_index).copied().flatten()?;
                let (metadata, source_layout) = (ref_motion_metadata.get(slot)?.as_ref()?, ref_motion_layouts.get(slot)?.as_ref().copied()?);
                if source_layout.band_rows8() != target_layout.band_rows8() { return None; }
                let source = TemporalProjectionSource::new(metadata, source_layout, sh, current_order_hint, p.ref_index, p.side, p.target_ref, &self.ref_order_hints)?;
                prepared.push(Some(ScheduledTemporalProjection { slot, source, source_layout }))?;
            }
            (self.current_order_hint, self.trajectories, self.tip) = (current_order_hint, None, tip.map(tip_projection));
            let banded = self.banded.get_or_insert_with(|| BandedTemporalContext { layout: target_layout, bands: Vec::new() });
            banded.layout = target_layout;
            banded.bands.resize_with(banded.bands.len().max(target_layout.band_count()), TemporalBandSlot::default);
            for band in &mut banded.bands {
                if let Some(Some(mut res)) = band.published.take() {
                    if res.spare_trajectories.is_none() {
                        res.spare_trajectories = band.spare.get_mut().as_mut().and_then(|s| s.spare_trajectories.take());
                    }
                    *band.spare.get_mut() = Some(res);
                }
                if let Some(mut fields) = band.trajectories.get_mut().take() {
                    if let Some(shared) = &self.buffers { shared.give_trajectory_fields(fields); }
                    else { fields.clear(); band.spare.get_mut().get_or_insert_with(Default::default).spare_trajectories = Some(fields); }
                }
            }
            Some(TemporalBandPlan { projections: prepared, config, layout: target_layout, tip, tip_mode, fill_tip_holes })
        };

        fn projected_cell(&self, y8: usize, x8: usize) -> Option<ProjectedTemporalMotionCell> => {
            if let Some(b) = &self.banded { return b.cell(y8, x8); }
            self.field.cell(y8, x8)
        };
        pub(crate) fn prepare_tip(&mut self, backend: splot_core::simd::SimdBackend, refs: TipReferencePair, step: usize, unit: usize, fill_holes: bool) -> crate::Result<()> => {
            prepare_tip_field(backend, &mut self.field, refs, step.clamp(1, 2), unit, fill_holes)?;
            self.tip = Some(tip_projection(refs));
            Ok(())
        };
        pub(crate) fn fill_sampling_gaps(&mut self, step: usize, unit: usize) => { fill_temporal_sampling_gaps(&mut self.field, step, unit); };
        pub(crate) fn order_hint_mv_context(&self) -> OrderHintMvContext<'_> => OrderHintMvContext::new(self.current_order_hint, &self.ref_order_hints, self.restricted_refs);
        pub(crate) fn tip_references(&self) -> Option<TipReferencePair> => self.tip.map(|(r, _)| r);
        pub(crate) fn tip_candidate(&self, y8: usize, x8: usize, base_mv: MotionVector) -> Option<[MotionVector; 2]> => self.tip_candidate_row(y8, base_mv)?(x8);
        pub(crate) fn tip_candidate_row(&self, y8: usize, base_mv: MotionVector) -> Option<impl Fn(usize) -> Option<[MotionVector; 2]> + '_> => {
            let (_, scales) = self.tip?;
            let y8 = y8.min(self.field.height8.saturating_sub(1));
            let row = match &self.banded { Some(b) => b.row(y8), None => self.field.row(y8) }?;
            let last = self.field.width8.saturating_sub(1);
            Some(move |x8: usize| {
                let cell = row.get(x8.min(last))?;
                let proj = if cell.valid { let mv = cell.mv(); [project_scaled(mv, scales[0]), project_scaled(mv, scales[1])] } else { [MotionVector::ZERO; 2] };
                Some(proj.map(|mv| MotionVector { row: (mv.row + base_mv.row).clamp(-MV_LIMIT, MV_LIMIT), col: (mv.col + base_mv.col).clamp(-MV_LIMIT, MV_LIMIT) }))
            })
        };
        pub(super) fn tip_spatial_mvs(&self, grid: &NeighbourMvGrid, block: &MvBlockContext, probe: RelativeProbe, cell: &NeighbourCell) -> Option<[MotionVector; 2]> => {
            if cell.flags.ref_frame0() != TIP_REF_FRAME || cell.flags.ref_frame1().is_some() { return None; }
            let (row, col, _) = probe.adjusted_target(block);
            let ((row, col), shift) = ((usize::try_from(row).ok()?, usize::try_from(col).ok()?), 1 + usize::from(cell.flags.tip_size_16x16()));
            let (br, bc) = (usize::try_from(cell.motion.base_r).ok()?, usize::try_from(cell.motion.base_c).ok()?);
            let (row, col) = (br + ((row.checked_sub(br)? >> shift) << shift), bc + ((col.checked_sub(bc)? >> shift) << shift));
            self.tip_candidate(row >> 1, col >> 1, grid.get(row as i32, col as i32)?.motion.sub_mv)
        };
        pub(super) fn tip_spatial_single_candidates(&self, grid: &NeighbourMvGrid, block: &MvBlockContext, probe: RelativeProbe, cell: &NeighbourCell) -> Option<[(i8, MotionVector); 2]> => {
            let (refs, mvs) = (self.tip_references()?, self.tip_spatial_mvs(grid, block, probe, cell)?);
            Some([(refs.past_ref, mvs[0]), (refs.future_ref, mvs[1])])
        };
        pub(super) fn derive_tip_base_mv(&self, references: [i8; 2], mvs: [MotionVector; 2]) -> Option<MotionVector> => {
            let tip = self.tip_references()?;
            if references != [tip.past_ref, tip.future_ref] { return None; }
            let p = project_mv(MotionVector { row: mvs[0].row.saturating_sub(mvs[1].row), col: mvs[0].col.saturating_sub(mvs[1].col) }, tip.past_offset, tip.ref_offset);
            Some(MotionVector { row: mvs[0].row.saturating_sub(p.row).clamp(-MV_LIMIT, MV_LIMIT), col: mvs[0].col.saturating_sub(p.col).clamp(-MV_LIMIT, MV_LIMIT) })
        };
        fn ref_relative_dist(&self, ref_frame: i8) -> Option<i32> => {
            let hint = list_ref_order_hint(&self.ref_order_hints, self.restricted_refs, usize::try_from(ref_frame).ok()?)?;
            Some(CompoundOrderHint::current(self.current_order_hint).relative_dist(hint))
        };
    }

    #[cfg(test)]
    pub(in crate::prediction::inter) fn with_tip_sample(
        mi_rows: usize,
        mi_cols: usize,
        references: TipReferencePair,
        y8: usize,
        x8: usize,
        mv: MotionVector,
    ) -> Option<Self> {
        let mut field = ProjectedTemporalMotionField::new(mi_rows, mi_cols)?;
        field.set(y8, x8, mv, references.ref_offset, true);
        Some(Self {
            field,
            tip: Some(tip_projection(references)),
            ..Self::empty()
        })
    }

    #[cfg(test)]
    pub(super) fn set_trajectory_sample(
        &mut self,
        reference: usize,
        y8: usize,
        x8: usize,
        mv: MotionVector,
    ) -> Option<()> {
        if self.trajectories.is_none() {
            let references = self.tip_references()?;
            let count = references.future_ref.max(references.past_ref);
            let count = usize::try_from(count).ok()?.checked_add(1)?;
            let mut fields = Vec::with_capacity(count);
            for _ in 0..count {
                fields.push(TrajectoryMotionField::new(
                    self.field.height8 * 2,
                    self.field.width8 * 2,
                )?);
            }
            self.trajectories = Some(TrajectoryState::from_fields(&fields));
        }
        self.trajectories
            .as_mut()?
            .set_trajectory_cell(reference, y8, x8, mv);
        Some(())
    }

    #[cfg(test)]
    pub(super) fn set_order_hint_context(
        &mut self,
        current_order_hint: u32,
        ref_order_hints: Vec<Option<u32>>,
    ) {
        self.current_order_hint = current_order_hint;
        self.ref_order_hints = ref_order_hints;
    }

    #[cfg(test)]
    pub(crate) fn from_references(
        mi_dimensions: (usize, usize),
        current_order_hint: u32,
        config: TemporalProjectionConfig,
        ref_frame_idx: &[u32],
        ref_valid: &[bool],
        ref_order_hint: &[u32],
        ref_motion_fields: &[Option<Arc<TemporalMotionField>>],
    ) -> Option<Self> {
        let mut ref_state = splot_core::headers::frame::ReferenceHeaderState::empty(
            ref_valid.len().max(ref_order_hint.len()),
        );
        for i in 0..ref_state.active_len() {
            if ref_valid.get(i).copied().unwrap_or(false) {
                let oh = ref_order_hint.get(i).copied().unwrap_or(0);
                ref_state.slots[i] = splot_core::headers::frame::RefSlotState::Valid(
                    splot_core::headers::frame::RefSlotFacts::minimal(0, 0, oh),
                );
            }
        }
        let mut context = Self::empty();
        crate::test_support::with_auto_backend!(backend => {
            context.refresh_from_references(
                backend,
                mi_dimensions,
                current_order_hint,
                config,
                ref_frame_idx,
                &ref_state,
                ref_motion_fields,
            )
        })
        .ok()?;
        Some(context)
    }

    #[cfg(test)]
    pub(crate) fn tip_reference_pair(&self) -> Option<TipReferencePair> {
        tip_reference_pair_from_hints(self.current_order_hint, &self.ref_order_hints)
    }

    #[cfg(test)]
    pub(super) fn motion_field_mv(
        &self,
        ref_frame: i8,
        y8: usize,
        x8: usize,
    ) -> Option<MotionVector> {
        self.view().motion_field_mv(ref_frame, y8, x8)
    }

    #[cfg(test)]
    pub(super) fn derive_spatial_mv(
        &self,
        dst_ref: i8,
        candidate_ref: i8,
        candidate_mv: MotionVector,
        y8: usize,
        x8: usize,
    ) -> Option<MotionVector> {
        self.view()
            .derive_spatial_mv(dst_ref, candidate_ref, candidate_mv, y8, x8)
    }

    #[cfg(test)]
    pub(super) fn derive_compound_spatial_mvs(
        &self,
        dst_refs: [i8; 2],
        candidate_ref: i8,
        candidate_mv: MotionVector,
        y8: usize,
        x8: usize,
    ) -> Option<[MotionVector; 2]> {
        self.view()
            .derive_compound_spatial_mvs(dst_refs, candidate_ref, candidate_mv, y8, x8)
    }
}

impl TemporalProjectionSource {
    fms_fns! {
        #[expect(clippy::too_many_arguments)]
        pub fn new(source: &TemporalMotionFieldMetadata, layout: MotionFieldLayout, source_order_hint: u32, current_order_hint: u32, source_ref: usize, side: usize, target_ref: Option<usize>, ref_order_hints: &[Option<u32>]) -> Option<Self> => {
            if layout.width8() == 0 { return None; }
            debug_assert!(source.ref_order_hints.len() <= MAX_SORTED_REFS);
            let (sh, ch) = (i32::try_from(source_order_hint).unwrap_or(i32::MAX), i32::try_from(current_order_hint).unwrap_or(i32::MAX));
            let s2c = super::super::get_relative_dist(sh, ch);
            let num = if side & 1 != 0 { -s2c } else { s2c };
            let mut targets = [ProjectionTarget::default(); TARGETS];
            for (target, &hint) in targets.iter_mut().take(MAX_SORTED_REFS).zip(source.ref_order_hints.iter()) {
                let Some(hint) = hint else { continue; };
                let end_ref = mapped_reference(source_order_hint, hint, ref_order_hints);
                let roff = super::super::get_relative_dist(sh, i32::try_from(hint).unwrap_or(i32::MAX));
                let rdist = roff.abs();
                let factor = tmvp_projection_factor(s2c, roff, side);
                let end_numerator = (rdist - num).clamp(-MAX_FRAME_DISTANCE, MAX_FRAME_DISTANCE) as i8;
                *target = ProjectionTarget {
                    end_ref: end_ref.unwrap_or(SPARE_REFERENCE), ref_distance: rdist,
                    divisor: factor.and(DIV_MULT.get(rdist as usize)).map_or(0, |&s| (if roff < 0 { -s } else { s }) as i16),
                    end_numerator: if roff < 0 { -end_numerator } else { end_numerator },
                    end_is_target: target_ref.is_some() && end_ref == target_ref,
                    flags: if factor.is_some() { scan::PROJECTS } else { 0 } | if end_ref.is_some() { scan::INTERSECTS } else { 0 },
                };
            }
            targets[MAX_SORTED_REFS] = ProjectionTarget {
                end_ref: SPARE_REFERENCE,
                flags: if tmvp_projection_factor(s2c, 0, side).is_some() { scan::PROJECTS } else { 0 },
                ..ProjectionTarget::default()
            };
            Some(Self { source_width8: layout.width8(), source_height8: layout.height8(), source_ref, side, source_to_current: s2c, targets })
        };
    }
}

trait TemporalMotionRows {
    fn dimensions8(&self) -> (usize, usize);
    fn row(&self, y8: usize) -> Option<&[StoredTemporalCell]>;
}
impl TemporalMotionRows for TemporalMotionField {
    fn dimensions8(&self) -> (usize, usize) {
        (self.width8, self.height8)
    }
    fn row(&self, y8: usize) -> Option<&[StoredTemporalCell]> {
        match &self.storage {
            TemporalMotionStorage::Contiguous(c) => {
                let s = y8.checked_mul(self.width8)?;
                c.get(s..s.checked_add(self.width8)?)
            }
            TemporalMotionStorage::Bands(b) => b.get(y8 / self.band_rows8.max(1))?.row(y8),
        }
    }
}

fms_fns! {
    fn allocate_temporal_grid[T: Clone + Send + 'static](mi_rows: usize, mi_cols: usize, fill: T, pool: Option<&parking_lot::Mutex<Vec<Vec<T>>>>) -> Option<(usize, usize, Vec<T>)> => {
        let (w8, h8) = (mi_cols.div_ceil(2), mi_rows.div_ceil(2));
        let cells = w8.checked_mul(h8)?;
        let mut grid = match pool { Some(p) => p.lock().pop().unwrap_or_default(), None => crate::support::reusable_scratch::take_pooled_vec(cells) };
        grid.try_reserve_exact(cells).ok()?;
        grid.resize(cells, fill);
        Some((w8, h8, grid))
    };

    fn recycle_temporal_motion_cells(pool: Option<&TemporalCellPool>, mut cells: Vec<StoredTemporalCell>) => {
        match pool {
            Some(p) => { cells.clear(); if cells.capacity() != 0 { p.lock().push(cells); } }
            None => crate::support::reusable_scratch::recycle_pooled_vec(cells),
        }
    };

    fn temporal_grid_index(w8: usize, h8: usize, y8: usize, x8: usize) -> Option<usize> => (y8 < h8 && x8 < w8).then(|| y8 * w8 + x8);

    #[inline(always)]
    fn record_motion_cells(cells: &mut [StoredTemporalCell], width8: usize, band: Range<usize>, blocks: &[TemporalMotionBlock]) => {
        for block in blocks {
            let [rows, cols] = [block.rows8, block.cols8].map(|r| r.map(usize::from));
            let (start, end, cols) = (rows[0].max(band.start), rows[1].min(band.end), cols[0]..cols[1].min(width8));
            if start >= end || cols.is_empty() { continue; }
            let Some(region) = cells.get_mut((start - band.start) * width8 + cols.start..(end - 1 - band.start) * width8 + cols.end) else { continue; };
            for run in region.chunks_mut(width8) { crate::support::fill_mi_run(&mut run[..cols.len()], block.cell); }
        }
    };

    fn temporal_lists_swap(r0: i32, r1: i32, cur: i32) -> bool => {
        let (d0, d1) = (super::super::get_relative_dist(r0, cur), super::super::get_relative_dist(r1, cur));
        if (d0 < 0 && d1 < 0) || (d0 > 0 && d1 > 0) { super::super::get_relative_dist(r0, r1) < 0 } else { d0 > 0 && d1 < 0 }
    };

    fn tip_projection(r: TipReferencePair) -> (TipReferencePair, [i64; 2]) => (r, [i64::from(clamped_tmvp_factor(r.past_offset, r.ref_offset)), i64::from(clamped_tmvp_factor(r.future_offset, r.ref_offset))]);

    fn list_ref_order_hint(hints: &[Option<u32>], restricted: u8, index: usize) -> Option<CompoundOrderHint> => {
        if u32::try_from(index).ok().and_then(|i| restricted.checked_shr(i)).is_some_and(|b| b & 1 != 0) {
            Some(CompoundOrderHint::Restricted)
        } else {
            hints.get(index).copied().flatten().map(CompoundOrderHint::reference)
        }
    };

    fn reference_order_hint(slot: u32, ref_state: &splot_core::headers::frame::ReferenceHeaderState) -> Option<u32> => ref_state.valid_facts(slot as usize).map(|f| f.order_hint).filter(|&h| h != RESTRICTED_ORDER_HINT);

    /// Bit `i` set when list reference `i` names a valid restricted slot.
    pub fn restricted_reference_mask(ref_frame_idx: &[u32], ref_state: &splot_core::headers::frame::ReferenceHeaderState) -> u8 => {
        ref_frame_idx.iter().enumerate().take(8)
            .filter(|&(_, &s)| ref_state.valid_facts(s as usize).is_some_and(|f| f.order_hint == RESTRICTED_ORDER_HINT))
            .fold(0, |m, (i, _)| m | (1 << i))
    };

    /// Resolves per-list non-restricted reference order hints.
    pub fn reference_order_hints(ref_frame_idx: &[u32], ref_state: &splot_core::headers::frame::ReferenceHeaderState) -> RefOrderHints => {
        let mut hints = RefOrderHints::default();
        hints.extend_within(ref_frame_idx.iter().map(|&s| reference_order_hint(s, ref_state)));
        hints
    };

    /// Selects the TIP past/future reference pair from reference order hints.
    pub fn tip_reference_pair_from_hints(current_order_hint: u32, ref_order_hints: &[Option<u32>]) -> Option<TipReferencePair> => {
        let (cur, mut buf) = (i32::try_from(current_order_hint).ok()?, [ReferenceOrderEntry::default(); MAX_SORTED_REFS]);
        let [past, future] = reference_order(ref_order_hints, cur, &mut buf).tip_pair()?;
        let (ph, fh) = (past.order_hint(), future.order_hint());
        Some(TipReferencePair {
            past_ref: i8::try_from(past.index).ok()?, future_ref: i8::try_from(future.index).ok()?,
            past_offset: super::super::get_relative_dist(cur, ph),
            future_offset: super::super::get_relative_dist(cur, fh),
            ref_offset: super::super::get_relative_dist(fh, ph).abs().min(MAX_FRAME_DISTANCE),
        })
    };

    fn reference_order['a](ref_order_hints: &[Option<u32>], current: i32, out: &'a mut [ReferenceOrderEntry; MAX_SORTED_REFS]) -> ReferenceOrder<'a> => {
        let mut len = 0;
        for (i, h) in ref_order_hints.iter().copied().enumerate() {
            if len == MAX_SORTED_REFS { break; }
            if let Some(e) = h.and_then(|h| ReferenceOrderEntry::new(i, h)) { out[len] = e; len += 1; }
        }
        ReferenceOrder::new(&mut out[..len], current)
    };

    fn fill_temporal_sampling_gaps(field: &mut ProjectedTemporalMotionField, step: usize, unit_size8: usize) => {
        if step != 2 { return; }
        debug_assert!(unit_size8.max(1).is_power_of_two());
        let (unit_shift, width8, height8) = (unit_size8.max(1).trailing_zeros(), field.width8, field.height8);
        let next_in_unit = |a: usize| (a + 2) >> unit_shift == a >> unit_shift;
        let Some(mut rest) = field.cells.get_mut(..width8 * height8) else { return; };
        for y8 in (0..height8).step_by(2) {
            let split = (2 * width8).min(rest.len());
            let (pair, below) = core::mem::take(&mut rest).split_at_mut(split);
            let (row, next_row) = pair.split_at_mut(width8.min(pair.len()));
            let down = if next_in_unit(y8) { below.get(..width8).unwrap_or_default() } else { &[] };
            for x8 in (0..width8).step_by(2) {
                let anchor = row[x8];
                if !anchor.valid { continue; }
                let right = next_in_unit(x8);
                let proj = |src: Option<&ProjectedTemporalMotionCell>| {
                    let Some(s) = src.filter(|c| c.valid) else { return (0, 0, 0); };
                    let f = clamped_tmvp_factor(anchor.ref_offset(), s.ref_offset());
                    let sc = |v: i16| project_component(i32::from(v), f).clamp(-REFMVS_LIMIT, REFMVS_LIMIT);
                    (sc(s.mv[0]), sc(s.mv[1]), 1)
                };
                let ((rr, rc, rn), (dr, dc, dn), (cr, cc, cn)) = (proj(row.get(x8 + 2).filter(|_| right)), proj(down.get(x8)), proj(down.get(x8 + 2).filter(|_| right)));
                let filled = |r, c, n| {
                    let w = [256, 128, 85, 64][n];
                    let avg = |b: i16, d| round2_signed_i32((i32::from(b) + d) * w, 8);
                    ProjectedTemporalMotionCell::new(true, MotionVector { row: avg(anchor.mv[0], r), col: avg(anchor.mv[1], c) }, anchor.ref_offset())
                };
                if let Some(c) = row.get_mut(x8 + 1) { *c = filled(rr, rc, rn); }
                if let Some(c) = next_row.get_mut(x8) { *c = filled(dr, dc, dn); }
                if let Some(c) = next_row.get_mut(x8 + 1) { *c = filled(rr + dr + cr, rc + dc + cc, rn + dn + cn); }
            }
            rest = below;
        }
    };

    fn projection_band_rows(height8: usize, config: TemporalProjectionConfig) -> usize => {
        let (step, unit) = (config.step.clamp(1, 2), config.unit_size8.max(1));
        if unit.is_multiple_of(step) { unit } else { height8 }.max(1)
    };

    fn run_band_projections(backend: splot_core::simd::SimdBackend, prepared: &[Option<PreparedTemporalProjection<'_>>], config: TemporalProjectionConfig, trajectories: Option<&mut TrajectoryState>, field: &mut ProjectedTemporalMotionField) -> crate::Result<()> => {
        let (band_rows, mut lanes) = (projection_band_rows(field.height8, config), None);
        let mut trajectory = trajectories.and_then(|s| s.grids(band_rows));
        for mut band in field.bands(band_rows) {
            let mut rows = match trajectory.as_mut() {
                Some((g, s)) => Some(g.next_band(s).ok_or(splot_recon::ReconError::WorkspaceAllocationFailed { plane: splot_recon::PlaneId::Y, context: "inter trajectory band scratch" })?),
                None => None,
            };
            let rows8 = band.row_base..band.row_base + band_rows;
            for (pass, p) in prepared.iter().flatten().enumerate() {
                project_temporal_motion_field(backend, lanes.get_or_insert_default(), &p.source, p.field, rows8.clone(), (config.step, config.unit_size8), rows.as_mut().map(|b| (b, pass != 0)), &mut band);
            }
        }
        Ok(())
    };

    fn mapped_reference(src_oh: u32, tgt_oh: u32, hints: &[Option<u32>]) -> Option<usize> => {
        let (s, t) = (i32::try_from(src_oh).unwrap_or(i32::MAX), i32::try_from(tgt_oh).unwrap_or(i32::MAX));
        hints.iter().position(|h| h.is_some_and(|h| { let h = i32::try_from(h).unwrap_or(i32::MAX); super::super::get_relative_dist(h, t) == 0 && super::super::get_relative_dist(h, s) != 0 }))
    };

    fn project_no_constraint(v8: usize, delta: i32, max8: usize) -> Option<usize> => v8.checked_add_signed((delta / 64) as isize).filter(|&p| p < max8);
    fn project_mv(mv: MotionVector, num: i32, den: i32) -> MotionVector => project_scaled(mv, i64::from(clamped_tmvp_factor(num, den)));
    fn project_scaled(mv: MotionVector, scale: i64) -> MotionVector => {
        let b = (1 << 16) - 1;
        MotionVector { row: round2_signed(i64::from(mv.row) * scale, 14).clamp(-b, b) as i32, col: round2_signed(i64::from(mv.col) * scale, 14).clamp(-b, b) as i32 }
    };
    fn tmvp_projection_factor(num: i32, roff: i32, side: usize) -> Option<i32> => {
        if roff.abs() > MAX_FRAME_DISTANCE || (side == 0 && roff < 0) || (side == 1 && roff > 0) || num.abs() > MAX_FRAME_DISTANCE { return None; }
        DIV_MULT.get(roff.unsigned_abs() as usize).copied().map(|s| num.clamp(-MAX_FRAME_DISTANCE, MAX_FRAME_DISTANCE) * s)
    };
    fn clamped_tmvp_factor(num: i32, den: i32) -> i32 => num.clamp(-MAX_FRAME_DISTANCE, MAX_FRAME_DISTANCE) * DIV_MULT[den.clamp(0, MAX_FRAME_DISTANCE) as usize];
    fn derive_mv_from_trajectories(cand: MotionVector, dst: MotionVector, ct: MotionVector) -> MotionVector => MotionVector {
        row: cand.row.saturating_add(dst.row).saturating_sub(ct.row).clamp(-MV_LIMIT, MV_LIMIT),
        col: cand.col.saturating_add(dst.col).saturating_sub(ct.col).clamp(-MV_LIMIT, MV_LIMIT),
    };
#[cfg(test)]
    const fn compress_tmvp_component(v: i32) -> i32 => {
        let a = v.unsigned_abs();
        let sl = 27u32.saturating_sub(a.leading_zeros());
        let magnitude = ((a >> sl) + (sl << 4)) as i32;
        if v < 0 { -magnitude } else { magnitude }
    };
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct CompressedTemporalMv {
    row: i8,
    col: i8,
}

/// A [`StoredTemporalCell`] by field.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct TemporalMotionCell {
    ref_indices: [u8; 2],
    mvs: [CompressedTemporalMv; 2],
}

#[cfg(test)]
impl CompressedTemporalMv {
    const ZERO: Self = Self { row: 0, col: 0 };
}

#[cfg(test)]
impl TemporalMotionCell {
    const fn store(self) -> StoredTemporalCell {
        let ([ref0, ref1], [a, b]) = (self.ref_indices, self.mvs);
        [
            ref0,
            a.row as u8,
            a.col as u8,
            ref1,
            b.row as u8,
            b.col as u8,
        ]
    }

    fn load([ref0, row0, col0, ref1, row1, col1]: StoredTemporalCell) -> Self {
        let mv = |row: u8, col: u8| CompressedTemporalMv {
            row: row as i8,
            col: col as i8,
        };
        Self {
            ref_indices: [ref0, ref1],
            mvs: [mv(row0, col0), mv(row1, col1)],
        }
    }
}

#[cfg(test)]
fn compress_tmvp_mv(mv: MotionVector) -> CompressedTemporalMv {
    let [row, col] = [mv.row, mv.col].map(|v| compress_tmvp_component(v) as i8);
    CompressedTemporalMv { row, col }
}

#[cfg(test)]
fn sampled_temporal_position(
    y8: usize,
    x8: usize,
    projected_mv: MotionVector,
    projection_step: usize,
    tmvp_unit_size8: usize,
    (width8, height8): (usize, usize),
) -> Option<(usize, usize)> {
    let projected_y8 = project_no_constraint(y8, projected_mv.row, height8)?;
    let projected_x8 = project_no_constraint(x8, projected_mv.col, width8)?;
    debug_assert!(projection_step.is_power_of_two());
    let step_mask = projection_step - 1;
    let projected_y8 = projected_y8 & !step_mask;
    let projected_x8 = projected_x8 & !step_mask;
    tmvp_position_is_near(
        y8,
        x8,
        projected_y8,
        projected_x8,
        projection_step,
        tmvp_unit_size8,
    )
    .then_some((projected_y8, projected_x8))
}

#[cfg(test)]
fn tmvp_position_is_near(
    source_y8: usize,
    source_x8: usize,
    projected_y8: usize,
    projected_x8: usize,
    projection_step: usize,
    tmvp_unit_size8: usize,
) -> bool {
    let tmvp_unit_size8 = tmvp_unit_size8.max(1);
    debug_assert!(tmvp_unit_size8.is_power_of_two());
    let unit_mask = tmvp_unit_size8 - 1;
    let base_y8 = projected_y8 & !unit_mask;
    let base_x8 = projected_x8 & !unit_mask;
    let horizontal_offset8 = if projection_step > 1 {
        tmvp_unit_size8
    } else {
        tmvp_unit_size8 / 2
    };
    source_y8 >= base_y8
        && source_y8 < base_y8.saturating_add(tmvp_unit_size8)
        && source_x8 >= base_x8.saturating_sub(horizontal_offset8)
        && source_x8
            < base_x8
                .saturating_add(tmvp_unit_size8)
                .saturating_add(horizontal_offset8)
}

#[cfg(test)]
fn project_tmvp_mv_with_factor(
    mv: MotionVector,
    numerator: i32,
    denominator: i32,
    factor: i32,
) -> MotionVector {
    if mv.row.unsigned_abs() > REFMVS_LIMIT as u32 || mv.col.unsigned_abs() > REFMVS_LIMIT as u32 {
        return project_mv(mv, numerator, denominator);
    }
    let project = |component: i32| {
        let scaled = component * factor;
        let magnitude = scaled.abs();
        let rounded = (magnitude + (1 << 13)) >> 14;
        if scaled < 0 { -rounded } else { rounded }.clamp(-MV_LIMIT, MV_LIMIT)
    };
    MotionVector {
        row: project(mv.row),
        col: project(mv.col),
    }
}

#[cfg(test)]
fn project_tmvp_mv(mv: MotionVector, numerator: i32, denominator: i32) -> MotionVector {
    let factor = clamped_tmvp_factor(numerator, denominator);
    let denominator = denominator.clamp(0, MAX_FRAME_DISTANCE);
    let numerator = numerator.clamp(-MAX_FRAME_DISTANCE, MAX_FRAME_DISTANCE);
    project_tmvp_mv_with_factor(mv, numerator, denominator, factor)
}

#[cfg(test)]
fn uncompress_tmvp_mv(mv: CompressedTemporalMv) -> MotionVector {
    MotionVector {
        row: uncompress_tmvp_component(i32::from(mv.row)),
        col: uncompress_tmvp_component(i32::from(mv.col)),
    }
}

#[cfg(test)]
fn uncompress_tmvp_component(value: i32) -> i32 {
    let abs_value = value.unsigned_abs();
    let step_log2 = ((abs_value >> 4) as i32 - 1).max(0) as u32;
    let uncompressed = ((abs_value - (step_log2 << 4)) << step_log2) as i32;
    if value < 0 {
        -uncompressed
    } else {
        uncompressed
    }
}

#[cfg(test)]
mod tests;
