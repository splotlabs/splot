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
const MAX_POOLED_UNITS: usize = 256;
const MAX_UNIT_BYTES: usize = 2 << 20;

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

    /// Takes back a committed unit's row buffers, dropping empty, oversized, or
    /// overflow buffers so a burst cannot pin unbounded memory.
    pub(crate) fn give_unit_buffers(&self, buffers: ReconRowBuffers) {
        let bytes = buffers.allocated_bytes();
        if bytes == 0 || bytes > MAX_UNIT_BYTES {
            return;
        }
        let mut units = self.units.lock();
        if units.len() < MAX_POOLED_UNITS {
            units.push(buffers);
        }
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

    #[test]
    fn unit_buffer_pool_rejects_empty_oversized_and_overflow_units() {
        let buffers = DecodeBuffers::new();
        buffers.give_unit_buffers(ReconRowBuffers::default());
        assert!(buffers.take_unit_buffers().is_none());

        let mut oversized = ReconRowBuffers::default();
        oversized.reserve_for_test((MAX_UNIT_BYTES / size_of::<i32>()) + 1);
        assert!(oversized.allocated_bytes() > MAX_UNIT_BYTES);
        buffers.give_unit_buffers(oversized);
        assert!(buffers.take_unit_buffers().is_none());

        for _ in 0..(MAX_POOLED_UNITS + 8) {
            let mut unit = ReconRowBuffers::default();
            unit.reserve_for_test(64);
            buffers.give_unit_buffers(unit);
        }
        let mut count = 0;
        while buffers.take_unit_buffers().is_some() {
            count += 1;
        }
        assert_eq!(count, MAX_POOLED_UNITS);
    }
}
