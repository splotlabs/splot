// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::MotionMode;
use super::*;
use crate::prediction::inter::read_mv::MV_PRECISION_ONE_PEL;
use splot_core::headers::sequence::DrlReorder;
use std::sync::Arc;

const BLOCK0_MV: MotionVector = MotionVector { row: 0, col: 48 };
pub(super) const N4_32: usize = 8;
pub(super) const SB_H4_64: usize = 16;
pub(super) const MI_DIM: usize = 16;
const N4_64: usize = 16;
const GRID_MI_DIM: usize = 32;

const fn mv(row: i32, col: i32) -> MotionVector {
    MotionVector { row, col }
}

impl NeighbourMvGrid {
    pub fn new(mi_rows: usize, mi_cols: usize) -> Option<Self> {
        Self::new_for_tile(0..mi_rows, 0..mi_cols).ok()
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) fn record_block_with_newmv_lists(
        &mut self,
        r: usize,
        c: usize,
        n4w: usize,
        n4h: usize,
        ref_frame0: i8,
        ref_frame1: i8,
        list0_is_newmv: bool,
        list1_is_newmv: bool,
        mv: MotionVector,
        skip: bool,
        interp_filter: u8,
        use_amvd: bool,
    ) {
        self.record_compound_block(
            r,
            c,
            n4w,
            n4h,
            ref_frame0,
            ref_frame1,
            list0_is_newmv,
            list1_is_newmv,
            mv,
            mv,
            skip,
            interp_filter,
            use_amvd,
            false,
            CWP_EQUAL,
            false,
            BlockPrecisionRecord::default(),
            [None, None],
        );
    }
}

pub(super) fn block_at(mi_row: usize, mi_col: usize) -> MvBlockContext {
    MvBlockContext {
        mi_row,
        mi_col,
        bw4: N4_32,
        bh4: N4_32,
        sb_h4: SB_H4_64,
        ref_frame0: 0,
        ref_frame1: None,
        mi_rows: MI_DIM,
        mi_cols: MI_DIM,
    }
}

pub(super) fn empty_grid() -> NeighbourMvGrid {
    NeighbourMvGrid::new(MI_DIM, MI_DIM).unwrap()
}

fn sb_block_at(mi_row: usize, mi_col: usize) -> MvBlockContext {
    MvBlockContext {
        bw4: N4_64,
        bh4: N4_64,
        mi_rows: GRID_MI_DIM,
        mi_cols: GRID_MI_DIM,
        ..block_at(mi_row, mi_col)
    }
}

fn empty_sb_grid() -> NeighbourMvGrid {
    NeighbourMvGrid::new(GRID_MI_DIM, GRID_MI_DIM).unwrap()
}

fn record_single(
    grid: &mut NeighbourMvGrid,
    (r, c, w, h): (usize, usize, usize, usize),
    ref0: i8,
    newmv: bool,
    vec: MotionVector,
    skip: bool,
) {
    grid.record_block(
        r,
        c,
        w,
        h,
        true,
        ref0,
        None,
        newmv,
        vec,
        skip,
        SWITCHABLE_FILTERS,
        false,
        BlockPrecisionRecord::default(),
    );
}

fn record_inter(
    grid: &mut NeighbourMvGrid,
    r: usize,
    c: usize,
    newmv: bool,
    vec: MotionVector,
    skip: bool,
) {
    record_single(grid, (r, c, N4_32, N4_32), 0, newmv, vec, skip);
}

fn record_inter_ref(
    grid: &mut NeighbourMvGrid,
    r: usize,
    c: usize,
    ref0: i8,
    newmv: bool,
    vec: MotionVector,
    skip: bool,
) {
    record_single(grid, (r, c, N4_32, N4_32), ref0, newmv, vec, skip);
}

fn record_compound(
    grid: &mut NeighbourMvGrid,
    (r, c, w, h): (usize, usize, usize, usize),
    (ref0, ref1): (i8, i8),
    mvs: [MotionVector; 2],
    masked: bool,
) {
    grid.record_compound_block(
        r,
        c,
        w,
        h,
        ref0,
        ref1,
        false,
        false,
        mvs[0],
        mvs[1],
        false,
        SWITCHABLE_FILTERS,
        false,
        masked,
        CWP_EQUAL,
        false,
        BlockPrecisionRecord::default(),
        [None, None],
    );
}

fn record_sb(
    grid: &mut NeighbourMvGrid,
    r: usize,
    c: usize,
    newmv: bool,
    vec: MotionVector,
    skip: bool,
) {
    record_single(grid, (r, c, N4_64, N4_64), 0, newmv, vec, skip);
}

pub(super) fn record_two_wide_column(grid: &mut NeighbourMvGrid, c: usize, vec: MotionVector) {
    record_single(grid, (8, c, 2, 8), 0, true, vec, true);
}

fn grid_with_block0() -> NeighbourMvGrid {
    let mut grid = empty_grid();
    record_inter(&mut grid, 0, 0, true, BLOCK0_MV, true);
    grid
}

fn stack_for(grid: &NeighbourMvGrid, block: &MvBlockContext) -> MvStack {
    find_mv_stack(
        grid,
        block,
        MotionVector::ZERO,
        None,
        &WarpParamBank::new(),
        false,
        DrlReorder::Disabled,
        false,
    )
}

fn stack_with_temp(
    grid: &NeighbourMvGrid,
    block: &MvBlockContext,
    reorder: DrlReorder,
    temporal: Option<&TemporalMvContext>,
    order_hint: Option<OrderHintMvContext<'_>>,
) -> MvStack {
    find_mv_stack_with_temporal(
        grid,
        block,
        MotionVector::ZERO,
        IDENTITY_WARP_PARAMS,
        None,
        &WarpParamBank::new(),
        false,
        reorder,
        temporal,
        order_hint,
        false,
    )
}

fn compound_stack(
    grid: &NeighbourMvGrid,
    block: &MvBlockContext,
    global_mvs: [MotionVector; 2],
    temporal: Option<&TemporalMvContext>,
) -> CompoundMvStack {
    find_compound_mv_stack_with_temporal(
        grid,
        block,
        global_mvs,
        None,
        DrlReorder::Disabled,
        temporal,
    )
}

fn tip_pair(
    past_ref: i8,
    future_ref: i8,
    past_offset: i32,
    future_offset: i32,
    ref_offset: i32,
) -> temporal::TipReferencePair {
    temporal::TipReferencePair {
        past_ref,
        future_ref,
        past_offset,
        future_offset,
        ref_offset,
    }
}

