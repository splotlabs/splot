// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Publication handles and slot-owned entropy-product writers.

use std::sync::Arc;

use splot_parallel::CompletionCell;

use crate::bitstream::tile_payload::{FrameCdfSubset, FrameSegmentIdMap};
use crate::filters::ccso::CcsoUnitGrid;

macro_rules! fp {
    () => {};
    ($(#[$m:meta])* $vis:vis fn $n:ident ($($a:tt)*) $(-> $t:ty)? => $b:block; $($r:tt)*) => { $(#[$m])* $vis fn $n ($($a)*) $(-> $t)? $b fp! { $($r)* } };
    ($(#[$m:meta])* $vis:vis fn $n:ident ($($a:tt)*) $(-> $t:ty)? => $b:expr; $($r:tt)*) => { $(#[$m])* $vis fn $n ($($a)*) $(-> $t)? { $b } fp! { $($r)* } };
}

/// Shared publication handle for an entropy-phase frame product.
#[derive(Clone, Debug)]
pub struct EntropyProductHandle<T>(Arc<CompletionCell<Option<Arc<T>>>>);
/// Frame CDF handle.
pub type FrameCdfHandle = EntropyProductHandle<FrameCdfSubset>;
/// Segment ID map handle.
pub type SegmentIdMapHandle = EntropyProductHandle<FrameSegmentIdMap>;
/// Shared publication handle for a frame's CCSO grid.
#[derive(Clone, Debug)]
pub struct CcsoGridHandle(Arc<CompletionCell<Option<PublishedCcso>>>);

pub_structs! {
    #[derive(Debug)]
    struct PublishedCcso { visible: Option<Arc<CcsoUnitGrid>>, spare: Option<Arc<CcsoUnitGrid>> }
    /// Collection of publication handles for one frame's entropy products.
    #[derive(Clone)]
    pub struct FrameProducts { pub(crate) frame_cdfs: FrameCdfHandle, pub(crate) ccso_grid: CcsoGridHandle, pub(crate) segment_ids: SegmentIdMapHandle }
    /// Slot-owned writer handle for producing one frame's entropy products.
    pub struct FrameProductWriters {
        #[cfg(feature = "block-evidence")]
        pub(crate) block_evidence: Option<Arc<crate::block_evidence::BlockEvidenceState>>,
        handles: FrameProducts, frame_cdfs: Option<Arc<FrameCdfSubset>>,
        ccso_grid: Option<Arc<CcsoUnitGrid>>, segment_ids: Option<Arc<FrameSegmentIdMap>>,
        segment_id_pool: Option<Arc<crate::support::decode_buffers::SegmentIdCellPool>>, settled: bool,
    }
}

impl<T> EntropyProductHandle<T> {
    #[cfg(test)]
    fn identity(&self) -> *const CompletionCell<Option<Arc<T>>> {
        Arc::as_ptr(&self.0)
    }
    fp! {
        /// Handle for an already settled product.
        pub fn settled(product: Arc<T>) -> Self => Self(Arc::new(CompletionCell::completed(Some(product))));
        pub(crate) fn pending() -> Self => Self(Arc::new(CompletionCell::new()));
        pub(crate) fn fail(&self) => { let _ = self.0.set(None); };
        pub(crate) fn wait(&self) => { let _ = self.0.wait(); };
        /// Returns the settled product, if available.
        pub fn product(&self) -> Option<&Arc<T>> => self.0.get().and_then(Option::as_ref);
        pub(crate) fn is_settled(&self) -> bool => self.0.is_set();
        fn can_reuse(&self) -> bool => Arc::strong_count(&self.0) == 1 && self.0.get().and_then(Option::as_ref).is_none_or(|v| Arc::strong_count(v) == 1);
    }
}

impl CcsoGridHandle {
    fp! {
        /// Handle for an already settled CCSO grid.
        pub fn settled(product: Option<Arc<CcsoUnitGrid>>) -> Self => {
            let spare = product.is_none().then(|| Arc::new(CcsoUnitGrid::spare()));
            Self(Arc::new(CompletionCell::completed(Some(PublishedCcso { visible: product, spare }))))
        };
        fn pending() -> Self => Self(Arc::new(CompletionCell::new()));
        pub(crate) fn fail(&self) => { let _ = self.0.set(None); };
        pub(crate) fn wait(&self) => { let _ = self.0.wait(); };
        pub(crate) fn is_settled(&self) -> bool => self.0.is_set();
        /// Returns the settled CCSO grid option, if available.
        pub fn product(&self) -> Option<&Option<Arc<CcsoUnitGrid>>> => self.0.get().and_then(Option::as_ref).map(|v| &v.visible);
        fn can_reuse(&self) -> bool => Arc::strong_count(&self.0) == 1 && self.0.get().and_then(Option::as_ref).is_none_or(|v| v.spare.as_ref().or(v.visible.as_ref()).is_none_or(|o| Arc::strong_count(o) == 1));
    }
}

impl FrameProducts {
    fp! {
        pub(crate) fn can_reuse(&self) -> bool => self.frame_cdfs.can_reuse() && self.ccso_grid.can_reuse() && self.segment_ids.can_reuse();
        pub(crate) fn claim(&mut self) -> Option<FrameProductWriters> => {
            if !self.can_reuse() { return None; }
            let (Some(cdf), Some(ccso), Some(seg)) = (Arc::get_mut(&mut self.frame_cdfs.0), Arc::get_mut(&mut self.ccso_grid.0), Arc::get_mut(&mut self.segment_ids.0)) else { return None; };
            let (frame_cdfs, ccso_grid, segment_ids) = (cdf.get_mut().and_then(Option::take), ccso.get_mut().and_then(Option::take).and_then(|s| s.spare.or(s.visible)), seg.get_mut().and_then(Option::take));
            cdf.reset(); ccso.reset(); seg.reset();
            Some(FrameProductWriters {
                #[cfg(feature = "block-evidence")]
                block_evidence: None,
                handles: self.clone(), frame_cdfs, ccso_grid, segment_ids, segment_id_pool: None, settled: false,
            })
        };
    }
}

impl FrameProductWriters {
    #[cfg(test)]
    pub(crate) fn fresh() -> Option<Self> {
        FrameProducts::default().claim()
    }

    fp! {
        fn sched_err() -> crate::DecodeError => crate::DecodeHeaderStateError::InvalidInterTileSchedulingState.into();
        pub(crate) fn set_segment_id_pool(&mut self, pool: Arc<crate::support::decode_buffers::SegmentIdCellPool>) => {
            if let Some(m) = self.segment_ids.as_mut().and_then(Arc::get_mut) { m.set_cell_pool(pool.clone()); }
            self.segment_id_pool = Some(pool);
        };
        pub(crate) fn handles(&self) -> FrameProducts => self.handles.clone();
        pub(crate) fn frame_cdfs(&mut self) -> crate::Result<&mut FrameCdfSubset> => Arc::get_mut(self.frame_cdfs.get_or_insert_with(|| Arc::new(FrameCdfSubset::from_defaults()))).ok_or_else(Self::sched_err);
        fn segment_ids_mut(&mut self) -> crate::Result<&mut FrameSegmentIdMap> => Arc::get_mut(self.segment_ids.get_or_insert_with(|| Arc::new(FrameSegmentIdMap::empty_pooled(self.segment_id_pool.clone())))).ok_or_else(Self::sched_err);
        pub(crate) fn segment_ids(&mut self, mi_rows: usize, mi_cols: usize, enabled: bool) -> crate::Result<Option<&mut FrameSegmentIdMap>> => {
            if !enabled {
                match self.segment_ids.as_mut().and_then(Arc::get_mut) {
                    Some(m) => m.clear_empty(),
                    None => self.segment_ids = Some(Arc::new(FrameSegmentIdMap::empty_pooled(self.segment_id_pool.clone()))),
                }
                return Ok(None);
            }
            let out = self.segment_ids_mut()?;
            out.reset(mi_rows, mi_cols).map_err(|e| super::block::segment_map_error(&e))?;
            Ok(Some(out))
        };
        pub(crate) fn inherit_segment_ids(&mut self, previous: &FrameSegmentIdMap) -> crate::Result<()> => {
            self.segment_ids_mut()?.copy_from(previous).map_err(|e| super::block::segment_map_error(&e))
        };
        pub(crate) fn ccso_grid(&mut self) -> &mut Arc<CcsoUnitGrid> => self.ccso_grid.get_or_insert_with(|| Arc::new(CcsoUnitGrid::spare()));
        pub(crate) fn take_ccso_blocks(&mut self, active: bool) -> crate::Result<[Vec<u8>; 3]> => {
            if !active && self.ccso_grid.is_none() { return Ok(std::array::from_fn(|_| Vec::new())); }
            Arc::get_mut(self.ccso_grid()).map(CcsoUnitGrid::take_blocks).ok_or_else(Self::sched_err)
        };
        pub(crate) fn finish_ccso(&mut self, state: crate::filters::wienerns_lr::tx_records::ccso::CcsoState) -> crate::Result<Option<Arc<CcsoUnitGrid>>> => {
            if !state.active && self.ccso_grid.is_none() { return Ok(None); }
            let (out, active) = state.finish_into(self.ccso_grid.take().ok_or_else(Self::sched_err)?)?;
            self.ccso_grid = Some(Arc::clone(&out));
            Ok(active.then_some(out))
        };
        pub(crate) fn cdf_output(&self) -> crate::Result<Arc<FrameCdfSubset>> => self.frame_cdfs.as_ref().map(Arc::clone).ok_or_else(Self::sched_err);
        pub(crate) fn finish_segment_ids(&self) -> crate::Result<Arc<FrameSegmentIdMap>> => self.segment_ids.as_ref().map(Arc::clone).ok_or_else(Self::sched_err);
        pub(crate) fn settle(mut self, frame_cdfs: Arc<FrameCdfSubset>, ccso_grid: Option<Arc<CcsoUnitGrid>>, segment_ids: Arc<FrameSegmentIdMap>) -> FrameProducts => {
            self.settle_entropy(frame_cdfs, segment_ids);
            self.settle_ccso(ccso_grid)
        };
        pub(crate) fn settle_entropy(&mut self, frame_cdfs: Arc<FrameCdfSubset>, segment_ids: Arc<FrameSegmentIdMap>) => {
            self.frame_cdfs.take(); self.segment_ids.take();
            let _ = self.handles.frame_cdfs.0.set(Some(frame_cdfs));
            let _ = self.handles.segment_ids.0.set(Some(segment_ids));
        };
        pub(crate) fn settle_ccso(mut self, ccso_grid: Option<Arc<CcsoUnitGrid>>) -> FrameProducts => {
            let spare = self.ccso_grid.take().filter(|o| ccso_grid.as_ref().is_none_or(|v| !Arc::ptr_eq(o, v)));
            let _ = self.handles.ccso_grid.0.set(Some(PublishedCcso { visible: ccso_grid, spare }));
            self.settled = true;
            self.handles.clone()
        };
    }
}

impl Drop for FrameProductWriters {
    fn drop(&mut self) {
        if !self.settled {
            self.handles.frame_cdfs.fail();
            self.handles.ccso_grid.fail();
            self.handles.segment_ids.fail();
        }
    }
}
impl Default for FrameProducts {
    fn default() -> Self {
        Self {
            frame_cdfs: FrameCdfHandle::pending(),
            ccso_grid: CcsoGridHandle::pending(),
            segment_ids: SegmentIdMapHandle::pending(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_cdfs() -> Arc<FrameCdfSubset> {
        Arc::new(FrameCdfSubset::from_defaults())
    }
    fn unit_segments() -> Arc<FrameSegmentIdMap> {
        Arc::new(FrameSegmentIdMap::new(1, 1).unwrap())
    }

    fn pending_deps(slots: &FrameProducts, with_seg: bool) -> super::super::EntropyDependencies {
        super::super::EntropyDependencies {
            cdfs: [Some(slots.frame_cdfs.clone()), None],
            ccso_grids: [Some(slots.ccso_grid.clone()), None, None],
            segment_ids: with_seg.then(|| slots.segment_ids.clone()),
        }
    }

    #[test]
    fn a_pending_reused_ccso_grid_gates_the_filters_not_the_entropy_pass() {
        let mut slots = FrameProducts::default();
        let mut writers = slots.claim().unwrap();
        let deps = pending_deps(&slots, false);
        assert!(!deps.is_settled());
        let grid = Arc::new(CcsoUnitGrid::spare());
        writers.settle_entropy(default_cdfs(), unit_segments());
        assert!(deps.is_settled() && !deps.ccso_settled() && deps.reused_ccso()[0].is_none());
        writers.settle_ccso(Some(Arc::clone(&grid)));
        assert!(deps.ccso_settled());
        assert!(core::ptr::eq(
            deps.reused_ccso()[0].unwrap(),
            Arc::as_ptr(&grid)
        ));
    }

    #[test]
    fn entropy_dependencies_wait_blocks_until_background_settlement() {
        let mut slots = FrameProducts::default();
        let mut writers = slots.claim().unwrap();
        let deps = pending_deps(&slots, true);
        assert!(slots.frame_cdfs.product().is_none());
        let expected_ccso = Arc::new(CcsoUnitGrid::spare());
        std::thread::scope(|scope| {
            let ccso = Arc::clone(&expected_ccso);
            scope.spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(20));
                writers.settle_entropy(default_cdfs(), unit_segments());
                let _ = writers.settle_ccso(Some(ccso));
            });
            deps.wait();
        });
        assert!(slots.frame_cdfs.product().is_some() && slots.segment_ids.product().is_some());
        assert!(core::ptr::eq(
            deps.reused_ccso()[0].unwrap(),
            Arc::as_ptr(&expected_ccso)
        ));
    }

    #[test]
    fn writers_dropped_after_the_entropy_products_fail_only_the_ccso_grid() {
        let mut slots = FrameProducts::default();
        let mut writers = slots.claim().unwrap();
        writers.settle_entropy(default_cdfs(), unit_segments());
        drop(writers);
        assert!(slots.frame_cdfs.product().is_some() && slots.segment_ids.product().is_some());
        assert!(slots.ccso_grid.is_settled() && slots.ccso_grid.product().is_none());
    }

    #[test]
    fn failed_claim_keeps_completed_products_unchanged() {
        let mut slots = FrameProducts::default();
        let writers = slots.claim().unwrap();
        let (cdfs, segments, ccso) = (
            default_cdfs(),
            unit_segments(),
            Arc::new(CcsoUnitGrid::spare()),
        );
        let handles = writers.settle(
            Arc::clone(&cdfs),
            Some(Arc::clone(&ccso)),
            Arc::clone(&segments),
        );
        let ids = (
            handles.frame_cdfs.identity(),
            Arc::as_ptr(&cdfs),
            Arc::as_ptr(&ccso),
            Arc::as_ptr(&segments),
        );
        drop(handles);
        let readers = (Arc::clone(&cdfs), Arc::clone(&ccso), Arc::clone(&segments));

        assert!(slots.claim().is_none() && slots.frame_cdfs.identity() == ids.0);
        assert!(Arc::ptr_eq(slots.frame_cdfs.product().unwrap(), &cdfs));
        assert!(Arc::ptr_eq(
            slots.ccso_grid.product().unwrap().as_ref().unwrap(),
            &ccso
        ));
        assert!(Arc::ptr_eq(slots.segment_ids.product().unwrap(), &segments));

        drop((readers, cdfs, ccso, segments));
        let mut reused = slots.claim().unwrap();
        assert_eq!(std::ptr::from_ref(reused.frame_cdfs().unwrap()), ids.1);
        assert_eq!(Arc::as_ptr(reused.ccso_grid()), ids.2);
        assert_eq!(
            std::ptr::from_ref(reused.segment_ids(1, 1, true).unwrap().unwrap()),
            ids.3
        );
    }

    #[test]
    fn inherited_segment_values_use_current_slot_backing() {
        let mut prev_slots = FrameProducts::default();
        let mut prev = Arc::new(FrameSegmentIdMap::new(2, 3).unwrap());
        Arc::get_mut(&mut prev).unwrap().fill(7);
        let prev_handles =
            prev_slots
                .claim()
                .unwrap()
                .settle(default_cdfs(), None, Arc::clone(&prev));

        let mut cur_slots = FrameProducts::default();
        let warm = unit_segments();
        let warm_ptr = Arc::as_ptr(&warm);
        drop((
            cur_slots
                .claim()
                .unwrap()
                .settle(default_cdfs(), None, Arc::clone(&warm)),
            warm,
        ));

        let mut writers = cur_slots.claim().unwrap();
        writers.inherit_segment_ids(&prev).unwrap();
        let cur = writers.finish_segment_ids().unwrap();
        assert_eq!(
            (cur.as_ref(), cur.block_min(0, 0, 3, 2)),
            (prev.as_ref(), 7)
        );
        assert!(!Arc::ptr_eq(&cur, &prev) && Arc::as_ptr(&cur) == warm_ptr);
        let cur_ptr = Arc::as_ptr(&cur);
        let cur_handles = writers.settle(default_cdfs(), None, Arc::clone(&cur));

        drop((prev_handles, prev));
        assert!(prev_slots.claim().is_some());
        drop((cur_handles, cur));
        let mut reused = cur_slots.claim().unwrap();
        assert_eq!(
            std::ptr::from_ref(reused.segment_ids(2, 3, true).unwrap().unwrap()),
            cur_ptr
        );
    }

    #[test]
    fn ccso_backing_survives_enabled_disabled_enabled() {
        use crate::filters::wienerns_lr::tx_records::ccso::CcsoState;

        let mut slots = FrameProducts::default();
        let mut enabled = slots.claim().unwrap();
        let blocks = enabled.take_ccso_blocks(true).unwrap();
        let state =
            CcsoState::active(4, [true, false, false], [false; 3], (1, 2, 2), blocks).unwrap();
        let first = enabled.finish_ccso(state).unwrap().unwrap();
        let (arc_ptr, vec_ptr) = (Arc::as_ptr(&first), first.plane_blocks(0).unwrap().as_ptr());
        drop((
            enabled.settle(default_cdfs(), Some(Arc::clone(&first)), unit_segments()),
            first,
        ));

        let mut disabled = slots.claim().unwrap();
        let blocks = disabled.take_ccso_blocks(false).unwrap();
        assert_eq!(blocks[0].as_ptr(), vec_ptr);
        assert!(
            disabled
                .finish_ccso(CcsoState::inactive_with(blocks))
                .unwrap()
                .is_none()
        );
        drop(disabled.settle(default_cdfs(), None, unit_segments()));

        let mut reenabled = slots.claim().unwrap();
        let blocks = reenabled.take_ccso_blocks(true).unwrap();
        assert_eq!(blocks[0].as_ptr(), vec_ptr);
        let state =
            CcsoState::active(4, [true, false, false], [false; 3], (1, 1, 1), blocks).unwrap();
        let grid = reenabled.finish_ccso(state).unwrap().unwrap();
        assert_eq!(
            (Arc::as_ptr(&grid), grid.plane_blocks(0).unwrap().as_ptr()),
            (arc_ptr, vec_ptr)
        );
    }
}
