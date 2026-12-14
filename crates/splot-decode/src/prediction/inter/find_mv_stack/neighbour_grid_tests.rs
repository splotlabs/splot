// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::super::MvBlockContext;
use super::{
    CWP_EQUAL, INTRABC_REF_FRAME, MotionMode, MotionVector, NON_INTER_FLAG_SYNTAX,
    NeighbourFlagSyntax, NeighbourGridMode, NeighbourMotionValues, NeighbourMvGrid,
    ZERO_NEIGHBOUR_MOTION_VALUES, warp_sub_mv_at,
};
use crate::prediction::TileGridConstructionError;

type WarpModel = [i32; 6];

fn grid_for(
    rows: std::ops::Range<usize>,
    cols: std::ops::Range<usize>,
    sb_h4: usize,
    mode: NeighbourGridMode,
) -> NeighbourMvGrid {
    let mut grid = NeighbourMvGrid::default();
    grid.reset_for_tile(rows, cols, sb_h4, mode).unwrap();
    grid
}

fn inter_flags(
    ref0: i8,
    ref1: Option<i8>,
    motion_mode: MotionMode,
    skip: bool,
) -> NeighbourFlagSyntax {
    NeighbourFlagSyntax {
        is_inter: true,
        ref_frame0: ref0,
        ref_frame1: ref1,
        skip,
        motion_mode,
        ..NON_INTER_FLAG_SYNTAX
    }
}

fn leaf_grid(motion_mode: MotionMode) -> NeighbourMvGrid {
    let mut grid = NeighbourMvGrid::new(16, 16).unwrap();
    grid.record_flags(0, 0, 4, 4, inter_flags(0, None, motion_mode, false));
    grid
}

fn record_warp_leaf(
    grid: &mut NeighbourMvGrid,
    (r, c, w, h): (usize, usize, usize, usize),
    refs: (i8, Option<i8>),
    mv: [MotionVector; 2],
    cwp_weight: i16,
    (stored_warp, splat_warp): (Option<WarpModel>, [Option<WarpModel>; 2]),
) {
    let mode = if stored_warp.is_some() {
        MotionMode::LocalWarp
    } else {
        MotionMode::Simple
    };
    grid.record_flags(r, c, w, h, inter_flags(refs.0, refs.1, mode, false));
    grid.record_motion(
        r,
        c,
        w,
        h,
        NeighbourMotionValues {
            mv,
            cwp_weight,
            stored_warp,
            global_mv: [false, false],
            splat_warp,
        },
    );
}

