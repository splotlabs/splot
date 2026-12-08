// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;

const fn mv(row: i32, col: i32) -> MotionVector {
    MotionVector { row, col }
}

const fn wbv(mv: MotionVector, weight: u16) -> WeightedBv {
    WeightedBv { mv, weight }
}

const fn adj(mv: MotionVector) -> WeightedBv {
    wbv(mv, ADJACENT_SMVP_WEIGHT)
}

fn spatial_intrabc_scan(
    geometry: SpatialScanGeometry,
    lookup: impl Fn(usize, usize) -> Option<MotionVector>,
    is_coded: impl Fn(usize, usize) -> bool,
) -> SpatialIntrabcScan {
    spatial_intrabc_scan_with_base_col(geometry, lookup, is_coded, |_, _| None)
}

fn frontier_geometry(mi_row: usize, mi_col: usize) -> IntrabcStackGeometry {
    IntrabcStackGeometry {
        mi_row,
        mi_col,
        n4w: 8,
        n4h: 16,
        sb_samples: 128,
        frame_w: 1920,
        frame_h: 1080,
    }
}

fn drl(index: usize) -> IntrabcRefSelection {
    IntrabcRefSelection::new(2, index).expect("frontier ref_bv_idx is within the DRL bound")
}

fn bounds(mi_row: i32, mi_col: i32) -> RmbCandBounds {
    RmbCandBounds {
        mi_row,
        mi_col,
        block_w: 32,
        block_h: 64,
        frame_w: 1920,
        frame_h: 1080,
    }
}

fn no_spatial() -> SpatialIntrabcScan {
    SpatialIntrabcScan {
        candidates: FixedStack::new(),
        nearest_len: 0,
        comparisons: 0,
    }
}

fn generic_scan_geom(mi_row: usize, mi_col: usize, bw4: usize) -> SpatialScanGeometry {
    SpatialScanGeometry {
        mi_row,
        mi_col,
        n4w: bw4,
        n4h: 4,
        mi_rows: 64,
        mi_cols: 64,
        sb_size4: 32,
    }
}

fn probe_above_row_columns(geom: SpatialScanGeometry, tr_col: Option<usize>) -> Vec<usize> {
    let cols = std::cell::RefCell::new(Vec::new());
    let _ = spatial_intrabc_scan(
        geom,
        |r, c| {
            if r + 1 == geom.mi_row {
                cols.borrow_mut().push(c);
            }
            None
        },
        |r, c| Some((r, c)) == tr_col.map(|t| (geom.mi_row - 1, t)),
    );
    cols.into_inner()
}

#[test]
fn frontier_stacks_and_rmb_admission_match_spec() {
    #[expect(clippy::type_complexity)]
    let cases: &[(&[MotionVector], usize, &[MotionVector], [MotionVector; 4])] = &[
        (
            &[mv(-512, 0)],
            112,
            &[],
            [mv(-1024, 0), mv(0, -3072), mv(-512, 0), mv(0, -256)],
        ),
        (
            &[mv(0, -256), mv(-512, 0)],
            232,
            &[],
            [mv(0, -256), mv(-1024, 0), mv(0, -3072), mv(-512, 0)],
        ),
        (
            &[mv(0, -3072), mv(0, -256), mv(-512, 0)],
            240,
            &[mv(0, -3072)],
            [mv(0, -3072), mv(0, -256), mv(-1024, 0), mv(0, -3072)],
        ),
    ];
    for &(bank, mi_col, spatial, expected) in cases {
        let stack = build_intrabc_ref_mv_stack_from_candidates(
            bank,
            frontier_geometry(0, mi_col),
            true,
            spatial,
            0,
        );
        assert_eq!(stack, expected);
    }

    assert!(!check_rmb_cand(mv(-512, 0), &[], bounds(0, 112), &mut 0));
    assert!(check_rmb_cand(mv(0, -256), &[], bounds(0, 232), &mut 0));
    let cand = mv(0, -256);
    assert!(!check_rmb_cand(cand, &[cand], bounds(0, 232), &mut 0));
    let mut spent = MAX_PR_NUM;
    assert!(check_rmb_cand(cand, &[cand], bounds(0, 232), &mut spent));
    let mut almost = MAX_PR_NUM - 1;
    assert!(!check_rmb_cand(
        mv(-512, 0),
        &[cand],
        bounds(0, 112),
        &mut almost
    ));
    assert_eq!(almost, MAX_PR_NUM);
    assert!(check_rmb_cand(cand, &[cand], bounds(0, 232), &mut almost));
}

