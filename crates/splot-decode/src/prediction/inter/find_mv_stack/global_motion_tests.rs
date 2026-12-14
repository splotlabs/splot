// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;

const N4_32: usize = 8;
const MI_DIM: usize = 16;
const MODEL: [i32; 6] = [-73_728, 90_112, 65_152, 3_584, -3_584, 65_152];

macro_rules! helpers { ($($item:item)*) => { $($item)* }; }
macro_rules! test_fns { ($(fn $n:ident() $b:block)*) => { $(#[test] fn $n() $b)* }; }

helpers! {
    fn mv(row: i32, col: i32) -> MotionVector { MotionVector { row, col } }

    fn block_at(mi_row: usize, mi_col: usize) -> MvBlockContext {
        MvBlockContext { mi_row, mi_col, bw4: N4_32, bh4: N4_32, sb_h4: MI_DIM, ref_frame0: 0, ref_frame1: None, mi_rows: MI_DIM, mi_cols: MI_DIM }
    }

    fn grid() -> NeighbourMvGrid { NeighbourMvGrid::new_for_tile(0..MI_DIM, 0..MI_DIM).unwrap() }

    fn rec_warp(g: &mut NeighbourMvGrid, (r, c): (usize, usize), rf: i8, v: MotionVector, model: [i32; 6]) {
        g.record_warp_block(r, c, N4_32, N4_32, rf, false, v, false, SWITCHABLE_FILTERS, false, MotionMode::Simple, model, BlockPrecisionRecord::default());
    }

    fn rec_pair(g: &mut NeighbourMvGrid, mvs: [MotionVector; 2], global_mv: [bool; 2]) {
        g.record_flags(8, 0, N4_32, N4_32, NeighbourFlagSyntax { is_inter: true, ref_frame0: 0, ref_frame1: Some(1), motion_mode: MotionMode::Simple, ..NON_INTER_FLAG_SYNTAX });
        g.record_motion(8, 0, N4_32, N4_32, NeighbourMotionValues { mv: mvs, cwp_weight: CWP_EQUAL, stored_warp: None, global_mv, splat_warp: [None, None] });
    }

    fn find_single(g: &NeighbourMvGrid, b: &MvBlockContext, gmv: MotionVector) -> MvStack {
        find_mv_stack(g, b, gmv, None, &WarpParamBank::new(), false, DrlReorder::Disabled, false)
    }

    fn find_comp(g: &NeighbourMvGrid, b: &MvBlockContext, gmvs: [MotionVector; 2]) -> CompoundMvStack {
        find_compound_mv_stack_with_temporal(g, b, gmvs, None, DrlReorder::Disabled, None)
    }

    fn compound_stack_beside_global_globalmv(global_lists: [bool; 2]) -> (CompoundMvCandidate, [MotionVector; 2], [MotionVector; 2]) {
        let (mut g, nbr_mvs, gmvs) = (grid(), [mv(8, 16), mv(-24, 40)], [mv(12, -10), mv(2, -8)]);
        rec_pair(&mut g, nbr_mvs, global_lists);
        let block = MvBlockContext { ref_frame1: Some(1), ..block_at(8, 8) };
        (find_comp(&g, &block, gmvs).candidate(0), nbr_mvs, gmvs)
    }
}

test_fns! {
    fn globalmv_neighbour_uses_current_global_mv_and_retains_list0_model() {
        let (mut g, nbr, gmv) = (grid(), mv(6, 8), mv(-4, 6));
        rec_warp(&mut g, (8, 0), 0, nbr, MODEL);
        let block = block_at(8, 8);
        let stack = find_single(&g, &block, gmv);
        assert_eq!((stack.candidate(0), stack.candidate_offsets(0)), (gmv, (N4_32 as i32 - 1, -1)));
        assert_ne!(stack.candidate(0), nbr);
        assert_eq!(extend_warp_neighbour_params(&g, &block, N4_32 as i32 - 1, -1, MODEL), Some(MODEL));
    }

    fn global_globalmv_neighbour_uses_current_global_mv_and_retains_list1_model() {
        let (mut g, nbr1, gmv) = (grid(), mv(-24, 40), mv(12, -10));
        let model1 = [32_768, -49_152, 65_280, -1_024, 768, 65_408];
        rec_pair(&mut g, [mv(8, 16), nbr1], [false, true]);
        let block = MvBlockContext { ref_frame0: 1, ..block_at(8, 8) };
        let stack = find_single(&g, &block, gmv);
        assert_eq!((stack.candidate(0), stack.candidate_offsets(0)), (gmv, (N4_32 as i32 - 1, -1)));
        assert_ne!(stack.candidate(0), nbr1);
        assert_eq!(extend_warp_neighbour_params(&g, &block, N4_32 as i32 - 1, -1, model1), Some(model1));
    }

    fn compound_global_globalmv_neighbour_uses_current_global_mvs() {
        let (cand, _, gmvs) = compound_stack_beside_global_globalmv([true, true]);
        assert_eq!(cand.mvs, gmvs);
    }

    fn compound_global_globalmv_neighbour_substitutes_only_non_identity_lists() {
        let (cand, nbr_mvs, gmvs) = compound_stack_beside_global_globalmv([true, false]);
        assert_eq!(cand.mvs, [gmvs[0], nbr_mvs[1]]);
    }

    fn compound_derived_single_mv_substitutes_current_global_mv() {
        let mut g = grid();
        rec_warp(&mut g, (0, 8), 0, mv(6, 8), MODEL);
        rec_warp(&mut g, (8, 0), 1, mv(-16, 24), MODEL);
        let block = MvBlockContext { ref_frame1: Some(1), ..block_at(8, 8) };
        let gmvs = [mv(12, -10), mv(2, -8)];
        assert_eq!(find_comp(&g, &block, gmvs).candidate(0).mvs, gmvs);
    }

    fn nonmatching_globalmv_neighbour_derives_from_its_stored_sub_mv() {
        let mut g = grid();
        rec_warp(&mut g, (0, 0), 1, mv(8, 12), MODEL);
        let block = block_at(0, N4_32);
        let ctx = TemporalMvContext::from_references(
            (MI_DIM, MI_DIM), 10,
            TemporalProjectionConfig { frame_size: (MI_DIM * 4, MI_DIM * 4), step: 1, unit_size8: 8, enable_tip: false, enable_trajectory: false, reduced: false, bru_ref: None },
            &[0, 1], &[true, true], &[8, 6], &[None, None],
        ).unwrap();
        let stack = find_mv_stack_with_temporal(&g, &block, mv(-40, 80), IDENTITY_WARP_PARAMS, None, &WarpParamBank::new(), false, DrlReorder::Disabled, None, Some(ctx.order_hint_mv_context()), false);
        assert_eq!(stack.candidate(0), mv(4, 6));
        assert_ne!(stack.candidate(0), mv(-20, 40));
    }

    fn stack_index_past_the_candidates_reads_zero() {
        let (g, gmv) = (grid(), mv(-4, 6));
        let single = find_single(&g, &block_at(8, 8), gmv);
        assert_eq!(single.candidate(0), gmv);
        for idx in 1..=MAX_REF_MV_STACK_SIZE {
            assert_eq!((single.candidate(idx), single.candidate_offsets(idx)), (MotionVector::ZERO, (0, 0)), "single idx {idx}");
        }
        let block = MvBlockContext { ref_frame1: Some(1), ..block_at(8, 8) };
        let gmvs = [gmv, mv(2, -8)];
        let compound = find_comp(&g, &block, gmvs);
        assert_eq!(compound.candidate(0).mvs, gmvs);
        for idx in 1..=MAX_REF_MV_STACK_SIZE {
            assert_eq!(compound.candidate(idx), CompoundMvCandidate { mvs: [MotionVector::ZERO; 2], cwp_weight: CWP_EQUAL }, "compound idx {idx}");
        }
    }
}
