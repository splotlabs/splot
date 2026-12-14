// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;

macro_rules! t_items { ($($i:item)*) => { $($i)* }; }

t_items! {
fn cdef_state(rows: usize, cols: usize, sb_size4: usize) -> CdefState {
    CdefState { window: UnitWindow::frame(rows, cols), values: vec![CDEF_UNIT_UNSET; rows * cols], sb_size4 }
}

#[test]
fn cdef_index0_context_uses_zero_strength_neighbours_in_same_superblock() {
    let mut state = cdef_state(4, 4, 32);
    assert_eq!(state.cdef_index0_ctx_at(0, 0, 0, 0).unwrap(), 0);
    let left = state.window.index(0, 0).unwrap();
    state.values[left] = 0;
    assert_eq!(state.cdef_index0_ctx_at(0, 16, 0, 0).unwrap(), 2);
    let (above, left) = (state.window.index(0, 1).unwrap(), state.window.index(1, 0).unwrap());
    (state.values[above], state.values[left]) = (0, 0);
    assert_eq!(state.cdef_index0_ctx_at(16, 16, 0, 0).unwrap(), 3);
    state.values[left] = 2;
    assert_eq!(state.cdef_index0_ctx_at(16, 16, 0, 0).unwrap(), 1);

    let mut state = cdef_state(4, 4, 32);
    let above = state.window.index(1, 1).unwrap();
    state.values[above] = 0;
    assert_eq!(state.cdef_index0_ctx_at(32, 16, 0, 0).unwrap(), 0);

    let (mut sequence, _) = crate::test_support::minimal_intra_sequence_and_core();
    let partition = sequence.partition.as_mut().unwrap();
    (partition.use_256x256_superblock, partition.use_128x128_superblock) = (true, false);
    for (frame_is_intra, expected) in [(true, 0), (false, 1)] {
        let mut s = CdefState::new_reusing(64, 64, &sequence, frame_is_intra, Vec::new()).unwrap();
        let above = s.window.index(1, 2).unwrap();
        s.values[above] = 0;
        assert_eq!(s.cdef_index0_ctx_at(32, 32, 0, 0).unwrap(), expected);
    }

    let mut s = cdef_state(4, 4, 32);
    let (l0, a0, l1) = (s.window.index(0, 0).unwrap(), s.window.index(0, 1).unwrap(), s.window.index(1, 0).unwrap());
    (s.values[l0], s.values[a0]) = (0, 0);
    assert_eq!(s.cdef_index0_ctx_at(0, 16, 0, 16).unwrap(), 0);
    s.values[l1] = 0;
    assert_eq!(s.cdef_index0_ctx_at(16, 16, 16, 0).unwrap(), 2);
}

#[test]
fn cdef_fill_units_uses_cdef_aligned_origin_and_block_extent() {
    let mut state = cdef_state(4, 4, 32);
    state.fill_units(8, 8, 32, 32, 5).unwrap();
    assert_eq!((state.value(0, 0).unwrap(), state.value(0, 1).unwrap(), state.value(1, 0).unwrap(), state.value(1, 1).unwrap(), state.value(2, 0).unwrap(), state.value(0, 2).unwrap()), (Some(5), Some(5), Some(5), Some(5), None, None));
}

#[test]
fn cdef_tile_merge_copies_only_the_owned_region() {
    let mut frame = cdef_state(1, 2, 16);
    let (mut left, mut right) = (frame.try_for_tile(0..16, 0..16, None).unwrap(), frame.try_for_tile(0..16, 16..32, None).unwrap());
    (left.values, right.values) = (vec![1], vec![2]);
    frame.merge_tile(&left, 0..16, 0..16).unwrap();
    frame.merge_tile(&right, 0..16, 16..32).unwrap();
    assert_eq!(frame.values, [1, 2]);
}
}