#[test]
fn skip_mode_reference_pair_inherits_compound_neighbour_or_keeps_default() {
    let block = block_at(0, N4_32);
    assert_eq!(
        block_neighbour_ctx(&empty_grid(), &block).skip_mode_ref_pair((0, 1), None),
        (0, 1)
    );
    let mut single = empty_grid();
    record_inter_ref(&mut single, 0, 0, 2, false, MotionVector::ZERO, false);
    assert_eq!(
        block_neighbour_ctx(&single, &block).skip_mode_ref_pair((0, 1), None),
        (0, 1)
    );
    let mut compound = empty_grid();
    record_compound(
        &mut compound,
        (0, 0, N4_32, N4_32),
        (2, 3),
        [MotionVector::ZERO; 2],
        false,
    );
    assert_eq!(
        block_neighbour_ctx(&compound, &block).skip_mode_ref_pair((0, 1), None),
        (2, 3)
    );
}

#[test]
fn skip_mode_reference_pair_skips_intrabc_neighbour_before_compound() {
    let mut grid = empty_grid();
    grid.record_flags(
        15,
        0,
        N4_32,
        N4_32,
        NeighbourFlagSyntax {
            is_inter: true,
            ..NON_INTER_FLAG_SYNTAX
        },
    );
    record_compound(
        &mut grid,
        (0, N4_32, N4_32, N4_32),
        (2, 3),
        [MotionVector::ZERO; 2],
        false,
    );
    assert_eq!(
        block_neighbour_ctx(&grid, &block_at(N4_32, N4_32)).skip_mode_ref_pair((0, 1), None),
        (2, 3)
    );
}

#[test]
fn skip_mode_reference_pair_projects_tip_neighbour_to_sorted_tip_pair() {
    let mut grid = empty_grid();
    record_inter_ref(
        &mut grid,
        0,
        0,
        TIP_REF_FRAME,
        false,
        MotionVector::ZERO,
        false,
    );
    assert_eq!(
        block_neighbour_ctx(&grid, &block_at(0, N4_32)).skip_mode_ref_pair((0, 1), Some((2, 0))),
        (0, 2)
    );
}

#[test]
fn recorded_skip_mode_contributes_to_the_next_block_context() {
    let mut grid = empty_grid();
    grid.record_compound_block(
        0,
        0,
        N4_32,
        N4_32,
        0,
        1,
        false,
        false,
        MotionVector::ZERO,
        MotionVector::ZERO,
        true,
        SWITCHABLE_FILTERS,
        false,
        false,
        CWP_EQUAL,
        true,
        BlockPrecisionRecord::default(),
        [None, None],
    );
    let ctx = block_neighbour_ctx(&grid, &block_at(0, N4_32));
    assert_eq!((ctx.skip_mode_ctx(), ctx.skip_ctx()), (2, 2));
}

#[test]
fn tip_neighbour_matches_its_underlying_compound_reference_pair() {
    let mut grid = empty_grid();
    grid.record_tip_block(
        0,
        0,
        N4_32,
        N4_32,
        true,
        MotionVector::ZERO,
        false,
        SWITCHABLE_FILTERS,
        false,
        false,
        BlockPrecisionRecord::default(),
    );
    let block = MvBlockContext {
        ref_frame1: Some(1),
        ..block_at(0, N4_32)
    };
    assert_eq!(find_mode_ctx(&grid, &block).new_mv_context, 0);
    assert_eq!(
        find_mode_ctx_with_tip(&grid, &block, Some((0, 2))).new_mv_context,
        0
    );
    assert_eq!(
        find_mode_ctx_with_tip(&grid, &block, Some((0, 1))).new_mv_context,
        3
    );
    assert_eq!(block_neighbour_ctx(&grid, &block).tip_mode_ctx(), 2);
}

#[test]
fn compound_mv_stack_projects_tip_neighbour_to_its_reference_pair() {
    let mut grid = empty_grid();
    let base_mv = mv(3, 4);
    record_inter_ref(&mut grid, 0, 0, TIP_REF_FRAME, false, base_mv, false);
    let temporal = TemporalMvContext::with_tip_sample(
        MI_DIM,
        MI_DIM,
        tip_pair(0, 1, -1, 1, 1),
        3,
        3,
        mv(16, 32),
    )
    .unwrap();
    let expected = temporal.tip_candidate(3, 3, base_mv).unwrap();
    let block = MvBlockContext {
        ref_frame1: Some(1),
        ..block_at(0, N4_32)
    };
    let cand = compound_stack(&grid, &block, [MotionVector::ZERO; 2], Some(&temporal)).candidate(0);
    assert_eq!((cand.mvs, cand.cwp_weight), (expected, CWP_EQUAL));

    let mut g2 = empty_grid();
    g2.record_tip_block(
        0,
        0,
        N4_32,
        N4_32,
        false,
        base_mv,
        false,
        SWITCHABLE_FILTERS,
        false,
        true,
        BlockPrecisionRecord::default(),
    );
    let t2 = TemporalMvContext::with_tip_sample(
        MI_DIM,
        MI_DIM,
        tip_pair(0, 1, -1, 1, 1),
        2,
        2,
        mv(16, 32),
    )
    .unwrap();
    let cand2 = compound_stack(&g2, &block, [MotionVector::ZERO; 2], Some(&t2)).candidate(0);
    assert_eq!(
        (cand2.mvs, cand2.cwp_weight),
        (t2.tip_candidate(2, 2, base_mv).unwrap(), CWP_EQUAL)
    );
}