#[test]
fn constructor_leaf_motion_and_window_rules() {
    let reversed = std::ops::Range { start: 5, end: 4 };
    let grid = NeighbourMvGrid::new_for_tile(4..8, 8..12).unwrap();
    assert_eq!(
        (grid.origin_row, grid.origin_col, grid.mi_rows, grid.mi_cols),
        (4, 8, 4, 4)
    );
    assert!(matches!(
        NeighbourMvGrid::new_for_tile(4..4, 8..12),
        Err(TileGridConstructionError::EmptyDimensions)
    ));
    assert!(matches!(
        NeighbourMvGrid::new_for_tile(reversed, 8..12),
        Err(TileGridConstructionError::ReversedDimensions)
    ));
    assert!(matches!(
        NeighbourMvGrid::new_for_tile(0..usize::MAX, 0..2),
        Err(TileGridConstructionError::AreaOverflow)
    ));
    assert!(matches!(
        NeighbourMvGrid::new_for_tile(0..usize::MAX, 0..1),
        Err(TileGridConstructionError::Allocation)
    ));

    let mv0 = MotionVector { row: -20, col: 36 };
    let model = [131_072, 65_536, 69_632, 4_096, -4_096, 69_632];

    let mut g_glob = leaf_grid(MotionMode::Simple);
    g_glob.record_motion(
        0,
        0,
        4,
        4,
        NeighbourMotionValues {
            mv: [mv0, MotionVector::ZERO],
            cwp_weight: CWP_EQUAL,
            stored_warp: None,
            global_mv: [true, false],
            splat_warp: [None, None],
        },
    );
    for (r, c) in [(0, 0), (0, 3), (3, 0), (3, 3)] {
        let cell = g_glob.get(r, c).unwrap();
        assert_eq!(
            (
                cell.motion.warp_params(),
                cell.motion.is_global_mv(0),
                cell.motion.sub_mv
            ),
            (None, true, mv0)
        );
    }

    let mut g_warp = leaf_grid(MotionMode::LocalWarp);
    g_warp.record_motion(
        0,
        0,
        4,
        4,
        NeighbourMotionValues {
            mv: [mv0, MotionVector::ZERO],
            cwp_weight: CWP_EQUAL,
            stored_warp: Some(model),
            global_mv: [false, false],
            splat_warp: [Some(model), None],
        },
    );
    assert_eq!(
        g_warp.get(3, 3).unwrap().motion.sub_mv,
        warp_sub_mv_at(model, 0, 0, 3, 3)
    );
    assert_ne!(
        g_warp.get(0, 0).unwrap().motion.sub_mv,
        g_warp.get(3, 3).unwrap().motion.sub_mv
    );

    let mv_pair = [mv0, MotionVector { row: 12, col: -8 }];
    let values = NeighbourMotionValues {
        mv: mv_pair,
        cwp_weight: CWP_EQUAL,
        stored_warp: None,
        global_mv: [false, true],
        splat_warp: [None, Some(model)],
    };
    let mut g_list = leaf_grid(MotionMode::Simple);
    g_list.record_motion(0, 0, 2, 2, values);
    assert!(g_list.flags_at(1, 1).is_some() && g_list.get(1, 1).is_none());
    g_list.record_motion(0, 0, 4, 4, values);
    let cell = g_list.get(3, 3).unwrap();
    assert_eq!(
        (
            cell.motion.warp_params(),
            cell.motion.is_global_mv(0),
            cell.motion.is_global_mv(1),
            cell.motion.sub_mv,
            cell.motion.sub_mv1,
        ),
        (
            None,
            false,
            true,
            mv_pair[0],
            warp_sub_mv_at(model, 0, 0, 3, 3)
        )
    );

    let inter0 = inter_flags(0, None, MotionMode::Simple, false);
    let mut win = grid_for(0..12, 0..2, 4, NeighbourGridMode::Motion);
    win.record_flags(0, 0, 2, 4, inter0);
    win.record_flags(4, 0, 2, 4, inter0);
    assert!(win.flags_at(0, 0).is_some() && win.flags_at(7, 1).is_some());
    win.record_flags(8, 0, 2, 2, inter0);
    assert!(win.flags_at(7, 1).is_some() && win.flags_at(9, 1).is_some());
    assert!(win.flags_at(10, 0).is_none() && !win.window_violated());
    assert!(win.flags_at(3, 0).is_none() && win.window_violated());

    let inter1 = inter_flags(1, None, MotionMode::Simple, false);
    let mut sent = grid_for(8..40, 4..9, 8, NeighbourGridMode::Motion);
    for sb_row in [8, 16, 24, 32] {
        sent.enter_sb_row(sb_row);
        sent.record_flags(sb_row, 4, 4, 8, inter1);
        for r in -2..44 {
            if r < sb_row as i32 - 4 && r >= 8 {
                continue;
            }
            for c in -2..12 {
                let in_leaf = r >= sb_row as i32 && r < (sb_row + 8) as i32 && (4..8).contains(&c);
                let in_prev = sb_row > 8
                    && r >= (sb_row - 4) as i32
                    && r < sb_row as i32
                    && (4..8).contains(&c);
                assert_eq!(
                    sent.flags_at(r, c).is_some(),
                    in_leaf || in_prev,
                    "({r}, {c}) in row {sb_row}"
                );
            }
        }
    }
    assert!(!sent.window_violated());

    let mut edges_only = grid_for(0..64, 0..64, 16, NeighbourGridMode::Edges);
    for sb in 0..4 {
        edges_only.record_flags(sb * 16, 0, 16, 16, NON_INTER_FLAG_SYNTAX);
    }
    assert_eq!(
        (
            edges_only.planes.cells.capacity(),
            edges_only.planes.leaves.capacity(),
            edges_only.planes.models.capacity()
        ),
        (0, 0, 0)
    );
}

