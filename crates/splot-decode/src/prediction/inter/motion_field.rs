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
        pending_bands: AtomicUsize,
    }
    #[derive(Debug, Default)]
    struct MotionBandSlot { ready: CompletionCell<Option<TemporalMotionBand>>, building: Mutex<Option<TemporalMotionBand>>, pending: AtomicUsize }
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
            TemporalMotionField::shared_bands(&field, |b| bands.push(MotionBandSlot { ready: CompletionCell::completed(Some(b)), ..Default::default() }));
            Self(Arc::new(MotionFieldPublication {
                layout, metadata: CompletionCell::completed(Some(metadata)), field: CompletionCell::completed(Some(field)), bands, spare_field: Mutex::new(None),
                pending_bands: AtomicUsize::new(0),
            }))
        };

        pub(crate) fn pending_with_layout(layout: MotionFieldLayout) -> Self => Self(Arc::new(MotionFieldPublication {
            layout, metadata: CompletionCell::new(), field: CompletionCell::new(),
            bands: (0..layout.band_count()).map(|_| MotionBandSlot::default()).collect(),
            spare_field: Mutex::new(Some(Arc::new(TemporalMotionField::empty()))),
            pending_bands: AtomicUsize::new(0),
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

        /// Starts a frame's field whose `units` fold `units_per_band` to a band; bands with no unit publish at once.
        pub(crate) fn begin_units(&self, field: TemporalMotionField, units: usize, units_per_band: usize) -> crate::Result<()> => {
            let bands = self.0.layout.band_count();
            if field.layout() != self.layout() || units > bands.saturating_mul(units_per_band) { return Err(crate::DecodeHeaderStateError::InvalidInterTemporalMotionState.into()); }
            self.publish_metadata(field.metadata());
            drop(field);
            self.0.pending_bands.store(bands, Ordering::Release);
            for (index, slot) in self.0.bands.iter().take(bands).enumerate() {
                slot.building.lock().get_or_insert_with(|| TemporalMotionBand::vacant(self.0.layout)).reset(self.0.layout, index)?;
                let count = units.saturating_sub(index * units_per_band).min(units_per_band);
                slot.pending.store(count, Ordering::Release);
                if count == 0 { self.publish_band(slot); }
            }
            Ok(())
        };

        /// Folds one unit's `records` into `band`, whose last unit publishes it. The units of a band fold in any order, because they cover disjoint motion cells.
        pub(crate) fn fold_unit(&self, band: usize, records: &[TemporalMotionBlock]) -> crate::Result<()> => {
            let invalid = || { self.fail(); crate::DecodeHeaderStateError::InvalidInterTemporalMotionState };
            let slot = self.0.bands.get(band).filter(|_| band < self.0.layout.band_count()).ok_or_else(invalid)?;
            slot.building.lock().as_mut().ok_or_else(invalid)?.record_blocks(records).inspect_err(|_| self.fail())?;
            match slot.pending.fetch_sub(1, Ordering::AcqRel) { 0 => return Err(invalid().into()), 1 => self.publish_band(slot), _ => {} }
            Ok(())
        };

        fn publish_band(&self, slot: &MotionBandSlot) => {
            let Some(band) = slot.building.lock().take() else { return; };
            let _ = slot.ready.set(Some(band.into_shared()));
            if self.0.pending_bands.fetch_sub(1, Ordering::AcqRel) == 1 { self.publish_whole_from_bands(); }
        };

        /// Publishes the field over its bands. When a failure elsewhere settled it first, the storage stays for the next frame.
        fn publish_whole_from_bands(&self) => {
            if self.0.field.get().is_some() { return; }
            let Some(metadata) = self.metadata() else { self.fail(); return; };
            if (0..self.0.layout.band_count()).any(|i| self.band(i).is_none()) { self.fail(); return; }
            let Some(mut field) = self.0.spare_field.lock().take() else { self.fail(); return; };
            let valid = Arc::get_mut(&mut field).is_some_and(|s| s.reset_from_bands(self.0.layout, metadata, (0..self.0.layout.band_count()).filter_map(|i| self.band(i).cloned())));
            let unused = if valid { self.0.field.set(Some(field)).err().flatten() } else { self.fail(); Some(field) };
            if unused.is_some() { *self.0.spare_field.lock() = unused; }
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
            if p.bands.len() < layout.band_count() { p.bands.resize_with(layout.band_count(), MotionBandSlot::default); }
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
            handle.begin_units(field.clone(), layout.band_count(), 1)?;
            for index in 0..layout.band_count() {
                handle.fold_unit(index, &[])?;
            }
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
        let vacant = TemporalMotionField::metadata_only(smaller, true, (16, 16), &[]);
        handle.begin_units(vacant, 0, 1)?;
        assert_eq!(handle.field().ok_or("smaller field")?.layout(), smaller);
        assert!(handle.band_settled(smaller.band_count()));
        assert!(handle.try_retire());
        handle.reset_layout(layout)?;
        handle.begin_units(field, 1, 1)?;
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

    #[test]
    fn bands_publish_when_their_last_unit_folds_in_any_order() {
        let layout = TemporalMotionField::new(40, 8).expect("field").layout();
        let mut handle = MotionFieldHandle::pending_with_layout(layout);
        let mut storage = None;
        for bands in [[0, 0, 1, 1, 2], [2, 1, 1, 0, 0], [1, 0, 2, 0, 1]] {
            for _ in 0..400 {
                let field = TemporalMotionField::metadata_only(layout, true, (32, 160), &[Some(0)]);
                handle.begin_units(field, 5, 2).unwrap();
                let mut left = [2, 2, 1];
                for (n, band) in bands.into_iter().enumerate() {
                    left[band] -= 1;
                    handle.fold_unit(band, &[]).unwrap();
                    assert!((0..3).all(|b| handle.band(b).is_some() == (left[b] == 0)));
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
    fn units_fold_to_the_same_field_in_any_order() {
        let layout = TemporalMotionField::new(40, 8).expect("field").layout();
        let refs = TemporalRefs::new(0, [Some(StoredRef::new(1, &[Some(1), Some(2)])), None]);
        let unit = |u: usize| {
            let row = i32::try_from(8 * u + 8).unwrap();
            let mvs = [MotionVector { row, col: 16 }, MotionVector::ZERO];
            [TemporalMotionBlock::new(
                [u / 2 * 16, u % 2 * 4, 4, 4],
                refs.stored(mvs),
            )]
        };
        let fold = |order: [usize; 5], count: usize| {
            let handle = MotionFieldHandle::pending_with_layout(layout);
            let field = TemporalMotionField::metadata_only(layout, true, (32, 160), &[Some(1)]);
            handle.begin_units(field, 5, 2).unwrap();
            for u in order {
                handle.fold_unit(u / 2, &unit(u)[..count]).unwrap();
            }
            Arc::clone(handle.field().unwrap())
        };
        let ordered = fold([0, 1, 2, 3, 4], 1);
        assert_ne!(ordered, fold([0, 1, 2, 3, 4], 0));
        for order in [[4, 3, 2, 1, 0], [2, 0, 4, 1, 3]] {
            assert_eq!(fold(order, 1), ordered);
        }
    }

    #[test]
    fn invalid_or_repeated_unit_fails_the_publication() {
        let layout = TemporalMotionField::new(40, 8).expect("field").layout();
        let vacant = || TemporalMotionField::metadata_only(layout, true, (32, 160), &[Some(1)]);
        for (units, per_band) in [(1, 0), (7, 2)] {
            assert!(
                MotionFieldHandle::pending_with_layout(layout)
                    .begin_units(vacant(), units, per_band)
                    .is_err()
            );
        }
        for (units, per_band, folds) in [(1, 1, &[3][..]), (3, 2, &[1, 1][..])] {
            let handle = MotionFieldHandle::pending_with_layout(layout);
            handle
                .begin_units(vacant(), units, per_band)
                .expect("motion units");
            let (last, first) = folds.split_last().unwrap();
            for &band in first {
                handle.fold_unit(band, &[]).expect("first fold");
            }
            assert!(matches!(
                handle.fold_unit(*last, &[]),
                Err(crate::DecodeError::HeaderState {
                    source: crate::DecodeHeaderStateError::InvalidInterTemporalMotionState
                })
            ));
            assert!(handle.field().is_none() && (0..3).all(|b| handle.band_settled(b)));
        }
    }
}