#[test]
fn single_mv_stack_derives_tip_neighbour_for_another_reference() {
    let mut grid = empty_grid();
    let base_mv = mv(3, 4);
    record_inter_ref(&mut grid, 0, 0, TIP_REF_FRAME, false, base_mv, false);
    let mut temporal = TemporalMvContext::with_tip_sample(
        MI_DIM,
        MI_DIM,
        tip_pair(1, 0, -1, 1, 1),
        3,
        3,
        mv(16, 32),
    )
    .unwrap();
    let tip_mvs = temporal.tip_candidate(3, 3, base_mv).unwrap();
    temporal.set_order_hint_context(6, vec![Some(8), Some(4), None, Some(2)]);
    let block = MvBlockContext {
        ref_frame0: 3,
        ..block_at(0, N4_32)
    };
    let stack = stack_with_temp(
        &grid,
        &block,
        DrlReorder::Disabled,
        Some(&temporal),
        Some(temporal.order_hint_mv_context()),
    );
    assert_eq!(
        stack.candidate(0),
        mv(tip_mvs[0].row * 2, tip_mvs[0].col * 2)
    );
    assert_eq!(stack.candidate_offsets(0), (0, 0));

    let mut t2 = TemporalMvContext::with_tip_sample(
        MI_DIM,
        MI_DIM,
        tip_pair(0, 1, -1, 1, 1),
        3,
        3,
        mv(16, 32),
    )
    .unwrap();
    let expected = t2.tip_candidate(3, 3, base_mv).unwrap();
    let b0 = block_at(0, N4_32);
    let (y8, x8) = (b0.mi_row >> 1, b0.mi_col >> 1);
    let other_traj = mv(7, -9);
    t2.set_trajectory_sample(0, y8, x8, expected[0]).unwrap();
    t2.set_trajectory_sample(1, y8, x8, other_traj).unwrap();
    let expected_derived = mv(
        expected[1].row + expected[0].row - other_traj.row,
        expected[1].col + expected[0].col - other_traj.col,
    );
    for (target_ref, exp_mv) in expected.into_iter().enumerate() {
        let b = MvBlockContext {
            ref_frame0: target_ref as i8,
            ..b0
        };
        let cand = stack_with_temp(
            &grid,
            &b,
            DrlReorder::Disabled,
            Some(&t2),
            Some(t2.order_hint_mv_context()),
        );
        assert_eq!(cand.candidate(0), exp_mv);
        assert_eq!(cand.candidate_offsets(0), (N4_32 as i32 - 1, -1));
        if target_ref == 0 {
            assert_eq!(cand.candidate(2), expected_derived);
        }
    }
}

#[test]
fn tip_mv_stack_keeps_a_later_distinct_compound_candidate() {
    let mut grid = NeighbourMvGrid::new(64, 64).unwrap();
    let repeated = [mv(-224, 48), mv(-384, 128)];
    for col in [32, 48] {
        record_compound(&mut grid, (16, col, 16, 16), (0, 1), repeated, false);
    }
    record_compound(
        &mut grid,
        (16, 16, 16, 16),
        (0, 1),
        [mv(-192, 48), mv(-384, 0)],
        false,
    );
    let temporal = TemporalMvContext::with_tip_sample(
        64,
        64,
        tip_pair(0, 1, 8, -9, 17),
        0,
        0,
        MotionVector::ZERO,
    )
    .unwrap();
    let block = MvBlockContext {
        mi_row: 32,
        mi_col: 32,
        bw4: 16,
        bh4: 16,
        sb_h4: 32,
        ref_frame0: TIP_REF_FRAME,
        ref_frame1: None,
        mi_rows: 64,
        mi_cols: 64,
    };
    let stack = stack_with_temp(
        &grid,
        &block,
        DrlReorder::Disabled,
        Some(&temporal),
        Some(temporal.order_hint_mv_context()),
    );
    assert_eq!(
        (stack.candidate(0), stack.candidate(1)),
        (mv(-299, 86), mv(-282, 25))
    );

    let mut g2 = empty_grid();
    record_compound(
        &mut g2,
        (0, 0, N4_32, N4_32),
        (0, 1),
        [mv(0, -5), mv(0, 3)],
        false,
    );
    let t2 = TemporalMvContext::with_tip_sample(
        MI_DIM,
        MI_DIM,
        tip_pair(0, 1, 1, -1, 2),
        0,
        0,
        MotionVector::ZERO,
    )
    .unwrap();
    let b2 = MvBlockContext {
        ref_frame0: TIP_REF_FRAME,
        ..block_at(0, N4_32)
    };
    let s2 = stack_with_temp(
        &g2,
        &b2,
        DrlReorder::Disabled,
        Some(&t2),
        Some(t2.order_hint_mv_context()),
    );
    assert_eq!(
        (s2.candidate(0), s2.candidate_offsets(0)),
        (mv(0, -1), (0, 0))
    );
}

#[test]
fn compound_mv_stack_keeps_paired_vectors_cwp_and_precision_state() {
    let mut grid = empty_grid();
    let mvs = [mv(8, 16), mv(-8, 24)];
    grid.record_compound_block(
        0,
        0,
        N4_32,
        N4_32,
        0,
        1,
        false,
        false,
        mvs[0],
        mvs[1],
        true,
        SWITCHABLE_FILTERS,
        false,
        false,
        12,
        true,
        BlockPrecisionRecord::most_probable(MV_PRECISION_ONE_PEL),
        [None, None],
    );
    let block = MvBlockContext {
        ref_frame1: Some(1),
        ..block_at(0, N4_32)
    };
    let cand = compound_stack(&grid, &block, [MotionVector::ZERO; 2], None).candidate(0);
    assert_eq!((cand.mvs, cand.cwp_weight), (mvs, 12));
    assert_eq!(
        block_neighbour_ctx(&grid, &block).most_probable_precision_ctx(),
        2
    );
}

#[test]
fn compound_mv_stack_pairs_single_ref_spatial_neighbours_in_probe_order() {
    let mut grid = empty_grid();
    let mvs = [mv(16, -263), mv(-24, 316), mv(-24, 300)];
    for (r, c, rf, v) in [(15, 7, 0, mvs[0]), (7, 15, 1, mvs[1]), (7, 7, 1, mvs[2])] {
        record_single(&mut grid, (r, c, 1, 1), rf, false, v, false);
    }
    let block = MvBlockContext {
        ref_frame1: Some(1),
        ..block_at(8, 8)
    };
    let stack = compound_stack(&grid, &block, [MotionVector::ZERO; 2], None);
    assert_eq!(
        (stack.candidate(0).mvs, stack.candidate(0).cwp_weight),
        ([mvs[0], mvs[1]], CWP_EQUAL)
    );
    assert_eq!(
        (stack.candidate(1).mvs, stack.candidate(1).cwp_weight),
        ([mvs[0], mvs[2]], CWP_EQUAL)
    );
}

