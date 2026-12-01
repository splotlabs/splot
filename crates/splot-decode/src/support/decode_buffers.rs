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

const MAX_POOLED_ITEMS: usize = 16;
const MAX_POOLED_BYTES: usize = 16 << 20;
const MAX_POOL_TOTAL_BYTES: usize = 32 << 20;

#[derive(Debug)]
struct PoolState<T> {
    items: Vec<(T, usize)>,
    total_bytes: usize,
}

impl<T> Default for PoolState<T> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            total_bytes: 0,
        }
    }
}

/// Byte-capped LIFO pool shared by one decode context.
#[derive(Debug)]
pub(crate) struct BufferPool<T>(Mutex<PoolState<T>>);

impl<T> Default for BufferPool<T> {
    fn default() -> Self {
        Self(Mutex::new(PoolState::default()))
    }
}

impl<T> BufferPool<T> {
    pub(crate) fn take(&self) -> Option<T> {
        let mut state = self.0.lock();
        let (item, bytes) = state.items.pop()?;
        state.total_bytes = state.total_bytes.saturating_sub(bytes);
        Some(item)
    }

    pub(crate) fn give(&self, item: T, capacity_bytes: usize) {
        if capacity_bytes == 0 || capacity_bytes > MAX_POOLED_BYTES {
            return;
        }
        let mut state = self.0.lock();
        if state.items.len() < MAX_POOLED_ITEMS
            && state.total_bytes.saturating_add(capacity_bytes) <= MAX_POOL_TOTAL_BYTES
        {
            state.total_bytes += capacity_bytes;
            state.items.push((item, capacity_bytes));
        }
    }
}

pub(crate) type TemporalCellPool = BufferPool<Vec<StoredTemporalCell>>;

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
    trajectory_scratch: BufferPool<OwnedTrajectoryScratch>,
    trajectory_fields: BufferPool<OwnedTrajectoryFields>,
    temporal_cells: Arc<TemporalCellPool>,
}

impl core::fmt::Debug for DecodeBuffers {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("DecodeBuffers")
            .finish_non_exhaustive()
    }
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

    pub(crate) fn take_trajectory_scratch(&self) -> OwnedTrajectoryScratch {
        self.trajectory_scratch.take().unwrap_or_default()
    }

    pub(crate) fn give_trajectory_scratch(&self, scratch: OwnedTrajectoryScratch) {
        let bytes = scratch.capacity_bytes();
        self.trajectory_scratch.give(scratch, bytes);
    }

    pub(crate) fn take_trajectory_fields(&self) -> Option<OwnedTrajectoryFields> {
        self.trajectory_fields.take()
    }

    pub(crate) fn give_trajectory_fields(&self, mut fields: OwnedTrajectoryFields) {
        fields.clear();
        let bytes = fields.capacity_bytes();
        self.trajectory_fields.give(fields, bytes);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_pool_rejects_zero_and_oversized_and_caps_item_count() {
        let pool = BufferPool::<u32>::default();
        pool.give(1, 0);
        assert!(pool.take().is_none());

        pool.give(2, MAX_POOLED_BYTES + 1);
        assert!(pool.take().is_none());

        for value in 0..(MAX_POOLED_ITEMS + 4) {
            pool.give(value as u32, 64);
        }
        let mut popped = Vec::new();
        while let Some(item) = pool.take() {
            popped.push(item);
        }
        assert_eq!(popped.len(), MAX_POOLED_ITEMS);
        assert_eq!(popped.first().copied(), Some((MAX_POOLED_ITEMS - 1) as u32));

        let per_item = MAX_POOLED_BYTES;
        let expected_fit = MAX_POOL_TOTAL_BYTES / per_item;
        for value in 0..(expected_fit + 2) {
            pool.give(value as u32, per_item);
        }
        let mut big = Vec::new();
        while let Some(item) = pool.take() {
            big.push(item);
        }
        assert_eq!(big.len(), expected_fit);
        pool.give(99, per_item);
        assert_eq!(pool.take(), Some(99));
    }
}