fn partition_leaves(r: usize, c: usize, size: usize, seed: &mut u32, out: &mut Vec<[usize; 4]>) {
    *seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
    let half = size / 2;
    match (size, (*seed >> 16) % 4) {
        (1, _) | (_, 0) => out.push([r, c, size, size]),
        (_, 1) => out.extend([[r, c, size, half], [r + half, c, size, half]]),
        (_, 2) => out.extend([[r, c, half, size], [r, c + half, half, size]]),
        _ => {
            for (dr, dc) in [(0, 0), (0, half), (half, 0), (half, half)] {
                partition_leaves(r + dr, c + dc, half, seed, out);
            }
        }
    }
}

#[test]
fn edges_mode_matches_motion_plane_probes_and_contexts() {
    let mut plane = grid_for(0..16, 0..16, 8, NeighbourGridMode::Motion);
    let mut edges = grid_for(0..16, 0..16, 8, NeighbourGridMode::Edges);
    assert!(edges.planes.cells.is_empty());
    let leaves = [
        (0, 0, 4, 4),
        (0, 4, 4, 4),
        (4, 0, 4, 4),
        (4, 4, 2, 2),
        (4, 6, 2, 2),
        (6, 4, 2, 2),
        (6, 6, 2, 2),
        (0, 8, 4, 8),
        (0, 12, 4, 8),
        (8, 0, 1, 1),
        (8, 1, 1, 1),
        (9, 0, 1, 1),
        (9, 1, 1, 1),
        (8, 2, 2, 2),
        (10, 0, 2, 2),
        (10, 2, 2, 2),
        (8, 4, 4, 4),
        (12, 0, 8, 4),
        (8, 8, 1, 4),
        (8, 9, 1, 4),
        (8, 10, 2, 4),
        (8, 12, 4, 4),
        (12, 8, 8, 4),
    ];
    let modes = [
        MotionMode::Simple,
        MotionMode::InterIntra,
        MotionMode::LocalWarp,
        MotionMode::DeltaWarp,
        MotionMode::ExtendWarp,
    ];
    for (index, (r, c, n4w, n4h)) in leaves.into_iter().enumerate() {
        assert_eq!(
            plane.immediate_flags(r, c, n4w, n4h),
            edges.immediate_flags(r, c, n4w, n4h),
            "immediate probes of leaf {index}"
        );
        if r.is_multiple_of(8) {
            let up = r.wrapping_sub(1);
            for cols in [
                [c.wrapping_sub(1), c],
                [c + n4w - 1, c + n4w.saturating_sub(2)],
            ] {
                assert_eq!(
                    plane.sb_border_flags(c, up, cols),
                    edges.sb_border_flags(c, up, cols),
                    "border probes of leaf {index}"
                );
            }
        }
        let syntax = NeighbourFlagSyntax {
            is_inter: index % 4 != 3,
            ref_frame0: (index % 7) as i8,
            ref_frame1: index.is_multiple_of(3).then_some(6),
            skip: index.is_multiple_of(2),
            interp_filter: (index % 3) as u8,
            motion_mode: modes[index % 5],
            ..NON_INTER_FLAG_SYNTAX
        };
        plane.record_flags(r, c, n4w, n4h, syntax);
        edges.record_flags(r, c, n4w, n4h, syntax);
    }
    assert!(!plane.window_violated() && !edges.window_violated());

    let (sb4, rows, cols) = (16, 32, 48);
    let mut e2 = grid_for(0..rows, 0..cols, sb4, NeighbourGridMode::Edges);
    let mut p2 = grid_for(0..rows, 0..cols, sb4, NeighbourGridMode::Motion);
    assert!(e2.planes.cells.is_empty());
    let mut seed = 7;
    let mut saw_morph_ctx = false;
    for (sb_r, sb_c) in (0..rows / sb4).flat_map(|r| (0..cols / sb4).map(move |c| (r, c))) {
        let mut sb_leaves = Vec::new();
        partition_leaves(sb_r * sb4, sb_c * sb4, sb4, &mut seed, &mut sb_leaves);
        let base = seed as usize;
        for (index, [r, c, n4w, n4h]) in sb_leaves.into_iter().enumerate() {
            let i = base + index;
            let flags = NeighbourFlagSyntax {
                is_inter: !i.is_multiple_of(4),
                ref_frame0: if i % 4 == 1 {
                    INTRABC_REF_FRAME
                } else {
                    (i % 7) as i8
                },
                skip: !i.is_multiple_of(3),
                morph_pred: i % 8 == 1,
                ..NON_INTER_FLAG_SYNTAX
            };
            let block = MvBlockContext {
                mi_row: r,
                mi_col: c,
                bw4: n4w,
                bh4: n4h,
                sb_h4: sb4,
                ref_frame0: 0,
                ref_frame1: None,
                mi_rows: rows,
                mi_cols: cols,
            };
            let (ec, pc) = (
                super::super::block_neighbour_ctx(&e2, &block),
                super::super::block_neighbour_ctx(&p2, &block),
            );
            assert_eq!(
                (ec.intrabc_ctx(), ec.skip_ctx(), ec.morph_pred_ctx()),
                (pc.intrabc_ctx(), pc.skip_ctx(), pc.morph_pred_ctx())
            );
            saw_morph_ctx |= pc.morph_pred_ctx() != 0;
            e2.record_flags(r, c, n4w, n4h, flags);
            p2.record_flags(r, c, n4w, n4h, flags);
            p2.record_motion(r, c, n4w, n4h, ZERO_NEIGHBOUR_MOTION_VALUES);
        }
    }
    assert!(saw_morph_ctx);
    assert!(!e2.window_violated() && !p2.window_violated());
}