#[test]
fn single_mv_storage_keeps_the_first_six_candidates() {
    let mut entries = FixedStack::new();
    let mut prune_count = 0;
    for col in 0..MAX_REF_MV_STACK_SIZE as i32 {
        assert_eq!(
            insert_mv_stack_entry(&mut entries, &mut prune_count, mv(0, col), 1, (-1, col)),
            StackInsert::Inserted
        );
    }
    assert_eq!(
        insert_mv_stack_entry(&mut entries, &mut prune_count, mv(0, 6), 1, (-1, 6)),
        StackInsert::Skipped
    );
    assert_eq!(entries.len(), MAX_REF_MV_STACK_SIZE);
    for (i, e) in entries.iter().enumerate() {
        assert_eq!((e.mv.col, e.offsets), (i as i32, (-1, i as i32)));
    }
    prune_count = 0;
    assert_eq!(
        insert_mv_stack_entry(&mut entries, &mut prune_count, mv(0, 1), 1, (-1, 9)),
        StackInsert::Updated
    );
    assert_eq!(
        (entries.len(), entries[1].weight),
        (MAX_REF_MV_STACK_SIZE, 2)
    );
}

#[test]
fn compound_mv_storage_keeps_the_first_six_candidates() {
    let mut entries = FixedStack::new();
    let mut prune_count = 0;
    for col in 0..MAX_REF_MV_STACK_SIZE as i32 {
        let cand = CompoundMvCandidate {
            mvs: [mv(0, col), mv(1, col)],
            cwp_weight: col as i16,
        };
        assert_eq!(
            insert_compound_mv_stack_entry(&mut entries, &mut prune_count, cand, 1),
            StackInsert::Inserted
        );
    }
    let overflow = CompoundMvCandidate {
        mvs: [mv(0, 6), mv(1, 6)],
        cwp_weight: 6,
    };
    assert_eq!(
        insert_compound_mv_stack_entry(&mut entries, &mut prune_count, overflow, 1),
        StackInsert::Skipped
    );
    assert_eq!(entries.len(), MAX_REF_MV_STACK_SIZE);
    for (i, e) in entries.iter().enumerate() {
        assert_eq!(
            (
                e.candidate.mvs[0].col,
                e.candidate.mvs[1].col,
                e.candidate.cwp_weight
            ),
            (i as i32, i as i32, i as i16)
        );
    }
}

#[test]
fn warp_sample_storage_keeps_the_first_eight_samples() {
    let mut grid = NeighbourMvGrid::new(3, 10).unwrap();
    for col in 0..10 {
        record_single(
            &mut grid,
            (0, col, 1, 1),
            0,
            false,
            mv(col as i32, -(col as i32)),
            false,
        );
    }
    let block = MvBlockContext {
        mi_row: 1,
        mi_col: 0,
        bw4: 9,
        bh4: 1,
        sb_h4: SB_H4_64,
        ref_frame0: 0,
        ref_frame1: None,
        mi_rows: 3,
        mi_cols: 10,
    };
    let samples = find_warp_samples(&grid, &block, 0);
    assert_eq!(samples.len(), LEAST_SQUARES_SAMPLES_MAX);
    for (col, sample) in samples.iter().enumerate() {
        let sx = (col as i32 * 4 + 1) * 8;
        assert_eq!(*sample, [8, sx, 8 + col as i32, sx - col as i32]);
    }
}

#[test]
fn block1_predicts_block0_mv_via_left_neighbour() {
    let grid = grid_with_block0();
    let block1 = block_at(0, N4_32);
    assert_eq!(find_mode_ctx(&grid, &block1).new_mv_context, 3);
    let nctx = block_neighbour_ctx(&grid, &block1);
    assert_eq!(
        (nctx.is_inter_ctx(), nctx.skip_ctx(), nctx.skip_mode_ctx()),
        (0, 2, 0)
    );
    let stack = stack_for(&grid, &block1);
    assert_eq!(stack.candidate(0), BLOCK0_MV);
}

#[test]
fn block2_predicts_block0_mv_via_above_neighbour() {
    let grid = grid_with_block0();
    let block2 = block_at(N4_32, 0);
    assert_eq!(find_mode_ctx(&grid, &block2).new_mv_context, 3);
    assert_eq!(stack_for(&grid, &block2).candidate(0), BLOCK0_MV);
}

#[test]
fn distinct_left_and_above_mvs_order_left_before_above() {
    let mut grid = empty_grid();
    record_inter(&mut grid, 0, 0, true, mv(0, 64), true);
    record_inter(&mut grid, 0, N4_32, true, mv(0, -32), true);
    record_inter(&mut grid, N4_32, 0, true, mv(0, 32), true);
    let stack = stack_for(&grid, &block_at(N4_32, N4_32));
    assert_eq!(stack.stack.len(), 4);
    assert_eq!(
        [
            stack.candidate(0),
            stack.candidate(1),
            stack.candidate(2),
            stack.candidate(3)
        ],
        [mv(0, 32), mv(0, -32), mv(0, 64), MotionVector::ZERO]
    );
}

#[test]
fn second_sb_row_block_predicts_above_sb_mv_across_sb_row_boundary() {
    let mut grid = empty_sb_grid();
    record_sb(&mut grid, 0, 0, true, BLOCK0_MV, true);
    let sb2 = sb_block_at(N4_64, 0);
    assert_eq!(find_mode_ctx(&grid, &sb2).new_mv_context, 3);
    assert_eq!(block_neighbour_ctx(&grid, &sb2).skip_ctx(), 2);
    assert_eq!(stack_for(&grid, &sb2).candidate(0), BLOCK0_MV);
}

#[test]
fn undecoded_later_sb_column_yields_no_candidate() {
    let stack = stack_for(&empty_sb_grid(), &sb_block_at(0, N4_64));
    assert_eq!(
        (stack.stack.len(), stack.candidate(0)),
        (1, MotionVector::ZERO)
    );
}

#[test]
fn single_ref_ctx_no_neighbour_is_one() {
    let nctx = block_neighbour_ctx(&empty_grid(), &block_at(0, 0));
    assert_eq!(ref_count_ctx(nctx.ref_counts(), 2, 0), 1);
}

#[test]
fn same_side_spatial_projection_survives_disabled_temporal_scan() {
    let mut grid = empty_grid();
    record_inter_ref(&mut grid, 0, 0, 1, false, mv(8, 12), false);
    let context = TemporalMvContext::from_references(
        (MI_DIM, MI_DIM),
        10,
        TemporalProjectionConfig {
            frame_size: (MI_DIM * 4, MI_DIM * 4),
            step: 1,
            unit_size8: 8,
            enable_tip: false,
            enable_trajectory: false,
            reduced: false,
            bru_ref: None,
        },
        &[0, 1],
        &[true, true],
        &[8, 6],
        &[None, None],
    )
    .unwrap();
    let stack = stack_with_temp(
        &grid,
        &block_at(0, N4_32),
        DrlReorder::Disabled,
        None,
        Some(context.order_hint_mv_context()),
    );
    assert_eq!(stack.candidate(0), mv(4, 6));
}