#[test]
fn admission_selection_and_drl_reorder_rules() {
    assert_eq!(
        select_intrabc_ref_mv_from_candidates(
            &[mv(-512, 0)],
            frontier_geometry(0, 112),
            &no_spatial(),
            true,
            DrlReorder::Always,
            drl(3),
        ),
        mv(0, -256),
    );
    for (enable_bank, expected) in [(true, mv(0, -3072)), (false, mv(-512, 0))] {
        assert_eq!(
            select_intrabc_ref_mv_from_candidates(
                &[mv(0, -256), mv(-512, 0)],
                frontier_geometry(0, 232),
                &no_spatial(),
                enable_bank,
                DrlReorder::Always,
                drl(2),
            ),
            expected,
        );
    }
    let one = SpatialIntrabcScan {
        candidates: FixedStack::from_entries([adj(mv(0, -64))]),
        nearest_len: 1,
        comparisons: 0,
    };
    assert_eq!(
        select_intrabc_ref_mv_from_candidates(
            &[],
            frontier_geometry(0, 240),
            &one,
            true,
            DrlReorder::Always,
            drl(0),
        ),
        mv(0, -64),
    );

    let unsorted = SpatialIntrabcScan {
        candidates: FixedStack::from_entries([wbv(mv(0, -64), 0), wbv(mv(-512, 0), 1)]),
        nearest_len: 2,
        comparisons: 0,
    };
    for (mode, idx, expected) in [
        (DrlReorder::Always, 0, mv(-512, 0)),
        (DrlReorder::Always, 1, mv(0, -64)),
        (DrlReorder::Disabled, 0, mv(0, -64)),
        (DrlReorder::Constraint, 0, mv(0, -64)),
    ] {
        assert_eq!(
            select_intrabc_ref_mv_from_candidates(
                &[],
                frontier_geometry(0, 240),
                &unsorted,
                false,
                mode,
                drl(idx),
            ),
            expected,
        );
    }

    let tie = SpatialIntrabcScan {
        candidates: FixedStack::from_entries([wbv(mv(-1024, 0), 1), wbv(mv(-512, 0), 1)]),
        nearest_len: 2,
        comparisons: 0,
    };
    let tail = SpatialIntrabcScan {
        candidates: FixedStack::from_entries([wbv(mv(0, -64), 0), wbv(mv(-512, 0), 1)]),
        nearest_len: 1,
        comparisons: 0,
    };
    for (scan, expected) in [(&tie, mv(-1024, 0)), (&tail, mv(0, -64))] {
        assert_eq!(
            select_intrabc_ref_mv_from_candidates(
                &[],
                frontier_geometry(0, 240),
                scan,
                false,
                DrlReorder::Always,
                drl(0),
            ),
            expected,
        );
    }

    let mut swap = vec![wbv(mv(1, 1), 0), wbv(mv(2, 2), 1)];
    sort_nearest_max_weight_to_slot0(&mut swap);
    assert_eq!(swap, [wbv(mv(2, 2), 1), wbv(mv(1, 1), 0)]);
    let mut equal = vec![wbv(mv(1, 1), 2), wbv(mv(2, 2), 2)];
    sort_nearest_max_weight_to_slot0(&mut equal);
    assert_eq!(equal[0], wbv(mv(1, 1), 2));
    let mut empty: Vec<WeightedBv> = Vec::new();
    sort_nearest_max_weight_to_slot0(&mut empty);
    assert!(empty.is_empty());
}