#[test]
fn leaf_models_index_exceeds_u16_without_dropping_warp_or_non_warp_leaves() {
    let mut grid = NeighbourMvGrid::new_for_tile(0..8, 0..8).unwrap();
    grid.planes
        .models
        .resize(65_540, [65_536, 0, 0, 65_536, 0, 0]);
    let warp = [65_536, 128, -64, 65_536, 12, -4];
    let inter = NeighbourFlagSyntax {
        is_inter: true,
        ref_frame0: 0,
        ..NON_INTER_FLAG_SYNTAX
    };
    let warp_leaf = grid.record_flags(0, 0, 2, 2, inter);
    grid.record_leaf_motion(
        warp_leaf,
        0,
        0,
        2,
        2,
        NeighbourMotionValues {
            mv: [MotionVector { row: 8, col: -4 }, MotionVector::ZERO],
            splat_warp: [Some(warp), None],
            stored_warp: Some(warp),
            ..ZERO_NEIGHBOUR_MOTION_VALUES
        },
    );
    let plain_leaf = grid.record_flags(0, 2, 2, 2, inter);
    grid.record_leaf_motion(
        plain_leaf,
        0,
        2,
        2,
        2,
        NeighbourMotionValues {
            mv: [MotionVector { row: -12, col: 16 }, MotionVector::ZERO],
            ..ZERO_NEIGHBOUR_MOTION_VALUES
        },
    );
    let stored_warp_leaf = grid.planes.leaves[warp_leaf as usize];
    assert_eq!(stored_warp_leaf.models_index(), 65_540);
    assert_eq!(grid.splat_models(&stored_warp_leaf), [Some(warp), None]);
    assert_eq!(grid.probe(0, 0).and_then(|p| p.stored_warp()), Some(warp));
    let plain = grid.get(0, 2).expect("non-warp leaf must resolve");
    assert_eq!(plain.motion.mv, MotionVector { row: -12, col: 16 });
    assert_eq!(grid.planes.leaves[plain_leaf as usize].models_index(), 0);
}