#[test]
fn extend_warp_uses_retained_compound_list1_mv() {
    let mut grid = empty_grid();
    let mv1 = mv(-24, 40);
    grid.record_compound_block(
        8,
        0,
        N4_32,
        N4_32,
        0,
        1,
        false,
        true,
        mv(8, 16),
        mv1,
        false,
        SWITCHABLE_FILTERS,
        false,
        false,
        CWP_EQUAL,
        false,
        BlockPrecisionRecord::default(),
        [None, None],
    );
    let block = MvBlockContext {
        ref_frame0: 1,
        ..block_at(8, 8)
    };
    let params =
        extend_warp_neighbour_params(&grid, &block, 0, -1, splot_recon::IDENTITY_WARP_PARAMS)
            .unwrap();
    assert_eq!(params[0], mv1.col << (WARPEDMODEL_PREC_BITS - 3));
    assert_eq!(params[1], mv1.row << (WARPEDMODEL_PREC_BITS - 3));
    assert_eq!(params[2..], splot_recon::IDENTITY_WARP_PARAMS[2..]);
}

#[test]
fn local_warp_samples_include_retained_compound_list1_mv() {
    let mut grid = empty_grid();
    let mv1 = mv(-24, 40);
    grid.record_compound_block(
        0,
        8,
        N4_32,
        N4_32,
        0,
        1,
        false,
        true,
        mv(8, 16),
        mv1,
        false,
        SWITCHABLE_FILTERS,
        false,
        false,
        CWP_EQUAL,
        false,
        BlockPrecisionRecord::default(),
        [None, None],
    );
    assert_eq!(
        &find_warp_samples(&grid, &block_at(8, 8), 1)[..],
        &[[120, 376, 120 + mv1.row, 376 + mv1.col]]
    );
}

