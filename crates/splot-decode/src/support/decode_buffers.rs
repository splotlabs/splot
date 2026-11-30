// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Shared frame-plane storage and filter-record capacity hints for one decode.

use std::sync::Arc;

use parking_lot::Mutex;

use crate::filters::wienerns_lr::FrameFilterRecordCapacities;
use crate::prediction::inter::{
    OwnedTrajectoryFields, OwnedTrajectoryScratch, ReconRowBuffers, StoredTemporalCell,
    TemporalMotionBlock, TemporalMvContext, TileParseState,
};

/// Upper bound on items held per context pool.
const MAX_POOLED_ITEMS: usize = 16;

/// Upper bound on cell count kept in a context pool.
const MAX_POOLED_CELLS: usize = 1 << 24;

/// Shared bounded capacity pool for a single decode context.
#[derive(Debug)]
pub(crate) struct BoundedCapacityPool<T> {
    items: Mutex<Vec<T>>,
    limit: usize,
}

impl<T> Default for BoundedCapacityPool<T> {
    fn default() -> Self {
        Self {
            items: Mutex::new(Vec::new()),
            limit: MAX_POOLED_ITEMS,
        }
    }
}

impl<T> BoundedCapacityPool<T> {
    pub(crate) fn take(&self, needed: usize, capacity_of: impl Fn(&T) -> usize) -> Option<T> {
        let mut items = self.items.lock();
        let index = items
            .iter()
            .enumerate()
            .filter(|(_, item)| capacity_of(item) > 0)
            .min_by_key(|(_, item)| match capacity_of(item) {
                capacity if capacity >= needed && capacity / 2 <= needed => (0, capacity),
                capacity if capacity < needed => (1, usize::MAX - capacity),
                capacity => (2, capacity),
            })
            .map(|(index, _)| index)?;
        Some(items.swap_remove(index))
    }

    pub(crate) fn give(&self, item: T, capacity_of: impl Fn(&T) -> usize) {
        let capacity = capacity_of(&item);
        if capacity == 0 || capacity > MAX_POOLED_CELLS {
            return;
        }
        let mut items = self.items.lock();
        if items.len() < self.limit {
            items.push(item);
        } else if let Some((smallest_index, smallest)) = items
            .iter()
            .enumerate()
            .min_by_key(|(_, existing)| capacity_of(existing))
            && capacity > capacity_of(smallest)
        {
            items[smallest_index] = item;
        }
    }
}

pub(crate) type TemporalCellPool = BoundedCapacityPool<Vec<StoredTemporalCell>>;

/// A frame walk's temporal context and motion records.
pub(crate) type WalkTemporal = (TemporalMvContext, Vec<TemporalMotionBlock>);

/// The storage one decode's finished work leaves for the work behind it.
#[derive(Default)]
pub(crate) struct DecodeBuffers {
    /// The kernels this decode selected at its start; its workspaces carry
    /// them to the kernels that have a wider form.
    kernels: splot_recon::KernelSelection,
    planes: Arc<splot_recon::PlanePool>,
    tile_records: Mutex<FrameFilterRecordCapacities>,
    /// Sixteen times the running mean of each large row list's length.
    unit_lengths: Mutex<UnitLengths>,
    /// Spent superblock units' row buffers, lent to the next unit parsed.
    units: Mutex<Vec<ReconRowBuffers>>,
    pub(crate) parse_states: Mutex<Vec<TileParseState>>,
    /// Spent filter stripe windows of every frame: a frame's frontier fills
    /// only the few stripes its filters have not run yet.
    pub(crate) filter_windows: Mutex<Vec<splot_recon::RetiredFramePlanes>>,
    /// One walk's temporal state for the whole decode: the inter and TIP output
    /// walks take turns, so a copy per walk or lane is memory nobody reads.
    walk_temporal: Mutex<Option<WalkTemporal>>,
    trajectory_scratch: BoundedCapacityPool<OwnedTrajectoryScratch>,
    trajectory_fields: BoundedCapacityPool<OwnedTrajectoryFields>,
    temporal_cells: Arc<TemporalCellPool>,
}

/// The lengths of a superblock unit's large row lists.
pub(crate) type UnitLengths = [usize; 11];

impl DecodeBuffers {
    /// Opens the storage for one decode that selected no kernels.
    #[cfg(test)]
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Opens the storage for one decode that selected `kernels`.
    pub(crate) fn with_kernels(kernels: splot_recon::KernelSelection) -> Arc<Self> {
        Arc::new(Self {
            kernels,
            ..Self::default()
        })
    }

    pub(crate) fn kernels(&self) -> splot_recon::KernelSelection {
        self.kernels
    }