#[test]
fn motion_mode_compaction_jump_and_tile_reset() {
    let (rows, cols, sb_h4) = (64, 16, 8);
    let mut grid = grid_for(0..rows, 0..cols, sb_h4, NeighbourGridMode::Motion);
    let model0 = |tag: usize| [65_536 + tag as i32 * 4_096, 128, -64, 65_536, 12, -4];
    let model1 = |tag: usize| [65_536, 256, 64, 65_536 + tag as i32 * 2_048, -8, 16];
    let mv_for = |sb: usize, idx: usize| MotionVector {
        row: (sb as i32 + 1) * 8 + idx as i32,
        col: (idx as i32 + 1) * -4,
    };

    for sb in 0..8 {
        let base_r = sb * sb_h4;
        grid.enter_sb_row(base_r);
        if sb >= 2 {
            assert!(grid.planes.leaves.len() < grid.planes.cells.len());
            assert!(grid.planes.models.len() < grid.planes.cells.len());
        }
        let mut tag = sb * 100;
        for rr in base_r..base_r + 4 {
            for cc in 0..cols {
                let m = model0(tag);
                record_warp_leaf(
                    &mut grid,
                    (rr, cc, 1, 1),
                    (1, None),
                    [mv_for(sb, tag & 7), MotionVector::ZERO],
                    CWP_EQUAL,
                    (Some(m), [Some(m), None]),
                );
                tag += 1;
            }
        }
        let sm = model0(sb * 10 + 1);
        record_warp_leaf(
            &mut grid,
            (base_r + 2, 0, 8, 6),
            (1, None),
            [mv_for(sb, 1), MotionVector::ZERO],
            CWP_EQUAL,
            (Some(sm), [Some(sm), None]),
        );
        record_warp_leaf(
            &mut grid,
            (base_r + 4, 8, 8, 4),
            (1, Some(2)),
            [mv_for(sb, 2), mv_for(sb, 3)],
            24,
            (
                Some(model0(sb * 10 + 2)),
                [Some(model0(sb * 10 + 3)), Some(model1(sb * 10 + 4))],
            ),
        );

        if sb > 0 {
            let pb = (sb - 1) * sb_h4;
            let (exp_sm, exp_smv) = (model0((sb - 1) * 10 + 1), mv_for(sb - 1, 1));
            let (exp_cs, exp_c0, exp_c1) = (
                model0((sb - 1) * 10 + 2),
                model0((sb - 1) * 10 + 3),
                model1((sb - 1) * 10 + 4),
            );
            for rr in pb + 4..pb + 8 {
                for cc in [0i32, 3, 7] {
                    let (p, c) = (
                        grid.probe(rr as i32, cc).unwrap(),
                        grid.get(rr as i32, cc).unwrap(),
                    );
                    assert_eq!(
                        (p.stored_warp(), p.sub_mv(0)),
                        (
                            Some(exp_sm),
                            warp_sub_mv_at(exp_sm, pb + 2, 0, rr, cc as usize)
                        )
                    );
                    assert_eq!(
                        (c.motion.mv, c.motion.warp_params()),
                        (exp_smv, Some(exp_sm))
                    );
                }
                for cc in [8i32, 11, 15] {
                    let (p, c) = (
                        grid.probe(rr as i32, cc).unwrap(),
                        grid.get(rr as i32, cc).unwrap(),
                    );
                    assert_eq!(
                        (p.stored_warp(), p.sub_mv(0), p.sub_mv(1)),
                        (
                            Some(exp_cs),
                            warp_sub_mv_at(exp_c0, pb + 4, 8, rr, cc as usize),
                            warp_sub_mv_at(exp_c1, pb + 4, 8, rr, cc as usize)
                        )
                    );
                    assert_eq!(
                        (c.motion.cwp_weight, c.motion.warp_params()),
                        (24, Some(exp_cs))
                    );
                }
            }
        }
    }
    assert!(!grid.window_violated());

    let mut jump = grid_for(0..40, 0..16, 8, NeighbourGridMode::Motion);
    jump.enter_sb_row(0);
    record_warp_leaf(
        &mut jump,
        (0, 0, 8, 8),
        (1, None),
        [MotionVector { row: 1, col: 2 }, MotionVector::ZERO],
        CWP_EQUAL,
        (Some(model0(1)), [None, None]),
    );
    assert_eq!((jump.planes.leaves.len(), jump.planes.models.len()), (2, 1));
    jump.enter_sb_row(16);
    assert_eq!((jump.planes.leaves.len(), jump.planes.models.len()), (1, 0));

    let mut tile = grid_for(0..16, 0..16, 8, NeighbourGridMode::Motion);
    tile.enter_sb_row(0);
    tile.record_flags(0, 0, 16, 8, inter_flags(2, None, MotionMode::Simple, true));
    tile.enter_sb_row(8);
    assert_eq!(tile.sb_border_flags(8, 7, [0, 8])[0].ref_frame0(), 2);
    tile.reset_for_tile(0..16, 0..16, 8, NeighbourGridMode::Motion)
        .unwrap();
    let imm = tile.immediate_flags(4, 4, 4, 4);
    assert!(
        !imm[0].is_present()
            && !imm[1].is_present()
            && !tile.sb_border_flags(8, 7, [0, 8])[0].is_present()
    );
}
