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
        ccso_grid(270, 480, shift).unwrap(),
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

    for (matches_sb, sb_log2, cols, rows, cs, rs, expected) in [
        (false, 4, 1, 1, &[0, 16][..], &[0, 16][..], 6),
        (false, 4, 2, 1, &[0, 16, 32][..], &[0, 16][..], 4),
        (false, 5, 2, 1, &[0, 32, 64][..], &[0, 16][..], 5),
        (false, 6, 2, 1, &[0, 64, 128][..], &[0, 16][..], 6),
        (true, 4, 2, 1, &[0, 64, 128][..], &[0, 16][..], 4),
    ] {
        assert_eq!(
            ccso_mi_width_log2_for_layout(matches_sb, sb_log2, cols, rows, cs, rs),
            expected
        );
    }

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
    use super::super::grid_tests::{Block4x4Extent, collect_inter_luma_transforms};
    use super::super::{MI_SIZE, table_usize};
    use crate::bitstream::tile_payload::{LumaTxPartition, tx_size_from_dimensions};
    use splot_core::tables::conversion::MAX_TX_SIZE_RECT;

    assert_eq!(
        table_usize("Max_Tx_Size_Rect", &MAX_TX_SIZE_RECT, 23).unwrap(),
        17
    );
    let mut records = Vec::new();
    let extent = Block4x4Extent { rows: 16, cols: 4 };
    collect_inter_luma_transforms(
        (0, 0),
        extent,
        (16, 4),
        17,
        LumaTxPartition::Horz4,
        &mut records,
    )
    .unwrap();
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
    collect_inter_luma_transforms(
        (0, 0),
        extent,
        (16, 4),
        17,
        LumaTxPartition::Horz,
        &mut records,
    )
    .unwrap();
    assert_eq!(
        (records.len(), tx_size_from_dimensions(16, 32)),
        (2, Some(9))
    );
}
