// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The shared handle one frame publishes its AV2 § 7.9 motion field through.

use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use splot_parallel::CompletionCell;

use super::find_mv_stack::{
    MotionFieldLayout, TemporalMotionBand, TemporalMotionBlock, TemporalMotionField,
    TemporalMotionFieldMetadata,
};

macro_rules! mf {
    () => {};
    ($(#[$m:meta])* $vis:vis fn $n:ident ($($a:tt)*) $(-> $t:ty)? => $b:block; $($r:tt)*) => { $(#[$m])* $vis fn $n ($($a)*) $(-> $t)? $b mf! { $($r)* } };
    ($(#[$m:meta])* $vis:vis fn $n:ident ($($a:tt)*) $(-> $t:ty)? => $b:expr; $($r:tt)*) => { $(#[$m])* $vis fn $n ($($a)*) $(-> $t)? { $b } mf! { $($r)* } };
}

pub_structs! {
    #[derive(Debug)]
    struct MotionFieldPublication {
        layout: MotionFieldLayout, metadata: CompletionCell<Option<TemporalMotionFieldMetadata>>,
        field: CompletionCell<Option<Arc<TemporalMotionField>>>, bands: Vec<MotionBandSlot>,
        spare_field: Mutex<Option<Arc<TemporalMotionField>>>,
        /// Units per band and units not yet folded, armed by `arm_units`.
        units_per_band: AtomicUsize, pending_units: AtomicUsize,
    }
    #[derive(Debug)]
    struct MotionBandSlot { ready: CompletionCell<Option<TemporalMotionBand>>, building: Mutex<Option<TemporalMotionBand>>, pending: AtomicUsize }
}

impl MotionBandSlot {
    fn new() -> Self {
        Self {
            ready: CompletionCell::new(),
            building: Mutex::new(None),
            pending: AtomicUsize::new(0),
        }
    }
}

/// One frame's § 7.9 temporal motion field, named before it is derived.
#[derive(Clone, Debug)]
pub struct MotionFieldHandle(Arc<MotionFieldPublication>);

impl MotionFieldHandle {
    #[cfg(test)]
    pub(crate) fn owner_count(&self) -> usize {
        Arc::strong_count(&self.0)
    }

    mf! {
        /// Names a field that is already derived.
        pub fn settled(field: TemporalMotionField) -> Self => {
            let (layout, metadata, field) = (field.layout(), field.metadata(), Arc::new(field));
            let mut bands = Vec::with_capacity(layout.band_count());
            TemporalMotionField::shared_bands(&field, |b| bands.push(MotionBandSlot { ready: CompletionCell::completed(Some(b)), ..MotionBandSlot::new() }));
            Self(Arc::new(MotionFieldPublication {
                layout, metadata: CompletionCell::completed(Some(metadata)), field: CompletionCell::completed(Some(field)), bands, spare_field: Mutex::new(None),
                units_per_band: AtomicUsize::new(0), pending_units: AtomicUsize::new(0),
            }))
        };

        pub(crate) fn pending_with_layout(layout: MotionFieldLayout) -> Self => Self(Arc::new(MotionFieldPublication {
            layout, metadata: CompletionCell::new(), field: CompletionCell::new(),
            bands: (0..layout.band_count()).map(|_| MotionBandSlot::new()).collect(),
            spare_field: Mutex::new(Some(Arc::new(TemporalMotionField::empty()))),
            units_per_band: AtomicUsize::new(0), pending_units: AtomicUsize::new(0),
        }));

        pub(crate) fn publish_metadata(&self, metadata: TemporalMotionFieldMetadata) => { let _ = self.0.metadata.set(Some(metadata)); };

        pub(crate) fn publish(&self, field: TemporalMotionField) => {
            if self.0.field.get().is_some() { return; }
            self.publish_metadata(field.metadata());
            let Some(mut shared) = self.0.spare_field.lock().take() else { self.fail(); return; };
            let Some(storage) = Arc::get_mut(&mut shared) else { *self.0.spare_field.lock() = Some(shared); self.fail(); return; };
            storage.replace_keeping_bands(field);
            let mut cells = self.0.bands.iter().take(self.0.layout.band_count());
            TemporalMotionField::shared_bands(&shared, |b| if let Some(c) = cells.next() { let _ = c.ready.set(Some(b)); });
            let _ = self.0.field.set(Some(shared));
        };

        pub(crate) fn begin_bands(&self, metadata: TemporalMotionFieldMetadata) -> crate::Result<()> => {
            self.publish_metadata(metadata);
            for (i, slot) in self.0.bands.iter().take(self.0.layout.band_count()).enumerate() {
                slot.building.lock().get_or_insert_with(|| TemporalMotionBand::vacant(self.0.layout)).reset(self.0.layout, i)?;
            }
            Ok(())
        };

        /// Starts a frame's field whose `units` fold `units_per_band` to a band; bands with no unit publish at once.
        pub(crate) fn begin_units(&self, field: TemporalMotionField, units: usize, units_per_band: usize) -> crate::Result<()> => {
            if field.layout() != self.layout() { return Err(crate::DecodeHeaderStateError::InvalidInterTemporalMotionState.into()); }
            let metadata = field.metadata();
            drop(field);
            self.begin_bands(metadata)?;
            let active = if units_per_band == 0 { 0 } else { units.div_ceil(units_per_band) };
            self.0.units_per_band.store(units_per_band, Ordering::Relaxed);
            self.0.pending_units.store(units, Ordering::Release);
            for (index, slot) in self.0.bands.iter().take(self.0.layout.band_count()).enumerate() {
                slot.pending.store(units.saturating_sub(index.saturating_mul(units_per_band)).min(units_per_band), Ordering::Release);
                if index >= active { self.publish_builder_band(index); }
            }
            if units == 0 { self.publish_whole_from_bands(); }
            Ok(())
        };

        /// Folds unit `ordinal`'s records, given as `segments` in decode order; the last unit of a band publishes it, and the
        /// last unit of all the whole field. Units fold in any order: they cover disjoint motion cells. A fold publishes its band before it
        /// counts toward the field, so the fold that completes the field finds every band published. Returns whether a band published.
        pub(crate) fn fold_unit(&self, ordinal: usize, mut segments: &mut dyn Iterator<Item = &[TemporalMotionBlock]>) -> crate::Result<bool> => {
            let take = |count: &AtomicUsize| count.try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1)).ok().map(|n| n == 1);
            let band = ordinal.checked_div(self.0.units_per_band.load(Ordering::Relaxed)).filter(|&b| b < self.0.layout.band_count());
            let slot = band.and_then(|b| self.0.bands.get(b)).filter(|s| s.building.lock().as_mut().is_some_and(|b| Iterator::all(&mut segments, |r| b.record_blocks(r).is_ok())));
            let invalid = || { self.fail(); Err(crate::DecodeHeaderStateError::InvalidInterTemporalMotionState.into()) };
            let (Some(band), Some(last_of_band)) = (band, slot.and_then(|s| take(&s.pending))) else { return invalid(); };
            if last_of_band { self.publish_builder_band(band); }
            match take(&self.0.pending_units) { Some(true) => self.publish_whole_from_bands(), Some(false) => {} None => return invalid() }
            Ok(last_of_band)
        };

        pub(crate) fn publish_builder_band(&self, index: usize) => {
            if let Some(slot) = self.0.bands.get(index) && let Some(band) = slot.building.lock().take() {
                let _ = slot.ready.set(Some(band.into_shared()));
            }
        };

        pub(crate) fn publish_whole_from_bands(&self) => {
            if self.0.field.get().is_some() { return; }
            let Some(metadata) = self.metadata() else { self.fail(); return; };
            if (0..self.0.layout.band_count()).any(|i| self.band(i).is_none()) { self.fail(); return; }
            let Some(mut field) = self.0.spare_field.lock().take() else { self.fail(); return; };
            let valid = Arc::get_mut(&mut field).is_some_and(|s| s.reset_from_bands(self.0.layout, metadata, (0..self.0.layout.band_count()).filter_map(|i| self.band(i).cloned())));
            if valid { let _ = self.0.field.set(Some(field)); } else { *self.0.spare_field.lock() = Some(field); self.fail(); }
        };

        pub(crate) fn try_retire(&mut self) -> bool => {
            let Some(p) = Arc::get_mut(&mut self.0) else { return false; };
            if let Some(f) = p.field.get_mut().and_then(Option::take) { *p.spare_field.get_mut() = Some(f); }
            for slot in &mut p.bands {
                if let Some(b) = slot.ready.get_mut().and_then(Option::take) && !b.is_field_view() { *slot.building.get_mut() = Some(b); }
                slot.ready.reset();
            }
            if let Some(f) = p.spare_field.get_mut().as_mut() {
                let Some(f) = Arc::get_mut(f) else { return false; };
                f.retire_bands();
            }
            if p.bands.iter_mut().any(|s| s.building.get_mut().as_mut().is_some_and(|b| !b.is_exclusive())) { return false; }
            p.field.reset();
            p.metadata.reset();
            true
        };

        pub(crate) fn reset_layout(&mut self, layout: MotionFieldLayout) -> crate::Result<()> => {
            let p = Arc::get_mut(&mut self.0).ok_or(crate::DecodeHeaderStateError::InvalidInterTemporalMotionState)?;
            p.layout = layout;
            if p.bands.len() < layout.band_count() { p.bands.resize_with(layout.band_count(), MotionBandSlot::new); }
            Ok(())
        };

        pub(crate) fn fail(&self) => {
            let _ = self.0.metadata.set(None);
            for b in self.0.bands.iter().take(self.0.layout.band_count()) { let _ = b.ready.set(None); }
            let _ = self.0.field.set(None);
        };

        pub(crate) fn field(&self) -> Option<&Arc<TemporalMotionField>> => self.0.field.get().and_then(Option::as_ref);
        pub(crate) fn wait_field(&self) => { let _ = self.0.field.wait(); };
        pub(crate) fn layout(&self) -> MotionFieldLayout => self.0.layout;
        pub(crate) fn metadata(&self) -> Option<&TemporalMotionFieldMetadata> => self.0.metadata.get().and_then(Option::as_ref);
        pub(crate) fn band(&self, index: usize) -> Option<&TemporalMotionBand> => self.0.bands.get(index)?.ready.get().and_then(Option::as_ref);
        pub(crate) fn band_publication(&self, index: usize) -> Option<&Option<TemporalMotionBand>> => self.0.bands.get(index)?.ready.get();
        pub(crate) fn metadata_settled(&self) -> bool => self.0.metadata.is_set();
        pub(crate) fn band_settled(&self, index: usize) -> bool => index >= self.0.layout.band_count() || self.0.bands.get(index).is_none_or(|s| s.ready.is_set());
    }
}

#[cfg(test)]
mod tests {
    use super::super::MotionVector;
    use super::super::find_mv_stack::{StoredRef, TemporalRefs};
    use super::*;

    #[test]
    fn resident_fields_wait_for_independent_readers_before_reuse()
    -> Result<(), Box<dyn std::error::Error>> {
        let field = TemporalMotionField::new(40, 8).ok_or("field")?;
        let layout = field.layout();
        let mut handle = MotionFieldHandle::pending_with_layout(layout);
        let publication = Arc::as_ptr(&handle.0);
        let slots = handle.0.bands.as_ptr();
        let mut terminal = None;
        for _ in 0..1200 {
            handle.begin_bands(field.metadata())?;
            for index in 0..layout.band_count() {
                handle.publish_builder_band(index);
            }
            handle.publish_whole_from_bands();
            let reader = handle.field().ok_or("published field")?.clone();
            let address = Arc::as_ptr(&reader);
            assert_eq!(*terminal.get_or_insert(address), address);
            let band = handle.band(0).ok_or("published band")?.clone();
            let saved = reader.clone();
            assert!(!handle.try_retire());
            assert_eq!(reader.as_ref(), saved.as_ref());
            drop(saved);
            drop(reader);
            assert!(!handle.try_retire());
            drop(band);
            assert!(handle.try_retire());
            handle.reset_layout(layout)?;
            assert!(handle.metadata().is_none());
            assert_eq!(Arc::as_ptr(&handle.0), publication);
            assert_eq!(handle.0.bands.as_ptr(), slots);
        }
        let smaller = MotionFieldLayout::new(4, 4, 16).ok_or("smaller layout")?;
        handle.reset_layout(smaller)?;
        handle.begin_bands(field.metadata())?;
        for index in 0..smaller.band_count() {
            handle.publish_builder_band(index);
        }
        handle.publish_whole_from_bands();
        assert_eq!(handle.field().ok_or("smaller field")?.layout(), smaller);
        assert!(handle.band_settled(smaller.band_count()));
        assert!(handle.try_retire());
        handle.reset_layout(layout)?;
        handle.begin_bands(field.metadata())?;
        handle.fail();
        assert!(handle.try_retire());
        Ok(())
    }

    #[test]
    fn settled_fields_always_publish_their_geometry_bands() -> Result<(), Box<dyn std::error::Error>>
    {
        let field = TemporalMotionField::new(40, 8).ok_or("motion field")?;
        let expected = field.clone();
        let layout = field.layout();
        let handle = MotionFieldHandle::settled(field);

        assert_eq!(handle.field().map(Arc::as_ref), Some(&expected));
        assert_eq!(handle.metadata(), Some(&expected.metadata()));
        assert!(
            (0..layout.band_count())
                .all(|index| matches!(handle.band_publication(index), Some(Some(_))))
        );
        Ok(())
    }

    const LISTS: [Option<u32>; 2] = [Some(1), Some(2)];

    fn block(order_hint: u32, mv: MotionVector) -> TemporalMotionBlock {
        let refs = TemporalRefs::new(0, [Some(StoredRef::new(order_hint, &LISTS)), None]);
        TemporalMotionBlock::new([0, 0, 2, 2], refs.stored([mv, MotionVector::ZERO]))
    }

    #[test]
    fn bands_publish_when_their_last_unit_folds_in_any_order() {
        let layout = TemporalMotionField::new(40, 8).expect("field").layout();
        let mut handle = MotionFieldHandle::pending_with_layout(layout);
        let mut storage = None;
        for order in [
            [0, 1, 2, 3, 4],
            [4, 3, 2, 1, 0],
            [1, 4, 0, 3, 2],
            [2, 0, 4, 1, 3],
        ] {
            for _ in 0..300 {
                let field = TemporalMotionField::metadata_only(layout, true, (32, 160), &[Some(0)]);
                handle.begin_units(field, 5, 2).unwrap();
                let mut folded = [false; 5];
                for (n, ordinal) in order.into_iter().enumerate() {
                    folded[ordinal] = true;
                    let complete = |b: usize| folded[b * 2..(b * 2 + 2).min(5)].iter().all(|&f| f);
                    assert_eq!(fold(&handle, ordinal).unwrap(), complete(ordinal / 2));
                    assert!(
                        (0..3).all(|b| handle.band(b).is_some() == complete(b)),
                        "{order:?} at {ordinal}"
                    );
                    assert_eq!(handle.field().is_some(), n == 4);
                }
                let cells = handle.band(0).unwrap().storage_ptr();
                assert_eq!(*storage.get_or_insert(cells), cells);
                assert!(handle.try_retire());
                handle.reset_layout(layout).expect("reset layout");
                assert!(handle.field().is_none());
            }
        }
    }

    #[test]
    fn ordered_log_commit_matches_direct_recording_and_preserves_last_write() {
        let first = block(1, MotionVector { row: 8, col: 16 });
        let second = block(2, MotionVector { row: 24, col: 32 });
        let mut direct = TemporalMotionField::new(2, 2).expect("direct field");
        direct.set_reference_metadata(true, (8, 8), &LISTS);
        direct.record_block(first);
        direct.record_block(second);

        let mut logged = TemporalMotionField::new(2, 2).expect("logged field");
        logged.set_reference_metadata(true, (8, 8), &LISTS);
        logged.record_blocks(&[first, second]);
        assert_eq!(logged, direct);

        let mut reversed = TemporalMotionField::new(2, 2).expect("reversed field");
        reversed.set_reference_metadata(true, (8, 8), &LISTS);
        reversed.record_blocks(&[second, first]);
        assert_ne!(reversed, direct);
    }

    #[test]
    fn non_inter_clear_record_resets_a_previously_stored_cell() {
        let clear = TemporalMotionBlock::clear([0, 0, 2, 2]);
        let mut cleared = TemporalMotionField::new(2, 2).expect("cleared field");
        cleared.set_reference_metadata(true, (8, 8), &LISTS);
        cleared.record_block(block(1, MotionVector { row: 8, col: 16 }));
        cleared.record_block(clear);

        let mut untouched = TemporalMotionField::new(2, 2).expect("untouched field");
        untouched.set_reference_metadata(true, (8, 8), &LISTS);
        assert_eq!(cleared, untouched);
    }

    #[test]
    fn invalid_or_repeated_unit_fails_the_publication_and_releases_waiters() {
        let layout = TemporalMotionField::new(40, 8).expect("field").layout();
        for (units, per_band, folds) in [(1, 1, &[3][..]), (1, 0, &[0][..]), (3, 2, &[2, 2][..])] {
            let handle = MotionFieldHandle::pending_with_layout(layout);
            let field = TemporalMotionField::metadata_only(layout, true, (32, 160), &[Some(1)]);
            handle
                .begin_units(field, units, per_band)
                .expect("motion units");
            let waiter = std::thread::spawn({
                let handle = handle.clone();
                move || {
                    handle.wait_field();
                    handle.field().is_none()
                }
            });
            let (last, first) = folds.split_last().unwrap();
            for &ordinal in first {
                fold(&handle, ordinal).expect("first fold");
            }
            assert!(matches!(
                fold(&handle, *last),
                Err(crate::DecodeError::HeaderState {
                    source: crate::DecodeHeaderStateError::InvalidInterTemporalMotionState
                })
            ));
            assert!(waiter.join().unwrap() && (0..3).all(|b| handle.band_settled(b)));
        }
    }

    fn fold(handle: &MotionFieldHandle, ordinal: usize) -> crate::Result<bool> {
        handle.fold_unit(ordinal, &mut [&[][..]].into_iter())
    }
}
