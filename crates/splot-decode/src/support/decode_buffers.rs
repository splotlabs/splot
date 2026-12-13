// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Shared frame-plane storage and filter-record capacity hints for one decode.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use parking_lot::Mutex;

use crate::filters::wienerns_lr::FrameFilterRecordCapacities;
use crate::prediction::inter::{
    OwnedTrajectoryFields, OwnedTrajectoryScratch, ReconRow, StoredTemporalCell,
    TemporalMotionBlock, TemporalMvContext, TileParseState,
};

const MAX_POOLED_ITEMS: usize = 16;
pub(crate) const MAX_POOLED_BYTES: usize = 16 << 20;
pub(crate) const MAX_POOL_TOTAL_BYTES: usize = 32 << 20;
const MAX_POOLED_UNITS: usize = 1024;
pub(crate) const MAX_UNIT_BYTES: usize = 2 << 20;

pub(crate) fn capacity_bytes<T>(values: &Vec<T>) -> usize {
    values.capacity().saturating_mul(size_of::<T>())
}

/// Stores `value` into an empty mutex-guarded slot, failing with `err` if already occupied.
pub(crate) fn restore_slot<T>(
    slot: &Mutex<Option<T>>,
    value: T,
    err: fn() -> crate::DecodeError,
) -> crate::Result<()> {
    let mut guard = slot.lock();
    if guard.is_some() {
        return Err(err());
    }
    *guard = Some(value);
    Ok(())
}

/// Lease tracking one live superblock unit's row buffers until returned or dropped.
pub(crate) struct LiveUnitLease {
    buffers: Arc<DecodeBuffers>,
    bytes: usize,
}

impl LiveUnitLease {
    pub(crate) fn account_growth(&mut self, row: &ReconRow) {
        let bytes = row.allocated_bytes();
        if bytes > self.bytes {
            self.buffers
                .live_unit_bytes
                .fetch_add(bytes - self.bytes, Ordering::AcqRel);
            self.bytes = bytes;
        }
    }
}

impl Drop for LiveUnitLease {
    fn drop(&mut self) {
        self.buffers
            .live_unit_bytes
            .fetch_sub(self.bytes, Ordering::AcqRel);
        self.buffers.live_units.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Default)]
struct ActiveCommitState {
    next_seq: u64,
    /// Uncommitted split-frame sequence numbers in ascending order.
    active: Vec<u64>,
}

/// Tracks uncommitted split frames so parse backpressure always exempts the oldest uncommitted frame even when later frames commit or fail out of order.
#[derive(Default)]
struct ActiveCommitTracker {
    oldest: AtomicU64,
    state: Mutex<ActiveCommitState>,
}

impl ActiveCommitTracker {
    fn register(&self) -> u64 {
        let mut state = self.state.lock();
        let seq = state.next_seq;
        state.next_seq = seq.saturating_add(1);
        state.active.push(seq);
        if state.active.len() == 1 {
            self.oldest.store(seq, Ordering::Release);
        }
        seq
    }

    fn complete(&self, seq: u64) -> bool {
        let mut state = self.state.lock();
        if let Ok(pos) = state.active.binary_search(&seq) {
            state.active.remove(pos);
        }
        let next_oldest = state.active.first().copied().unwrap_or(state.next_seq);
        self.oldest.swap(next_oldest, Ordering::AcqRel) != next_oldest
    }

    #[inline]
    fn is_oldest(&self, seq: u64) -> bool {
        seq == self.oldest.load(Ordering::Acquire)
    }
}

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
pub struct BufferPool<T>(Mutex<PoolState<T>>);

impl<T> Default for BufferPool<T> {
    fn default() -> Self {
        Self(Mutex::new(PoolState::default()))
    }
}

impl<T> BufferPool<T> {
    pub(crate) fn take(&self) -> Option<T> {
        self.take_sized().map(|(item, _)| item)
    }

    fn take_sized(&self) -> Option<(T, usize)> {
        let mut state = self.0.lock();
        let entry = state.items.pop()?;
        state.total_bytes -= entry.1;
        Some(entry)
    }
    pub(crate) fn give(&self, item: T, capacity_bytes: usize) {
        self.give_bounded(item, capacity_bytes, MAX_POOLED_ITEMS, MAX_POOLED_BYTES);
    }

