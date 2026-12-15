// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Shared storage for one decode.

use std::sync::Arc;

use parking_lot::Mutex;

use crate::prediction::inter::{
    OwnedTrajectoryFields, OwnedTrajectoryScratch, ReconRow, StoredTemporalCell, TemporalMvContext,
    TileParsePool,
};

pub(crate) type TemporalCellPool = Mutex<Vec<Vec<StoredTemporalCell>>>;
pub(crate) type SegmentIdCellPool = Mutex<Vec<Vec<u8>>>;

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
pub_structs! {
    #[derive(Default)]
    pub(crate) struct DecodeBuffers {
        kernels: splot_recon::KernelSelection, planes: Arc<splot_recon::PlanePool>,
        units: Mutex<Vec<ReconRow>>, pub(crate) parse_states: Mutex<TileParsePool>,
        pub(crate) filter_windows: Mutex<Vec<splot_recon::RetiredFramePlanes>>,
        walk_temporal: Mutex<Option<TemporalMvContext>>,
        trajectory_scratch: Mutex<Vec<OwnedTrajectoryScratch>>,
        trajectory_fields: Mutex<Vec<OwnedTrajectoryFields>>,
        temporal_cells: Arc<TemporalCellPool>, segment_id_cells: Arc<SegmentIdCellPool>,
        deblock_grids: Mutex<Vec<crate::filters::deblock::DeblockGridStorage>>,
    }
    pub(crate) struct TemporalLease<'a> {
        buffers: Option<&'a DecodeBuffers>, pub(crate) temporal: TemporalMvContext,
    }
}
impl core::fmt::Debug for DecodeBuffers {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("DecodeBuffers")
            .finish_non_exhaustive()
    }
}
macro_rules! inline_pool_fns {
    ($($fn_name:ident(&$self:ident) -> $ret:ty => $body:expr;)*) => {$(
        #[inline] pub(crate) fn $fn_name(&$self) -> $ret { $body }
    )*};
}
impl DecodeBuffers {
    #[cfg(test)]
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
    pub(crate) fn with_kernels(kernels: splot_recon::KernelSelection) -> Arc<Self> {
        Arc::new(Self {
            kernels,
            ..Self::default()
        })
    }
    #[inline]
    pub(crate) fn kernels_of(buffers: Option<&Arc<Self>>) -> splot_recon::KernelSelection {
        buffers.map(|b| b.kernels).unwrap_or_default()
    }
    inline_pool_fns! {
        kernels(&self) -> splot_recon::KernelSelection => self.kernels;
        planes(&self) -> &Arc<splot_recon::PlanePool> => &self.planes;
        take_unit_buffers(&self) -> Option<ReconRow> => self.units.lock().pop();
        take_trajectory_scratch(&self) -> OwnedTrajectoryScratch => self.trajectory_scratch.lock().pop().unwrap_or_default();
        take_trajectory_fields(&self) -> Option<OwnedTrajectoryFields> => self.trajectory_fields.lock().pop();
        temporal_cells(&self) -> &Arc<TemporalCellPool> => &self.temporal_cells;
        segment_id_cells(&self) -> &Arc<SegmentIdCellPool> => &self.segment_id_cells;
        take_deblock_grids(&self) -> crate::filters::deblock::DeblockGridStorage => self.deblock_grids.lock().pop().unwrap_or_default();
    }
    #[inline]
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
    #[inline]
    pub(crate) fn give_unit_buffers(&self, row: ReconRow) {
        #[cfg(test)]
        let row = row.with_owner(std::sync::Weak::new());
        self.units.lock().push(row);
    }
    #[inline]
    pub(crate) fn lend_temporal(buffers: Option<&Self>) -> TemporalLease<'_> {
        let temporal = buffers
            .and_then(|b| b.walk_temporal.lock().take())
            .unwrap_or_else(TemporalMvContext::empty);
        TemporalLease { buffers, temporal }
    }
    #[inline]
    pub(crate) fn give_trajectory_scratch(&self, scratch: OwnedTrajectoryScratch) {
        self.trajectory_scratch.lock().push(scratch);
    }
    #[inline]
    pub(crate) fn give_trajectory_fields(&self, mut fields: OwnedTrajectoryFields) {
        fields.clear();
        self.trajectory_fields.lock().push(fields);
    }
    #[inline]
    pub(crate) fn give_deblock_grids(&self, grids: crate::filters::deblock::DeblockGridStorage) {
        if grids.has_storage() {
            self.deblock_grids.lock().push(grids);
        }
    }
}
impl Drop for TemporalLease<'_> {
    fn drop(&mut self) {
        if let Some(buffers) = self.buffers {
            let temporal = core::mem::replace(&mut self.temporal, TemporalMvContext::empty());
            *buffers.walk_temporal.lock() = Some(temporal);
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
