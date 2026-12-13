// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::super::find_mv_stack::{TemporalMotionBlock, TemporalMotionField};
use super::super::{MotionFieldHandle, MotionVector, ReferenceMetadata};

#[inline]
pub(super) fn temporal_ref_order_hint(
    reference: &ReferenceMetadata,
    ref_frame_idx: &[u32],
    ref_frame: i8,
) -> Option<u32> {
    usize::try_from(ref_frame)
        .ok()
        .and_then(|list_ref| ref_frame_idx.get(list_ref))
        .and_then(|&slot| reference.header_state.slot_facts_or_default(slot as usize))
        .map(|f| f.order_hint)
}

#[expect(clippy::too_many_arguments)]
pub fn temporal_motion_block(
    reference: &ReferenceMetadata,
    ref_frame_idx: &[u32],
    mi_row: usize,
    mi_col: usize,
    n4w: usize,
    n4h: usize,
    mi_rows: usize,
    mi_cols: usize,
    current_order_hint: u32,
    ref_frame0: i8,
    ref_frame1: Option<i8>,
    mv0: MotionVector,
    mv1: MotionVector,
    warp_params: [Option<[i32; 6]>; 2],
) -> TemporalMotionBlock {
    TemporalMotionBlock::new(
        mi_row,
        mi_col,
        n4w,
        n4h,
        mi_rows,
        mi_cols,
        current_order_hint,
        [
            temporal_ref_order_hint(reference, ref_frame_idx, ref_frame0),
            ref_frame1.and_then(|ref_frame1| {
                temporal_ref_order_hint(reference, ref_frame_idx, ref_frame1)
            }),
        ],
        [mv0, mv1],
        warp_params,
    )
}

pub(super) enum MotionTarget<'a> {
    Buffered(&'a mut Vec<TemporalMotionBlock>),
    Direct(&'a mut TemporalMotionField),
}

impl MotionTarget<'_> {
    pub(super) fn push(&mut self, block: TemporalMotionBlock) {
        match self {
            Self::Buffered(records) => records.push(block),
            Self::Direct(field) => field.record_block(block),
        }
    }
}

impl MotionFieldHandle {
    pub(super) fn begin_units(
        &self,
        field: TemporalMotionField,
        units: usize,
        units_per_row: usize,
    ) -> crate::Result<()> {
        if field.layout() != self.layout() {
            return Err(crate::DecodeHeaderStateError::InvalidInterTemporalMotionState.into());
        }
        let metadata = field.metadata();
        drop(field);
        self.begin_bands(&metadata)?;
        let active = if units_per_row == 0 {
            0
        } else {
            units.div_ceil(units_per_row)
        };
        for index in active..self.layout().band_count() {
            self.publish_builder_band(index);
        }
        if units == 0 {
            self.publish_whole_from_bands();
        }
        Ok(())
    }

    pub(super) fn commit_ordered_unit(
        &self,
        ordinal: usize,
        units: usize,
        units_per_row: usize,
        records: &[TemporalMotionBlock],
    ) -> crate::Result<()> {
        let Some(band) = ordinal
            .checked_div(units_per_row)
            .filter(|&band| ordinal < units && band < self.layout().band_count())
        else {
            self.fail();
            return Err(crate::DecodeHeaderStateError::InvalidInterTemporalMotionState.into());
        };
        if !records.is_empty() {
            self.fold_band(band, records)?;
        }
        let end = ordinal + 1;
        if end == units || end.is_multiple_of(units_per_row) {
            self.publish_builder_band(band);
        }
        if end == units {
            self.publish_whole_from_bands();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {

    use super::*;

    fn block(order_hint: u32, mv: MotionVector) -> TemporalMotionBlock {
        TemporalMotionBlock::new(
            0,
            0,
            2,
            2,
            2,
            2,
            0,
            [Some(order_hint), None],
            [mv, MotionVector::ZERO],
            [None, None],
        )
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
        direct.set_reference_metadata(true, (8, 8), &[Some(1), Some(2)]);
        direct.record_block(first);
        direct.record_block(second);

        let mut logged = TemporalMotionField::new(2, 2).expect("logged field");
        logged.set_reference_metadata(true, (8, 8), &[Some(1), Some(2)]);
        logged.record_blocks(&[first, second]);
        assert_eq!(logged, direct);

        let mut reversed = TemporalMotionField::new(2, 2).expect("reversed field");
        reversed.set_reference_metadata(true, (8, 8), &[Some(1), Some(2)]);
        reversed.record_blocks(&[second, first]);
        assert_ne!(reversed, direct);
    }

    #[test]
    fn non_inter_clear_record_resets_a_previously_stored_cell() {
        let clear = TemporalMotionBlock::new(
            0,
            0,
            2,
            2,
            2,
            2,
            0,
            [None, None],
            [MotionVector::ZERO; 2],
            [None, None],
        );
        let mut cleared = TemporalMotionField::new(2, 2).expect("cleared field");
        cleared.set_reference_metadata(true, (8, 8), &[Some(1), Some(2)]);
        cleared.record_block(block(1, MotionVector { row: 8, col: 16 }));
        cleared.record_block(clear);

        let mut untouched = TemporalMotionField::new(2, 2).expect("untouched field");
        untouched.set_reference_metadata(true, (8, 8), &[Some(1), Some(2)]);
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