    fn give_bounded(&self, item: T, capacity_bytes: usize, max_items: usize, max_bytes: usize) {
        if capacity_bytes == 0 || capacity_bytes > max_bytes {
            return;
        }
        let mut state = self.0.lock();
        if state.items.len() < max_items
            && state.total_bytes.saturating_add(capacity_bytes) <= MAX_POOL_TOTAL_BYTES
        {
            state.total_bytes += capacity_bytes;
            state.items.push((item, capacity_bytes));
        }
    }
}

pub(crate) type TemporalCellPool = BufferPool<Vec<StoredTemporalCell>>;
pub(crate) type SegmentIdCellPool = BufferPool<Vec<u8>>;

/// A frame walk's temporal context and motion records.
pub(crate) type WalkTemporal = (TemporalMvContext, Vec<TemporalMotionBlock>);

/// The storage one decode's finished work leaves for the work behind it.
#[derive(Default)]
pub(crate) struct DecodeBuffers {
    /// The kernels this decode selected at its start; its workspaces carry them to the kernels that have a wider form.
    kernels: splot_recon::KernelSelection,
    planes: Arc<splot_recon::PlanePool>,
    tile_records: Mutex<FrameFilterRecordCapacities>,
    /// Spent superblock units' row buffers, lent to the next unit parsed.
    units: BufferPool<ReconRow>,
    /// Superblock units currently checked out across in-flight frames.
    live_units: AtomicUsize,
    live_unit_bytes: AtomicUsize,
    active_commits: ActiveCommitTracker,
    pub(crate) parse_states: Mutex<Vec<TileParseState>>,
    /// Spent filter stripe windows of every frame: a frame's frontier fills only the few stripes its filters have not run yet.
    pub(crate) filter_windows: Mutex<Vec<splot_recon::RetiredFramePlanes>>,
    /// One walk's temporal state for the whole decode: the inter and TIP output walks take turns, so a copy per walk or lane is memory nobody reads.
    walk_temporal: Mutex<Option<WalkTemporal>>,
    trajectory_scratch: BufferPool<OwnedTrajectoryScratch>,
    trajectory_fields: BufferPool<OwnedTrajectoryFields>,
    temporal_cells: Arc<TemporalCellPool>,
    segment_id_cells: Arc<SegmentIdCellPool>,
    deblock_grids: BufferPool<crate::filters::deblock::DeblockGridStorage>,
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

    /// The kernels of the decode behind `buffers`; work outside a decode, which has none, selected none.
    pub(crate) fn kernels_of(buffers: Option<&Arc<Self>>) -> splot_recon::KernelSelection {
        buffers.map(|buffers| buffers.kernels).unwrap_or_default()
    }

    /// The frame-sized plane storage, which reconstruction workspaces name so their buffers come home whichever holder releases them last.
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

    #[cfg(test)]
    pub(crate) fn take_unit_buffers(&self) -> Option<ReconRow> {
        self.units.take()
    }

    /// Checks out row buffers for one parsed superblock unit and returns a lease that tracks it as live until committed or dropped.
    pub(crate) fn checkout_unit_buffers(self: &Arc<Self>) -> (ReconRow, LiveUnitLease) {
        let (buffers, bytes) = self.units.take_sized().unwrap_or_default();
        if bytes != 0 {
            self.live_unit_bytes.fetch_add(bytes, Ordering::AcqRel);
        }
        self.live_units.fetch_add(1, Ordering::AcqRel);
        (
            buffers,
            LiveUnitLease {
                buffers: Arc::clone(self),
                bytes,
            },
        )
    }

    /// Number of checked-out superblock unit buffers not yet committed or dropped.
    pub(crate) fn live_units(&self) -> usize {
        self.live_units.load(Ordering::Acquire)
    }

    pub(crate) fn unit_budget_full(&self, count: usize) -> bool {
        self.live_units() >= count
            || self.live_unit_bytes.load(Ordering::Acquire) >= MAX_POOL_TOTAL_BYTES
    }

    /// Registers one in-flight split frame in decode order for backpressure exemption.
    pub(crate) fn register_commit(&self) -> u64 {
        self.active_commits.register()
    }

    /// Marks split frame `seq` as committed or failed; returns whether the oldest uncommitted frame advanced.
    pub(crate) fn complete_commit(&self, seq: u64) -> bool {
        self.active_commits.complete(seq)
    }

    /// Whether `seq` is the oldest uncommitted split frame (always exempt from parse backpressure).
    #[inline]
    pub(crate) fn is_oldest_commit(&self, seq: u64) -> bool {
        self.active_commits.is_oldest(seq)
    }