    /// The kernels of the decode behind `buffers`; work outside a decode,
    /// which has none, selected none.
    pub(crate) fn kernels_of(buffers: Option<&Arc<Self>>) -> splot_recon::KernelSelection {
        buffers.map(|buffers| buffers.kernels).unwrap_or_default()
    }

    /// The frame-sized plane storage, which reconstruction workspaces name so
    /// their buffers come home whichever holder releases them last.
    pub(crate) fn planes(&self) -> &Arc<splot_recon::PlanePool> {
        &self.planes
    }

    /// The record capacities a spent tile reached, for the next tile's set.
    pub(crate) fn tile_record_capacities(&self) -> FrameFilterRecordCapacities {
        *self.tile_records.lock()
    }

    /// Notes the record capacities one spent tile reached.
    pub(crate) fn note_tile_record_capacities(&self, reached: FrameFilterRecordCapacities) {
        self.tile_records.lock().cover(reached);
    }

    /// A spent unit's row buffers, if any is free.
    pub(crate) fn take_unit_buffers(&self) -> Option<ReconRowBuffers> {
        self.units.lock().pop()
    }

    /// Takes back a committed unit's row buffers.
    pub(crate) fn give_unit_buffers(&self, buffers: ReconRowBuffers) {
        self.units.lock().push(buffers);
    }

    /// The running mean of each large row list's length.
    pub(crate) fn unit_lengths(&self) -> UnitLengths {
        self.unit_lengths.lock().map(|mean| mean / 16)
    }

    /// Folds one spent unit's list lengths into the decode's running mean,
    /// over about the last sixteen units, and returns that mean.
    pub(crate) fn note_unit_lengths(&self, used: UnitLengths) -> UnitLengths {
        let mut means = self.unit_lengths.lock();
        for (mean, used) in means.iter_mut().zip(used) {
            *mean = (*mean - *mean / 16).saturating_add(used);
        }
        means.map(|mean| mean / 16)
    }

    /// Lends the decode's walk temporal state to one walk, or a new one when
    /// another walk holds it or there are no decode buffers.
    pub(crate) fn lend_temporal(buffers: Option<&Self>) -> TemporalLease<'_> {
        let (temporal, records) = buffers
            .and_then(|buffers| buffers.walk_temporal.lock().take())
            .unwrap_or_else(|| (TemporalMvContext::empty(), Vec::new()));
        TemporalLease {
            buffers,
            temporal,
            records,
        }
    }

    pub(crate) fn take_trajectory_scratch(&self, cells: usize) -> OwnedTrajectoryScratch {
        self.trajectory_scratch
            .take(cells, OwnedTrajectoryScratch::capacity)
            .unwrap_or_default()
    }

    pub(crate) fn give_trajectory_scratch(&self, scratch: OwnedTrajectoryScratch) {
        self.trajectory_scratch
            .give(scratch, OwnedTrajectoryScratch::capacity);
    }

    pub(crate) fn take_trajectory_fields(&self, cells: usize) -> Option<OwnedTrajectoryFields> {
        self.trajectory_fields
            .take(cells, OwnedTrajectoryFields::capacity)
    }

    pub(crate) fn give_trajectory_fields(&self, mut fields: OwnedTrajectoryFields) {
        fields.clear();
        self.trajectory_fields
            .give(fields, OwnedTrajectoryFields::capacity);
    }

    pub(crate) fn temporal_cells(&self) -> &Arc<TemporalCellPool> {
        &self.temporal_cells
    }
}

/// The temporal state lent to one walk, given back however the walk ends.
pub(crate) struct TemporalLease<'a> {
    buffers: Option<&'a DecodeBuffers>,
    pub(crate) temporal: TemporalMvContext,
    pub(crate) records: Vec<TemporalMotionBlock>,
}

impl Drop for TemporalLease<'_> {
    fn drop(&mut self) {
        if let Some(buffers) = self.buffers {
            let temporal = core::mem::replace(&mut self.temporal, TemporalMvContext::empty());
            *buffers.walk_temporal.lock() = Some((temporal, core::mem::take(&mut self.records)));
        }
    }
}

/// Sizes an emptied unit list for the next unit: to twice the decode's
/// typical length for it when its capacity is under the typical length, or
/// over three times it and 8 KiB. Pooled buffers otherwise each climb to the
/// largest unit any of them has held. The list is empty, so a fresh
/// allocation replaces it without a copy.
pub(crate) fn fit_list<E>(list: &mut Vec<E>, typical: usize) {
    debug_assert!(list.is_empty());
    let keep = typical.saturating_mul(2);
    let floor = (8 << 10) / core::mem::size_of::<E>().max(1);
    if list.capacity() < typical || list.capacity() > keep.saturating_add(keep / 2).max(floor) {
        *list = Vec::with_capacity(keep);
    }
}