#[test]
fn probe_capture_capacity_and_spatial_scan_weights() {
    let g = SpatialScanGeometry {
        mi_row: 4,
        mi_col: 4,
        n4w: 2,
        n4h: 2,
        mi_rows: 16,
        mi_cols: 16,
        sb_size4: 16,
    };
    let probes = capture_spatial_intrabc_probes(g, |_, _| true, |_, col| Some(col));
    assert_eq!(probes.probes.len(), 9);
    let scan = probes.resolve(|r, c| Some(mv(-8 * r as i32, -8 * c as i32 - 64)));
    assert_eq!(scan.candidates.len(), MAX_REF_MV_STACK_SIZE);
    assert_eq!(scan.nearest_len, MAX_REF_MV_STACK_SIZE);
    assert_eq!(scan.comparisons, 15);

    let mut stack = SpatialBvStack::new();
    for i in 0..MAX_SPATIAL_INTRABC_CANDIDATES {
        assert!(stack.try_push(wbv(mv(-8 * (i as i32 + 1), 0), 1)));
    }
    let full = stack;
    assert!(!stack.try_push(wbv(mv(1, 1), 7)));
    assert_eq!(stack[..], full[..]);

    let geom = SpatialScanGeometry {
        mi_row: 4,
        mi_col: 8,
        n4w: 4,
        n4h: 4,
        mi_rows: 64,
        mi_cols: 64,
        sb_size4: 32,
    };
    assert_eq!(
        spatial_intrabc_scan(
            geom,
            |r, c| (r == 7 && c == 7).then_some(mv(0, -64)),
            |_, _| false
        )
        .candidates[..],
        [adj(mv(0, -64))]
    );
    assert_eq!(
        spatial_intrabc_scan(
            geom,
            |r, c| (r == 3 && c == 8).then_some(mv(-8, 0)),
            |_, _| false
        )
        .candidates[..],
        [adj(mv(-8, 0))]
    );
    assert!(
        spatial_intrabc_scan(
            geom,
            |r, c| (r == 4 && c == 5).then_some(mv(0, -512)),
            |_, _| false
        )
        .candidates
        .is_empty()
    );
    let scan_col = spatial_intrabc_scan_with_base_col(
        geom,
        |r, c| (r == 4 && c == 5).then_some(mv(0, -512)),
        |_, _| false,
        |r, c| match (r, c) {
            (4, 5) => Some(4),
            (4, 7) => Some(6),
            _ => None,
        },
    );
    assert_eq!(scan_col.candidates[..], [wbv(mv(0, -512), 0)]);
    assert_eq!(scan_col.nearest_len, 0);

    let dedup = spatial_intrabc_scan(
        SpatialScanGeometry {
            mi_row: 0,
            mi_col: 8,
            n4w: 8,
            n4h: 16,
            ..geom
        },
        |r, c| (c == 7 && r < 16).then_some(mv(0, -3072)),
        |_, _| false,
    );
    assert_eq!(dedup.candidates[..], [wbv(mv(0, -3072), 2)]);
}

