// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;

#[test]
fn ccso_state_alignment_context_bounds_and_tile_merge() {
    let shift = 8 - MI_SIZE_LOG2;
    let mut state = CcsoState::active(
        shift,
        [true, false, false],
        [false; CCSO_PLANES],
        (
            270usize.div_ceil(1 << shift),
            480usize.div_ceil(1 << shift),
            40,
        ),
        std::array::from_fn(|_| Vec::new()),
    )
    .unwrap();
    assert_eq!(
        (state.shift, state.window.rows, state.window.cols),
        (6, 5, 8)
    );
    let mask = (1usize << state.shift) - 1;
    assert_eq!(mask, 63);
    assert!((32 & mask) != 0 && (64 & mask) == 0);

    assert_eq!(state.block_value(0, 0, 0), 0);
    state.set_block_value(0, 0, 0, 1).unwrap();
    assert_eq!(2 * usize::from(state.block_value(0, 0, 0)), 2);
    assert!(state.set_block_value(0, state.window.rows, 0, 1).is_err());
    assert!(state.set_block_value(0, 0, state.window.cols, 1).is_err());
    assert_eq!(
        (
            state.block_value(0, 0, state.window.cols),
            state.block_value(0, 99, 99),
            state.block_value(0, usize::MAX, 0)
        ),
        (0, 0, 0)
    );

    let inactive = CcsoState::inactive();
    assert!(!inactive.active && inactive.window.rows == 0);

    let mut frame = CcsoState::active(
        4,
        [true, false, false],
        [false; CCSO_PLANES],
        (1, 2, 2),
        std::array::from_fn(|_| Vec::new()),
    )
    .unwrap();
    let mut left = frame.try_for_tile(0..16, 0..16, None).unwrap();
    let mut right = frame.try_for_tile(0..16, 16..32, None).unwrap();
    left.blocks[0] = vec![1];
    right.blocks[0] = vec![1];
    frame.merge_tile(&left, 0..16, 0..16).unwrap();
    frame.merge_tile(&right, 0..16, 16..32).unwrap();
    assert_eq!(frame.blocks[0], [1, 1]);
}

#[test]
fn first_sb_block_16x64_horz4_partition_matches_avm_tx_16x16() {
    use super::super::{MI_SIZE, inter_luma_transforms, table_usize};
    use crate::bitstream::tile_payload::{LumaTxPartition, tx_size_from_dimensions};
    use splot_core::tables::conversion::MAX_TX_SIZE_RECT;

    assert_eq!(
        table_usize("Max_Tx_Size_Rect", &MAX_TX_SIZE_RECT, 23).unwrap(),
        17
    );
    let records: Vec<_> = inter_luma_transforms((0, 0), (16, 4), 17, LumaTxPartition::Horz4)
        .unwrap()
        .collect();
    assert_eq!(records.len(), 4);
    for r in &records {
        assert_eq!(
            (
                r.rows,
                r.cols,
                tx_size_from_dimensions(r.cols * MI_SIZE, r.rows * MI_SIZE)
            ),
            (4, 4, Some(2))
        );
    }
    let horz: Vec<_> = inter_luma_transforms((0, 0), (16, 4), 17, LumaTxPartition::Horz)
        .unwrap()
        .collect();
    assert_eq!((horz.len(), tx_size_from_dimensions(16, 32)), (2, Some(9)));
}