    /// Takes back a committed unit's row buffers, dropping empty, oversized, or overflow buffers so a burst cannot pin unbounded memory.
    pub(crate) fn give_unit_buffers(&self, buffers: ReconRow) {
        let bytes = buffers.allocated_bytes();
        self.units
            .give_bounded(buffers, bytes, MAX_POOLED_UNITS, MAX_UNIT_BYTES);
    }

    /// Lends the decode's walk temporal state to one walk, or a new one when another walk holds it or there are no decode buffers.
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
    pub(crate) fn segment_id_cells(&self) -> &Arc<SegmentIdCellPool> {
        &self.segment_id_cells
    }
    pub(crate) fn take_deblock_grids(&self) -> crate::filters::deblock::DeblockGridStorage {
        self.deblock_grids.take().unwrap_or_default()
    }
    pub(crate) fn give_deblock_grids(&self, grids: crate::filters::deblock::DeblockGridStorage) {
        let bytes = grids.capacity_bytes();
        self.deblock_grids.give(grids, bytes);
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
        buffers.give_unit_buffers(ReconRow::default());
        assert!(buffers.take_unit_buffers().is_none());
        let mut oversized = ReconRow::default();
        oversized.reserve_for_test((MAX_UNIT_BYTES / size_of::<i32>()) + 1);
        assert!(oversized.allocated_bytes() > MAX_UNIT_BYTES);
        buffers.give_unit_buffers(oversized);
        assert!(buffers.take_unit_buffers().is_none());
        for _ in 0..(MAX_POOLED_UNITS + 8) {
            let mut unit = ReconRow::default();
            unit.reserve_for_test(64);
            buffers.give_unit_buffers(unit);
        }
        let mut count = 0;
        while buffers.take_unit_buffers().is_some() {
            count += 1;
        }
        assert_eq!(count, MAX_POOLED_UNITS);
    }
    #[test]
    fn checked_out_capacity_counts_before_the_parser_can_publish() {
        let buffers = DecodeBuffers::new();
        let mut row = ReconRow::default();
        row.reserve_for_test(1024);
        let capacity = row.allocated_bytes();
        buffers.give_unit_buffers(row);
        let (_row, lease) = buffers.checkout_unit_buffers();
        assert_eq!(buffers.live_unit_bytes.load(Ordering::Acquire), capacity);
        drop(lease);
        assert_eq!(buffers.live_unit_bytes.load(Ordering::Acquire), 0);
    }

    #[test]
    fn live_units_track_checkout_return_and_drop_without_leaking() {
        let buffers = DecodeBuffers::new();
        assert_eq!(buffers.live_units(), 0);
        buffers.give_unit_buffers(ReconRow::default());
        assert_eq!(buffers.live_units(), 0);
        let (mut returned, returned_lease) = buffers.checkout_unit_buffers();
        returned.reserve_for_test(64);
        let (_dropped, dropped_lease) = buffers.checkout_unit_buffers();
        let (mut oversized, oversized_lease) = buffers.checkout_unit_buffers();
        oversized.reserve_for_test((MAX_UNIT_BYTES / size_of::<i32>()) + 1);
        assert_eq!(buffers.live_units(), 3);
        buffers.give_unit_buffers(returned);
        drop(returned_lease);
        assert_eq!(buffers.live_units(), 2);
        buffers.give_unit_buffers(oversized);
        drop(oversized_lease);
        assert_eq!(buffers.live_units(), 1);
        drop(dropped_lease);
        assert_eq!(buffers.live_units(), 0);
    }
    #[test]
    fn active_commit_tracker_exempts_oldest_across_out_of_order_completions() {
        let buffers = DecodeBuffers::new();
        let first = buffers.register_commit();
        let second = buffers.register_commit();
        let third = buffers.register_commit();
        assert!(buffers.is_oldest_commit(first));
        assert!(!buffers.is_oldest_commit(second));
        assert!(!buffers.is_oldest_commit(third));
        assert!(!buffers.complete_commit(second));
        assert!(buffers.is_oldest_commit(first));
        assert!(!buffers.is_oldest_commit(third));
        assert!(buffers.complete_commit(first));
        assert!(!buffers.is_oldest_commit(first));
        assert!(buffers.is_oldest_commit(third));
        assert!(buffers.complete_commit(third));
        assert!(!buffers.is_oldest_commit(third));
    }
}