#[test]
fn tile_coords_contexts_and_neighbour_rules() {
    let mut tile = NeighbourMvGrid::new_for_tile(4..8, 8..12).unwrap();
    record_single(&mut tile, (5, 9, 2, 2), 0, false, mv(4, 8), false);
    assert_eq!(tile.get(5, 9).map(|c| c.motion.mv), Some(mv(4, 8)));
    assert_eq!(tile.get(6, 10).map(|c| c.motion.base_r), Some(5));
    assert_eq!((tile.get(3, 9), tile.get(5, 7)), (None, None));

    let empty = empty_grid();
    let b0 = block_at(0, 0);
    let m0 = find_mode_ctx(&empty, &b0);
    assert_eq!((m0.new_mv_context, m0.warp_mv_count), (0, 0));
    let n0 = block_neighbour_ctx(&empty, &b0);
    assert_eq!(
        (n0.is_inter_ctx(), n0.skip_mode_ctx(), n0.skip_ctx()),
        (0, 0, 0)
    );
    assert_eq!(
        (
            stack_for(&empty, &b0).stack.len(),
            stack_for(&empty, &b0).candidate(0)
        ),
        (1, MotionVector::ZERO)
    );
    assert_eq!(n0.interp_filter_ctx(0, false), SWITCHABLE_FILTERS as usize);
    assert_eq!(
        n0.interp_filter_ctx(0, true),
        usize::from(SWITCHABLE_FILTERS) + INTER_FILTER_COMP_OFFSET
    );
    assert_eq!(
        (
            n0.compound_group_idx_ctx(false, Some(0)),
            n0.compound_group_idx_ctx(true, Some(0))
        ),
        (0, 6)
    );

    let mut g_bwd = empty_grid();
    record_inter_ref(&mut g_bwd, 0, 0, 0, false, MotionVector::ZERO, false);
    let mut bwd_ctx = block_neighbour_ctx(&g_bwd, &block_at(0, N4_32));
    bwd_ctx.cell_count = 1;
    assert_eq!(
        (
            bwd_ctx.comp_mode_ctx(&[false]),
            bwd_ctx.comp_mode_ctx(&[true]),
            bwd_ctx.comp_mode_ctx(&[])
        ),
        (0, 1, 0)
    );

    let mut g_if = empty_grid();
    g_if.record_block(
        N4_32,
        0,
        N4_32,
        N4_32,
        true,
        0,
        None,
        false,
        MotionVector::ZERO,
        false,
        0,
        false,
        BlockPrecisionRecord::default(),
    );
    g_if.record_block(
        0,
        N4_32,
        N4_32,
        N4_32,
        true,
        0,
        None,
        false,
        MotionVector::ZERO,
        false,
        1,
        false,
        BlockPrecisionRecord::default(),
    );
    assert_eq!(
        block_neighbour_ctx(&g_if, &block_at(N4_32, N4_32)).interp_filter_ctx(0, false),
        3
    );

    let mut g_if1 = empty_grid();
    g_if1.record_block(
        N4_32,
        0,
        N4_32,
        N4_32,
        true,
        0,
        None,
        false,
        MotionVector::ZERO,
        false,
        1,
        false,
        BlockPrecisionRecord::default(),
    );
    g_if1.record_block(
        0,
        N4_32,
        N4_32,
        N4_32,
        true,
        1,
        None,
        false,
        MotionVector::ZERO,
        false,
        0,
        false,
        BlockPrecisionRecord::default(),
    );
    assert_eq!(
        block_neighbour_ctx(&g_if1, &block_at(N4_32, N4_32)).interp_filter_ctx(0, false),
        1
    );

    let mut g_sb = empty_sb_grid();
    g_sb.record_block(
        0,
        0,
        N4_64,
        N4_64,
        true,
        0,
        None,
        false,
        BLOCK0_MV,
        false,
        0,
        false,
        BlockPrecisionRecord::default(),
    );
    assert_eq!(
        block_neighbour_ctx(&g_sb, &sb_block_at(N4_64, 0)).interp_filter_ctx(0, false),
        SWITCHABLE_FILTERS as usize
    );

    let mut g_amvd = empty_grid();
    for (r, c, rf) in [(N4_32, 0, 0), (0, N4_32, 1)] {
        g_amvd.record_block(
            r,
            c,
            N4_32,
            N4_32,
            true,
            rf,
            None,
            true,
            MotionVector::ZERO,
            false,
            SWITCHABLE_FILTERS,
            true,
            BlockPrecisionRecord::default(),
        );
    }
    let amvd = block_neighbour_ctx(&g_amvd, &block_at(N4_32, N4_32));
    assert_eq!(
        (amvd.amvd_ctx(0), amvd.amvd_ctx(1), amvd.amvd_ctx(2)),
        (1, 1, 0)
    );

    let mut g_warp = empty_grid();
    g_warp.record_warp_block(
        0,
        0,
        N4_32,
        N4_32,
        0,
        false,
        BLOCK0_MV,
        true,
        SWITCHABLE_FILTERS,
        false,
        MotionMode::DeltaWarp,
        splot_recon::IDENTITY_WARP_PARAMS,
        BlockPrecisionRecord::default(),
    );
    assert_eq!(find_mode_ctx(&g_warp, &block_at(0, N4_32)).warp_mv_count, 2);

    let mut g_b3 = grid_with_block0();
    record_inter(&mut g_b3, 0, N4_32, false, BLOCK0_MV, true);
    record_inter(&mut g_b3, N4_32, 0, false, BLOCK0_MV, true);
    let b3 = block_at(N4_32, N4_32);
    assert_eq!(
        (
            find_mode_ctx(&g_b3, &b3).new_mv_context,
            block_neighbour_ctx(&g_b3, &b3).skip_ctx(),
            stack_for(&g_b3, &b3).candidate(0)
        ),
        (2, 2, BLOCK0_MV)
    );

    let mut g_intra = empty_grid();
    g_intra.record_block(
        0,
        0,
        N4_32,
        N4_32,
        false,
        -1,
        None,
        false,
        MotionVector::ZERO,
        false,
        SWITCHABLE_FILTERS,
        false,
        BlockPrecisionRecord::default(),
    );
    let b1 = block_at(0, N4_32);
    assert_eq!(
        (
            find_mode_ctx(&g_intra, &b1).new_mv_context,
            block_neighbour_ctx(&g_intra, &b1).is_inter_ctx(),
            stack_for(&g_intra, &b1).stack.len()
        ),
        (0, 3, 1)
    );

    let mut g_mis = empty_grid();
    record_inter_ref(&mut g_mis, 0, 0, 1, true, BLOCK0_MV, true);
    assert_eq!(
        (
            find_mode_ctx(&g_mis, &b1).new_mv_context,
            stack_for(&g_mis, &b1).stack.len()
        ),
        (0, 1)
    );

    for (l0, l1, expected) in [(true, false, 1), (false, true, 3)] {
        let mut g = empty_grid();
        g.record_block_with_newmv_lists(
            0,
            0,
            N4_32,
            N4_32,
            1,
            0,
            l0,
            l1,
            BLOCK0_MV,
            true,
            SWITCHABLE_FILTERS,
            false,
        );
        assert_eq!(find_mode_ctx(&g, &b1).new_mv_context, expected);
    }

    let mut g_dup = empty_grid();
    record_inter(&mut g_dup, 0, 0, false, BLOCK0_MV, true);
    record_inter(&mut g_dup, N4_32, 0, false, BLOCK0_MV, true);
    let s_dup = stack_for(&g_dup, &b3);
    assert_eq!(
        (s_dup.stack.len(), s_dup.candidate(0), s_dup.candidate(1)),
        (2, BLOCK0_MV, MotionVector::ZERO)
    );

    let mut g_sr = empty_grid();
    record_compound(
        &mut g_sr,
        (0, 0, N4_32, N4_32),
        (0, 0),
        [mv(8, 16), mv(-8, 24)],
        false,
    );
    let s_sr = stack_for(&g_sr, &b1);
    assert_eq!(
        (s_sr.candidate(0), s_sr.candidate(1)),
        (mv(8, 16), mv(-8, 24))
    );

    let mut g_br = empty_sb_grid();
    record_sb(&mut g_br, 0, 0, true, BLOCK0_MV, true);
    record_sb(&mut g_br, 0, N4_64, false, BLOCK0_MV, true);
    record_sb(&mut g_br, N4_64, 0, false, BLOCK0_MV, true);
    assert_eq!(
        stack_for(&g_br, &sb_block_at(N4_64, N4_64)).candidate(0),
        BLOCK0_MV
    );

    assert_eq!(
        ref_count_ctx(
            block_neighbour_ctx(&grid_with_block0(), &b1).ref_counts(),
            2,
            0
        ),
        2
    );
    let mut g_r2 = empty_grid();
    record_inter_ref(&mut g_r2, 0, 0, 2, true, MotionVector::ZERO, true);
    let rc2 = block_neighbour_ctx(&g_r2, &b1).ref_counts();
    assert_eq!((ref_count_ctx(rc2, 3, 0), ref_count_ctx(rc2, 3, 1)), (0, 0));
    for counts in [0u32, 0x1, 0x10, 0x2000, 0x0110_0011, 0x0400_0000, 0x13] {
        for refs in 1..=7 {
            for ref_idx in 0..refs {
                let nibble = |i: usize| (counts >> (4 * i)) & 0xf;
                let next: u32 = (ref_idx + 1..refs).map(nibble).sum();
                let exp = match nibble(ref_idx).cmp(&next) {
                    std::cmp::Ordering::Less => 0,
                    std::cmp::Ordering::Equal => 1,
                    std::cmp::Ordering::Greater => 2,
                };
                assert_eq!(ref_count_ctx(counts, refs, ref_idx), exp);
            }
        }
    }

    let mut g_cg = empty_grid();
    record_compound(
        &mut g_cg,
        (0, 0, N4_32, N4_32),
        (0, 1),
        [MotionVector::ZERO; 2],
        true,
    );
    assert_eq!(
        block_neighbour_ctx(&g_cg, &b1).compound_group_idx_ctx(false, None),
        3
    );
    let mut g_ff = empty_grid();
    record_inter_ref(&mut g_ff, 0, 0, 2, false, MotionVector::ZERO, false);
    assert_eq!(
        block_neighbour_ctx(&g_ff, &b1).compound_group_idx_ctx(false, Some(2)),
        5
    );
    let mut g_both = empty_grid();
    record_compound(
        &mut g_both,
        (N4_32, 0, N4_32, N4_32),
        (0, 1),
        [MotionVector::ZERO; 2],
        true,
    );
    record_inter_ref(&mut g_both, 0, N4_32, 2, false, MotionVector::ZERO, false);
    let cb = block_neighbour_ctx(&g_both, &b3);
    assert_eq!(
        (
            cb.compound_group_idx_ctx(false, Some(2)),
            cb.compound_group_idx_ctx(true, Some(2))
        ),
        (4, 10)
    );
}

