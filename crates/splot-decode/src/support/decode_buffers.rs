// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Shared frame-plane storage and filter-record capacity hints for one decode.

use std::sync::Arc;

use parking_lot::Mutex;

use crate::filters::wienerns_lr::FrameFilterRecordCapacities;
use crate::prediction::inter::{
    OwnedTrajectoryFields, OwnedTrajectoryScratch, ReconRow, StoredTemporalCell,
    TemporalMotionBlock, TemporalMvContext, TileParsePool,
};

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

pub(crate) type TemporalCellPool = Mutex<Vec<Vec<StoredTemporalCell>>>;
pub(crate) type SegmentIdCellPool = Mutex<Vec<Vec<u8>>>;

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
    units: Mutex<Vec<ReconRow>>,
    pub(crate) parse_states: Mutex<TileParsePool>,
    /// Spent filter stripe windows of every frame: a frame's frontier fills only the few stripes its filters have not run yet.
    pub(crate) filter_windows: Mutex<Vec<splot_recon::RetiredFramePlanes>>,
    /// One walk's temporal state for the whole decode: the inter and TIP output walks take turns, so a copy per walk or lane is memory nobody reads.
    walk_temporal: Mutex<Option<WalkTemporal>>,
    trajectory_scratch: Mutex<Vec<OwnedTrajectoryScratch>>,
    trajectory_fields: Mutex<Vec<OwnedTrajectoryFields>>,
    temporal_cells: Arc<TemporalCellPool>,
    segment_id_cells: Arc<SegmentIdCellPool>,
    deblock_grids: Mutex<Vec<crate::filters::deblock::DeblockGridStorage>>,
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

    pub(crate) fn take_unit_buffers(&self) -> Option<ReconRow> {
        self.units.lock().pop()
    }

    pub(crate) fn checkout_unit_buffers(self: &Arc<Self>) -> ReconRow {
        let row = self.take_unit_buffers().unwrap_or_default();
        #[cfg(test)]
        let row = row.with_owner(Arc::downgrade(self));
        row
    }

    #[cfg(test)]
    pub(crate) fn live_units(self: &Arc<Self>) -> usize {
        Arc::weak_count(self)
    }

    pub(crate) fn give_unit_buffers(&self, row: ReconRow) {
        #[cfg(test)]
        let row = row.with_owner(std::sync::Weak::new());
        self.units.lock().push(row);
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
        self.trajectory_scratch.lock().pop().unwrap_or_default()
    }
    pub(crate) fn give_trajectory_scratch(&self, scratch: OwnedTrajectoryScratch) {
        self.trajectory_scratch.lock().push(scratch);
    }
    pub(crate) fn take_trajectory_fields(&self) -> Option<OwnedTrajectoryFields> {
        self.trajectory_fields.lock().pop()
    }
    pub(crate) fn give_trajectory_fields(&self, mut fields: OwnedTrajectoryFields) {
        fields.clear();
        self.trajectory_fields.lock().push(fields);
    }
    pub(crate) fn temporal_cells(&self) -> &Arc<TemporalCellPool> {
        &self.temporal_cells
    }
    pub(crate) fn segment_id_cells(&self) -> &Arc<SegmentIdCellPool> {
        &self.segment_id_cells
    }
    pub(crate) fn take_deblock_grids(&self) -> crate::filters::deblock::DeblockGridStorage {
        self.deblock_grids.lock().pop().unwrap_or_default()
    }
    pub(crate) fn give_deblock_grids(&self, grids: crate::filters::deblock::DeblockGridStorage) {
        if grids.has_storage() {
            self.deblock_grids.lock().push(grids);
        }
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
    fn live_units_track_checkout_return_and_drop_without_leaking() {
        let buffers = DecodeBuffers::new();
        assert_eq!(buffers.live_units(), 0);
        buffers.give_unit_buffers(ReconRow::default());
        assert_eq!(buffers.live_units(), 0);
        let mut returned = buffers.checkout_unit_buffers();
        returned.reserve_for_test(64);
        let dropped = buffers.checkout_unit_buffers();
        let mut oversized = buffers.checkout_unit_buffers();
        oversized.reserve_for_test(((2 << 20) / size_of::<i32>()) + 1);
        assert_eq!(buffers.live_units(), 3);
        buffers.give_unit_buffers(returned);
        assert_eq!(buffers.live_units(), 2);
        buffers.give_unit_buffers(oversized);
        assert_eq!(buffers.live_units(), 1);
        drop(dropped);
        assert_eq!(buffers.live_units(), 0);
    }
}