#[test]
fn sb_border_and_within_sb_above_row_tables_and_weights() {
    let table: &[(usize, usize, Option<usize>, &[usize])] = &[
        (20, 1, Some(9), &[8, 9, 7]),
        (20, 2, Some(10), &[9, 8, 10, 7]),
        (20, 4, Some(12), &[11, 8, 12, 7]),
        (32, 1, None, &[8, 10, 6]),
        (32, 2, None, &[8, 10, 6]),
        (32, 4, None, &[10, 8, 12, 6]),
    ];
    for &(mi_row, bw4, tr_col, expected) in table {
        assert_eq!(
            probe_above_row_columns(generic_scan_geom(mi_row, 8, bw4), tr_col),
            expected
        );
    }
    assert_eq!(
        probe_above_row_columns(
            SpatialScanGeometry {
                mi_row: 32,
                mi_col: 9,
                n4w: 4,
                n4h: 4,
                mi_rows: 64,
                mi_cols: 64,
                sb_size4: 32
            },
            None
        ),
        vec![10, 8, 12, 6],
    );

    let g32 = SpatialScanGeometry {
        mi_row: 32,
        mi_col: 56,
        n4w: 8,
        n4h: 16,
        mi_rows: 270,
        mi_cols: 480,
        sb_size4: 32,
    };
    let s32 = spatial_intrabc_scan(
        g32,
        |r, c| (r == 31 && c == 62).then_some(mv(-512, 0)),
        |_, _| false,
    );
    assert_eq!(s32.candidates[..], [adj(mv(-512, 0))]);
    assert!(
        spatial_intrabc_scan(
            g32,
            |r, c| (r == 31 && c == 60).then_some(mv(7, -99)),
            |_, _| false
        )
        .candidates
        .is_empty()
    );
    assert_eq!(
        spatial_intrabc_scan(
            SpatialScanGeometry { mi_col: 57, ..g32 },
            |r, c| (r == 31 && c == 62).then_some(mv(-512, 0)),
            |_, _| false
        )
        .candidates[..],
        [adj(mv(-512, 0))]
    );
    assert_eq!(
        spatial_intrabc_scan(
            SpatialScanGeometry { mi_row: 48, ..g32 },
            |r, c| (r == 47 && (56..=63).contains(&c)).then_some(mv(-512, 0)),
            |_, _| true
        )
        .candidates[..],
        [wbv(mv(-512, 0), 2)]
    );
    assert_eq!(
        spatial_intrabc_scan(
            SpatialScanGeometry { mi_col: 320, ..g32 },
            |r, c| (r == 31 && c == 318).then_some(mv(0, -256)),
            |_, _| false
        )
        .candidates[..],
        [wbv(mv(0, -256), 0)]
    );

    let g192 = SpatialScanGeometry {
        mi_row: 192,
        mi_col: 112,
        n4w: 16,
        n4h: 8,
        ..g32
    };
    let s192 = spatial_intrabc_scan(
        g192,
        |r, c| match (r, c) {
            (192..=199, 111) => Some(mv(-1024, 0)),
            (191, 126) => Some(mv(-512, 0)),
            _ => None,
        },
        |_, _| false,
    );
    assert_eq!(
        s192.candidates[..],
        [wbv(mv(-1024, 0), 2), wbv(mv(-512, 0), 1)]
    );
    let g192_stack = IntrabcStackGeometry {
        mi_row: 192,
        mi_col: 112,
        n4w: 16,
        n4h: 8,
        sb_samples: 128,
        frame_w: 1920,
        frame_h: 1080,
    };
    assert_eq!(
        select_intrabc_ref_mv_from_candidates(
            &[],
            g192_stack,
            &s192,
            true,
            DrlReorder::Always,
            drl(0)
        ),
        mv(-1024, 0)
    );
    assert_eq!(
        select_intrabc_ref_mv_from_candidates(
            &[],
            g192_stack,
            &s192,
            true,
            DrlReorder::Always,
            drl(1)
        ),
        mv(-512, 0)
    );

    let g16 = SpatialScanGeometry {
        mi_row: 16,
        mi_col: 9,
        n4w: 1,
        n4h: 2,
        mi_rows: 32,
        mi_cols: 64,
        sb_size4: 16,
    };
    let bv = mv(-64, 64);
    assert_eq!(
        spatial_intrabc_scan(
            g16,
            |r, c| (r == 15 && (c == 8 || c == 10)).then_some(bv),
            |r, c| r == 15 && c == 10
        )
        .candidates[..],
        [wbv(bv, 1)]
    );
    assert!(
        spatial_intrabc_scan(
            generic_scan_geom(32, 8, 2),
            |r, c| (r == 31 && c == 7).then_some(mv(9, -9)),
            |_, _| false
        )
        .candidates
        .is_empty()
    );
    assert!(
        spatial_intrabc_scan(
            generic_scan_geom(32, 8, 1),
            |r, c| (r == 31 && c == 9).then_some(mv(-8, -8)),
            |_, _| false
        )
        .candidates
        .is_empty()
    );
    assert_eq!(
        spatial_intrabc_scan(
            generic_scan_geom(32, 8, 1),
            |r, c| (r == 31 && c == 10).then_some(mv(-8, -8)),
            |_, _| false
        )
        .candidates[..],
        [adj(mv(-8, -8))]
    );
}