#[test]
fn temporal_scans_extra_search_warp_and_reorder() {
    let t_small = TemporalMvContext::with_tip_sample(
        MI_DIM,
        MI_DIM,
        tip_pair(0, 1, -1, 1, 1),
        0,
        0,
        MotionVector::ZERO,
    )
    .unwrap();
    let b_small = MvBlockContext {
        bw4: 1,
        bh4: 1,
        ref_frame1: Some(1),
        ..block_at(0, 0)
    };
    let gmvs = [mv(8, 16), mv(-8, -16)];
    assert_eq!(
        compound_stack(&empty_grid(), &b_small, gmvs, Some(&t_small))
            .candidate(0)
            .mvs,
        gmvs
    );

    let mut t_end = TemporalMvContext::with_tip_sample(
        MI_DIM,
        MI_DIM,
        tip_pair(0, 1, -1, 1, 1),
        5,
        5,
        mv(16, 32),
    )
    .unwrap();
    t_end.set_order_hint_context(6, vec![Some(8), Some(4), None, Some(2)]);
    let g_end = NeighbourMvGrid::new_for_tile(0..8, 0..8).unwrap();
    let b_end = block_at(4, 4);
    let rej0 = t_end.motion_field_mv(0, 5, 5).unwrap();
    let s_end = stack_with_temp(
        &g_end,
        &b_end,
        DrlReorder::Disabled,
        Some(&t_end),
        Some(t_end.order_hint_mv_context()),
    );
    assert!((0..s_end.stack.len()).all(|i| s_end.candidate(i) != rej0));
    let b_end_c = MvBlockContext {
        ref_frame1: Some(1),
        ..b_end
    };
    let rej_c = [rej0, t_end.motion_field_mv(1, 5, 5).unwrap()];
    let c_end = compound_stack(&g_end, &b_end_c, [MotionVector::ZERO; 2], Some(&t_end));
    assert!((0..MAX_REF_MV_STACK_SIZE).all(|i| c_end.candidate(i).mvs != rej_c));

    let zero = CompoundMvCandidate {
        mvs: [MotionVector::ZERO; 2],
        cwp_weight: CWP_EQUAL,
    };
    let temp = CompoundMvCandidate {
        mvs: [mv(-8, 0), mv(-9, 1)],
        cwp_weight: CWP_EQUAL,
    };
    let mut entries = FixedStack::from_entries([
        CompoundMvStackEntry {
            candidate: zero,
            weight: 6,
        },
        CompoundMvStackEntry {
            candidate: temp,
            weight: 1,
        },
    ]);
    let mut prune = 0;
    let b_lg = MvBlockContext {
        bw4: 16,
        bh4: 16,
        ref_frame1: Some(1),
        ..block_at(0, 0)
    };
    compound_extra_search(&b_lg, [MotionVector::ZERO; 2], &mut entries, &mut prune);
    assert_eq!(entries.len(), 4);
    assert_eq!(entries[2].candidate.mvs, [MotionVector::ZERO, mv(0, 1)]);
    assert_eq!(entries[3].candidate.mvs, [mv(-8, 0), mv(-9, 0)]);

    let mut g_seed = NeighbourMvGrid::new_for_tile(0..32, 16..32).unwrap();
    record_single(&mut g_seed, (15, 16, 2, 1), 0, false, mv(4, -12), false);
    let mut visited = Vec::new();
    seed_walk_from_row_above(&g_seed, 16, 16, 16, |cell| visited.push(cell.motion.mv));
    assert_eq!(visited, [mv(4, -12)]);

    let mut g_col = empty_grid();
    record_two_wide_column(&mut g_col, 6, mv(0, 16));
    assert_eq!(stack_for(&g_col, &block_at(8, 8)).stack.len(), 2);
    record_two_wide_column(&mut g_col, 4, mv(0, 48));
    let s_col = stack_for(&g_col, &block_at(8, 8));
    assert_eq!(
        (s_col.stack.len(), s_col.candidate(0), s_col.candidate(1)),
        (3, mv(0, 16), mv(0, 48))
    );

    let mut wbank = WarpParamBank::new();
    let trans = [3 << 16, -2 << 16, 1 << 16, 0, 0, 1 << 16];
    wbank.update(0, trans);
    let bw = block_at(4, 8);
    let sw = find_mv_stack(
        &empty_grid(),
        &bw,
        MotionVector::ZERO,
        None,
        &wbank,
        true,
        DrlReorder::Disabled,
        false,
    );
    assert_eq!(sw.warp_candidate(0), trans);
    assert_eq!(
        warp_predicted_mv(
            sw.warp_candidate(0),
            &bw,
            super::super::read_mv::MV_PRECISION_EIGHTH_PEL
        ),
        mv(-16, 24)
    );
    assert_eq!(
        warp_predicted_mv(
            sw.warp_candidate(1),
            &bw,
            super::super::read_mv::MV_PRECISION_EIGHTH_PEL
        ),
        MotionVector::ZERO
    );
    let mut sbank = WarpParamBank::new();
    sbank.update(0, [0, 0, (1 << 16) + 1024, 0, 0, 1 << 16]);
    let ss = find_mv_stack(
        &empty_grid(),
        &bw,
        MotionVector::ZERO,
        None,
        &sbank,
        true,
        DrlReorder::Disabled,
        false,
    );
    assert_eq!(
        warp_predicted_mv(
            ss.warp_candidate(0),
            &bw,
            super::super::read_mv::MV_PRECISION_EIGHTH_PEL
        ),
        mv(0, 6)
    );
    assert_eq!(
        warp_predicted_mv(
            ss.warp_candidate(0),
            &bw,
            super::super::read_mv::MV_PRECISION_HALF_PEL
        ),
        mv(0, 6)
    );

    let mut g_cw = empty_grid();
    let m0 = [320, -640, 65_536 + 256, -128, 192, 65_536 - 320];
    let m1 = [-960, 480, 65_536 - 512, 96, -64, 65_536 + 448];
    g_cw.record_compound_block(
        0,
        0,
        2,
        2,
        0,
        1,
        true,
        true,
        mv(4, -8),
        mv(-12, 16),
        false,
        SWITCHABLE_FILTERS,
        false,
        false,
        CWP_EQUAL,
        false,
        BlockPrecisionRecord::default(),
        [Some(m0), Some(m1)],
    );
    let cell = g_cw.get(1, 1).unwrap();
    assert!(cell.flags.is_local_warp());
    assert_eq!(
        (
            cell.motion.warp_params(),
            cell.motion.sub_mv,
            cell.motion.sub_mv1
        ),
        (
            Some(m0),
            warp_sub_mv_at(m0, 0, 0, 1, 1),
            warp_sub_mv_at(m1, 0, 0, 1, 1)
        )
    );
    let mut cwbank = WarpParamBank::new();
    cwbank.reset_for_leaf(&g_cw, 2, 0, 2);
    let (mut l0, mut l1) = (WarpParamStack::new(), WarpParamStack::new());
    cwbank.fill(0, &mut l0);
    cwbank.fill(1, &mut l1);
    assert_eq!((l0.num_found, l0.slots[0], l1.num_found), (1, m0, 0));

    let mut g_ro = empty_grid();
    let (first_mv, heavy_mv) = (mv(0, 8), mv(0, 40));
    for (r, c, v) in [
        (11, 7, first_mv),
        (7, 11, mv(0, 16)),
        (8, 7, mv(0, 24)),
        (7, 8, heavy_mv),
        (12, 7, heavy_mv),
        (7, 12, heavy_mv),
    ] {
        record_single(&mut g_ro, (r, c, 1, 1), 0, true, v, true);
    }
    let b_ro = MvBlockContext {
        bw4: 4,
        bh4: 4,
        ..block_at(8, 8)
    };
    let sorted = find_mv_stack(
        &g_ro,
        &b_ro,
        MotionVector::ZERO,
        None,
        &WarpParamBank::new(),
        false,
        DrlReorder::Constraint,
        false,
    );
    assert_eq!(
        (sorted.stack.len(), sorted.candidate(0), sorted.candidate(3)),
        (5, heavy_mv, first_mv)
    );
    let unsorted = find_mv_stack(
        &g_ro,
        &b_ro,
        MotionVector::ZERO,
        None,
        &WarpParamBank::new(),
        false,
        DrlReorder::Constraint,
        true,
    );
    assert_eq!(
        (unsorted.candidate(0), unsorted.candidate(3)),
        (first_mv, heavy_mv)
    );

    let mut g_tp = empty_grid();
    record_single(&mut g_tp, (5, 3, 1, 1), 0, true, first_mv, true);
    record_single(&mut g_tp, (3, 5, 1, 1), 0, true, heavy_mv, true);
    let b_tp = MvBlockContext {
        bw4: 2,
        bh4: 2,
        ..block_at(4, 4)
    };
    let frame_size = (MI_DIM * 4, MI_DIM * 4);
    let mut src = TemporalMotionField::new(MI_DIM, MI_DIM).unwrap();
    src.set_reference_metadata(true, frame_size, &[Some(0)]);
    src.record_block(TemporalMotionBlock::new(
        4,
        4,
        2,
        2,
        MI_DIM,
        MI_DIM,
        2,
        [Some(0), None],
        [heavy_mv, MotionVector::ZERO],
        [None, None],
    ));
    let mut other = TemporalMotionField::new(MI_DIM, MI_DIM).unwrap();
    other.set_reference_metadata(true, frame_size, &[]);
    let t_dup = TemporalMvContext::from_references(
        (MI_DIM, MI_DIM),
        2,
        TemporalProjectionConfig {
            frame_size,
            step: 1,
            unit_size8: 8,
            enable_tip: false,
            enable_trajectory: false,
            reduced: false,
            bru_ref: None,
        },
        &[0, 1],
        &[true, true],
        &[1, 3],
        &[Some(Arc::new(src)), Some(Arc::new(other))],
    )
    .unwrap();
    let s_tp = stack_with_temp(
        &g_tp,
        &b_tp,
        DrlReorder::Always,
        Some(&t_dup),
        Some(t_dup.order_hint_mv_context()),
    );
    assert_eq!((s_tp.candidate(0), s_tp.candidate(1)), (heavy_mv, first_mv));
}

