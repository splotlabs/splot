// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::super::MotionFieldHandle;
use super::super::find_mv_stack::{TemporalMotionBlock, TemporalMotionField};

impl MotionFieldHandle {
    inter_fns! {
        pub(super) fn begin_units(&self, field: TemporalMotionField, units: usize, units_per_row: usize) -> crate::Result<()> => {
            if field.layout() != self.layout() { return Err(crate::DecodeHeaderStateError::InvalidInterTemporalMotionState.into()); }
            let metadata = field.metadata();
            drop(field);
            self.begin_bands(&metadata)?;
            let active = if units_per_row == 0 { 0 } else { units.div_ceil(units_per_row) };
            for index in active..self.layout().band_count() { self.publish_builder_band(index); }
            if units == 0 { self.publish_whole_from_bands(); }
            Ok(())
        };
        pub(super) fn commit_ordered_unit(&self, ordinal: usize, units: usize, units_per_row: usize, records: &[TemporalMotionBlock]) -> crate::Result<()> => {
            let Some(band) = ordinal.checked_div(units_per_row).filter(|&b| ordinal < units && b < self.layout().band_count()) else {
                self.fail(); return Err(crate::DecodeHeaderStateError::InvalidInterTemporalMotionState.into());
            };
            if !records.is_empty() { self.fold_band(band, records)?; }
            let end = ordinal + 1;
            if end == units || end.is_multiple_of(units_per_row) { self.publish_builder_band(band); }
            if end == units { self.publish_whole_from_bands(); }
            Ok(())
        };
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::MotionVector;
    use super::super::super::find_mv_stack::{StoredRef, TemporalRefs};
    use super::*;

    const LISTS: [Option<u32>; 2] = [Some(1), Some(2)];

    fn block(order_hint: u32, mv: MotionVector) -> TemporalMotionBlock {
        let refs = TemporalRefs::new(0, [Some(StoredRef::new(order_hint, &LISTS)), None]);
        TemporalMotionBlock::new([0, 0, 2, 2], (2, 2), refs, [mv, MotionVector::ZERO])
    }

    #[test]
    fn ordered_units_publish_complete_bands_and_reuse_their_storage() {
        let field = TemporalMotionField::new(40, 8).expect("field");
        let layout = field.layout();
        let mut handle = MotionFieldHandle::pending_with_layout(layout);
        let mut storage = None;
        for _ in 0..1200 {
            let field = TemporalMotionField::metadata_only(layout, true, (32, 160), &[Some(0)]);
            handle.begin_units(field, 5, 2).unwrap();
            for index in 0..5 {
                handle.commit_ordered_unit(index, 5, 2, &[]).unwrap();
                assert_eq!(
                    handle.band(index / 2).is_some(),
                    index % 2 == 1 || index == 4
                );
                assert_eq!(handle.field().is_some(), index == 4);
            }
            let cells = handle.band(0).unwrap().storage_ptr();
            assert_eq!(*storage.get_or_insert(cells), cells);
            assert!(handle.try_retire());
            handle.reset_layout(layout).expect("reset layout");
            assert!(handle.field().is_none());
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
        let clear = TemporalMotionBlock::clear([0, 0, 2, 2], (2, 2));
        let mut cleared = TemporalMotionField::new(2, 2).expect("cleared field");
        cleared.set_reference_metadata(true, (8, 8), &LISTS);
        cleared.record_block(block(1, MotionVector { row: 8, col: 16 }));
        cleared.record_block(clear);

        let mut untouched = TemporalMotionField::new(2, 2).expect("untouched field");
        untouched.set_reference_metadata(true, (8, 8), &LISTS);
        assert_eq!(cleared, untouched);
    }

    #[test]
    fn invalid_unit_returns_an_error_and_fails_the_publication() {
        for (ordinal, units, stride) in [(1, 1, 1), (0, 1, 0), (1, 2, 1)] {
            let mut field = TemporalMotionField::new(2, 2).expect("motion field");
            field.set_reference_metadata(true, (8, 8), &[Some(1)]);
            let handle = MotionFieldHandle::pending_with_layout(field.layout());
            handle.begin_units(field, 1, 1).expect("motion units");
            assert!(matches!(
                handle.commit_ordered_unit(ordinal, units, stride, &[]),
                Err(crate::DecodeError::HeaderState {
                    source: crate::DecodeHeaderStateError::InvalidInterTemporalMotionState
                })
            ));
            assert!(handle.field().is_none());
            assert!(handle.band_publication(0).is_some_and(Option::is_none));
        }
    }
}