#[test]
fn requested_mv_stack_prefix_matches_the_full_stack() {
    let mut bank = RefMvBank::new();
    let mk = |n: i32| mv(n * 3, -n);
    for n in 1..=4 {
        bank.update(0, None, mk(n), None, CWP_EQUAL, false);
        bank.update(0, Some(1), mk(n), Some(mk(-n)), 10, false);
    }
    let warp_bank = WarpParamBank::new();
    for row in [8, 16] {
        let block = MvBlockContext {
            bw4: 16,
            bh4: 16,
            mi_cols: 48,
            mi_rows: 48,
            ..block_at(row, 8)
        };
        let pair = MvBlockContext {
            ref_frame1: Some(1),
            ..block
        };
        for values in [[0; 7], [1, 2, 2, 3, 0, 0, 4], [1, 2, 2, 1, 3, 4, 2]] {
            let mut grid = NeighbourMvGrid::new(48, 48).unwrap();
            for (probe, n) in mv_stack_spatial_probes(&block).into_iter().zip(values) {
                if let Some(probe) = probe
                    && n != 0
                {
                    let (r, c, _) = probe.adjusted_target(&block);
                    grid.record_block_with_newmv_lists(
                        r as usize,
                        c as usize,
                        1,
                        1,
                        0,
                        1,
                        false,
                        false,
                        mk(n),
                        false,
                        SWITCHABLE_FILTERS,
                        false,
                    );
                }
            }
            for reorder in [
                DrlReorder::Disabled,
                DrlReorder::Constraint,
                DrlReorder::Always,
            ] {
                for limit in [1, 3, MAX_REF_MV_STACK_SIZE] {
                    let b = Some((&bank, limit));
                    let single = |need| {
                        find_mv_stack_upto(
                            &grid,
                            &block,
                            mk(5),
                            IDENTITY_WARP_PARAMS,
                            b,
                            &warp_bank,
                            false,
                            reorder,
                            None,
                            None,
                            false,
                            need,
                        )
                    };
                    let compound = |need| {
                        find_compound_mv_stack_upto(
                            &grid,
                            &pair,
                            [mk(5), mk(-5)],
                            b,
                            reorder,
                            None,
                            need,
                        )
                    };
                    let (full, full_pair) = (single(ALL_CANDIDATES), compound(ALL_CANDIDATES));
                    for need in 0..MAX_REF_MV_STACK_SIZE {
                        assert_eq!(
                            &single(need).stack[..],
                            &full.stack[..full.stack.len().min(need + 1)]
                        );
                        assert_eq!(
                            &compound(need).stack[..],
                            &full_pair.stack[..full_pair.stack.len().min(need + 1)]
                        );
                    }
                }
            }
        }
    }
}
