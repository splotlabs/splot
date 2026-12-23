// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;

macro_rules! t_items {
    ($($i:item)*) => { $($i)* };
}

t_items! {
const fn mv(row: i32, col: i32) -> MotionVector { MotionVector { row, col } }
const fn wbv(mv: MotionVector, weight: u16) -> WeightedBv { WeightedBv { mv, weight } }
const fn adj(mv: MotionVector) -> WeightedBv { wbv(mv, ADJACENT_SMVP_WEIGHT) }
fn spatial_intrabc_scan(geometry: SpatialScanGeometry, lookup: impl Fn(usize, usize) -> Option<MotionVector>, is_coded: impl Fn(usize, usize) -> bool) -> SpatialIntrabcScan {
    spatial_intrabc_scan_with_base_col(geometry, lookup, is_coded, |_, _| None)
}
fn frontier_geometry(mi_row: usize, mi_col: usize) -> IntrabcStackGeometry {
    IntrabcStackGeometry { mi_row, mi_col, n4w: 8, n4h: 16, sb_samples: 128, frame_w: 1920, frame_h: 1080 }
}
fn drl(index: usize) -> IntrabcRefSelection {
    IntrabcRefSelection::new(2, index).expect("frontier ref_bv_idx is within the DRL bound")
}
fn no_spatial() -> SpatialIntrabcScan {
    SpatialIntrabcScan { candidates: FixedStack::new(), nearest_len: 0, comparisons: 0 }
}
fn generic_scan_geom(mi_row: usize, mi_col: usize, bw4: usize) -> SpatialScanGeometry {
    SpatialScanGeometry { mi_row, mi_col, n4w: bw4, n4h: 4, mi_rows: 64, mi_cols: 64, sb_size4: 32 }
}
fn probe_above_row_columns(geom: SpatialScanGeometry, tr_col: Option<usize>) -> Vec<usize> {
    let cols = std::cell::RefCell::new(Vec::new());
    let _ = spatial_intrabc_scan(
        geom,
        |r, c| { if r + 1 == geom.mi_row { cols.borrow_mut().push(c); } None },
        |r, c| Some((r, c)) == tr_col.map(|t| (geom.mi_row - 1, t)),
    );
    cols.into_inner()
}

#[test]
fn frontier_stacks_and_rmb_admission_match_spec() {
    #[expect(clippy::type_complexity, reason = "a table of test cases")]
    let cases: &[(&[MotionVector], usize, &[MotionVector], [MotionVector; 4])] = &[
        (&[mv(-512, 0)], 112, &[], [mv(-1024, 0), mv(0, -3072), mv(-512, 0), mv(0, -256)]),
        (&[mv(0, -256), mv(-512, 0)], 232, &[], [mv(0, -256), mv(-1024, 0), mv(0, -3072), mv(-512, 0)]),
        (&[mv(0, -3072), mv(0, -256), mv(-512, 0)], 240, &[mv(0, -3072)], [mv(0, -3072), mv(0, -256), mv(-1024, 0), mv(0, -3072)]),
    ];
    for &(bank, mi_col, spatial, expected) in cases {
        assert_eq!(build_intrabc_ref_mv_stack_from_candidates(bank, frontier_geometry(0, mi_col), true, spatial, 0), expected);
    }

    let cand = mv(0, -256);
    for (bank, pr, exp) in [
        (&[cand][..], 0, [cand, mv(-1024, 0)]),
        (&[cand][..], MAX_PR_NUM, [cand, cand]),
        (&[mv(-512, 0), cand][..], MAX_PR_NUM - 1, [cand, cand]),
    ] {
        assert_eq!(build_intrabc_ref_mv_stack_from_candidates(bank, frontier_geometry(0, 232), true, &[cand], pr)[..2], exp);
    }
}

#[test]
fn admission_selection_and_drl_reorder_rules() {
    assert_eq!(select_intrabc_ref_mv_from_candidates(&[mv(-512, 0)], frontier_geometry(0, 112), &no_spatial(), true, DrlReorder::Always, drl(3)), mv(0, -256));
    for (enable_bank, expected) in [(true, mv(0, -3072)), (false, mv(-512, 0))] {
        assert_eq!(select_intrabc_ref_mv_from_candidates(&[mv(0, -256), mv(-512, 0)], frontier_geometry(0, 232), &no_spatial(), enable_bank, DrlReorder::Always, drl(2)), expected);
    }
    let one = SpatialIntrabcScan { candidates: FixedStack::from_entries([adj(mv(0, -64))]), nearest_len: 1, comparisons: 0 };
    assert_eq!(select_intrabc_ref_mv_from_candidates(&[], frontier_geometry(0, 240), &one, true, DrlReorder::Always, drl(0)), mv(0, -64));

    let unsorted = SpatialIntrabcScan { candidates: FixedStack::from_entries([wbv(mv(0, -64), 0), wbv(mv(-512, 0), 1)]), nearest_len: 2, comparisons: 0 };
    let tie = SpatialIntrabcScan { candidates: FixedStack::from_entries([wbv(mv(-1024, 0), 1), wbv(mv(-512, 0), 1)]), nearest_len: 2, comparisons: 0 };
    let tail = SpatialIntrabcScan { candidates: FixedStack::from_entries([wbv(mv(0, -64), 0), wbv(mv(-512, 0), 1)]), nearest_len: 1, comparisons: 0 };
    for (scan, mode, idx, expected) in [
        (&unsorted, DrlReorder::Always, 0, mv(-512, 0)), (&unsorted, DrlReorder::Always, 1, mv(0, -64)),
        (&unsorted, DrlReorder::Disabled, 0, mv(0, -64)), (&unsorted, DrlReorder::Constraint, 0, mv(0, -64)),
        (&tie, DrlReorder::Always, 0, mv(-1024, 0)), (&tail, DrlReorder::Always, 0, mv(0, -64)),
    ] {
        assert_eq!(select_intrabc_ref_mv_from_candidates(&[], frontier_geometry(0, 240), scan, false, mode, drl(idx)), expected);
    }

    let outside = SpatialIntrabcScan { candidates: FixedStack::from_entries([adj(mv(1, 1)), adj(mv(2, 2)), adj(mv(3, 3)), wbv(mv(4, 4), 2)]), nearest_len: 4, comparisons: 0 };
    for (scan, mode, expected) in [
        (unsorted, DrlReorder::Always, [mv(-512, 0), mv(0, -64), mv(-1024, 0), mv(0, -3072)]),
        (outside, DrlReorder::Constraint, [mv(4, 4), mv(2, 2), mv(3, 3), mv(1, 1)]),
    ] {
        for max in 0..=2 {
            let refs = intrabc_ref_mv_stack(&[], frontier_geometry(0, 240), &scan, false, mode, IntrabcRefSelection::new(max, 0).unwrap());
            assert_eq!(&*refs, &expected[..max as usize + 2]);
        }
    }
}

#[test]
fn probe_capture_capacity_and_spatial_scan_weights() {
    let g = SpatialScanGeometry { mi_row: 4, mi_col: 4, n4w: 2, n4h: 2, mi_rows: 16, mi_cols: 16, sb_size4: 16 };
    let probes = capture_spatial_intrabc_probes(g, |_, _| true, |_, col| Some(col));
    assert_eq!(probes.probes.len(), 9);
    let scan = probes.resolve(|r, c| Some(mv(-8 * r as i32, -8 * c as i32 - 64)));
    assert_eq!((scan.candidates.len(), scan.nearest_len, scan.comparisons), (MAX_REF_MV_STACK_SIZE, MAX_REF_MV_STACK_SIZE, 15));

    let mut stack = SpatialBvStack::new();
    for i in 0..MAX_SPATIAL_INTRABC_CANDIDATES { assert!(stack.try_push(wbv(mv(-8 * (i as i32 + 1), 0), 1))); }
    let full = stack;
    assert!(!stack.try_push(wbv(mv(1, 1), 7)) && stack[..] == full[..]);

    let geom = SpatialScanGeometry { mi_row: 4, mi_col: 8, n4w: 4, n4h: 4, mi_rows: 64, mi_cols: 64, sb_size4: 32 };
    assert_eq!(spatial_intrabc_scan(geom, |r, c| (r == 7 && c == 7).then_some(mv(0, -64)), |_, _| false).candidates[..], [adj(mv(0, -64))]);
    assert_eq!(spatial_intrabc_scan(geom, |r, c| (r == 3 && c == 8).then_some(mv(-8, 0)), |_, _| false).candidates[..], [adj(mv(-8, 0))]);
    assert!(spatial_intrabc_scan(geom, |r, c| (r == 4 && c == 5).then_some(mv(0, -512)), |_, _| false).candidates.is_empty());
    let scan_col = spatial_intrabc_scan_with_base_col(
        geom, |r, c| (r == 4 && c == 5).then_some(mv(0, -512)), |_, _| false,
        |r, c| match (r, c) { (4, 5) => Some(4), (4, 7) => Some(6), _ => None },
    );
    assert!(scan_col.candidates[..] == [wbv(mv(0, -512), 0)] && scan_col.nearest_len == 0);

    let dedup = spatial_intrabc_scan(SpatialScanGeometry { mi_row: 0, mi_col: 8, n4w: 8, n4h: 16, ..geom }, |r, c| (c == 7 && r < 16).then_some(mv(0, -3072)), |_, _| false);
    assert_eq!(dedup.candidates[..], [wbv(mv(0, -3072), 2)]);
}

#[test]
fn sb_border_and_within_sb_above_row_tables_and_weights() {
    let table: &[(usize, usize, Option<usize>, &[usize])] = &[
        (20, 1, Some(9), &[8, 9, 7]), (20, 2, Some(10), &[9, 8, 10, 7]), (20, 4, Some(12), &[11, 8, 12, 7]),
        (32, 1, None, &[8, 10, 6]), (32, 2, None, &[8, 10, 6]), (32, 4, None, &[10, 8, 12, 6]),
    ];
    for &(mi_row, bw4, tr_col, expected) in table {
        assert_eq!(probe_above_row_columns(generic_scan_geom(mi_row, 8, bw4), tr_col), expected);
    }
    assert_eq!(probe_above_row_columns(SpatialScanGeometry { mi_row: 32, mi_col: 9, n4w: 4, n4h: 4, mi_rows: 64, mi_cols: 64, sb_size4: 32 }, None), vec![10, 8, 12, 6]);

    let g32 = SpatialScanGeometry { mi_row: 32, mi_col: 56, n4w: 8, n4h: 16, mi_rows: 270, mi_cols: 480, sb_size4: 32 };
    assert_eq!(spatial_intrabc_scan(g32, |r, c| (r == 31 && c == 62).then_some(mv(-512, 0)), |_, _| false).candidates[..], [adj(mv(-512, 0))]);
    assert!(spatial_intrabc_scan(g32, |r, c| (r == 31 && c == 60).then_some(mv(7, -99)), |_, _| false).candidates.is_empty());
    assert_eq!(spatial_intrabc_scan(SpatialScanGeometry { mi_col: 57, ..g32 }, |r, c| (r == 31 && c == 62).then_some(mv(-512, 0)), |_, _| false).candidates[..], [adj(mv(-512, 0))]);
    assert_eq!(spatial_intrabc_scan(SpatialScanGeometry { mi_row: 48, ..g32 }, |r, c| (r == 47 && (56..=63).contains(&c)).then_some(mv(-512, 0)), |_, _| true).candidates[..], [wbv(mv(-512, 0), 2)]);
    assert_eq!(spatial_intrabc_scan(SpatialScanGeometry { mi_col: 320, ..g32 }, |r, c| (r == 31 && c == 318).then_some(mv(0, -256)), |_, _| false).candidates[..], [wbv(mv(0, -256), 0)]);

    let g192 = SpatialScanGeometry { mi_row: 192, mi_col: 112, n4w: 16, n4h: 8, ..g32 };
    let s192 = spatial_intrabc_scan(
        g192, |r, c| match (r, c) { (192..=199, 111) => Some(mv(-1024, 0)), (191, 126) => Some(mv(-512, 0)), _ => None }, |_, _| false,
    );
    assert_eq!(s192.candidates[..], [wbv(mv(-1024, 0), 2), wbv(mv(-512, 0), 1)]);
    let g192_stack = IntrabcStackGeometry { mi_row: 192, mi_col: 112, n4w: 16, n4h: 8, sb_samples: 128, frame_w: 1920, frame_h: 1080 };
    assert_eq!(select_intrabc_ref_mv_from_candidates(&[], g192_stack, &s192, true, DrlReorder::Always, drl(0)), mv(-1024, 0));
    assert_eq!(select_intrabc_ref_mv_from_candidates(&[], g192_stack, &s192, true, DrlReorder::Always, drl(1)), mv(-512, 0));

    let g16 = SpatialScanGeometry { mi_row: 16, mi_col: 9, n4w: 1, n4h: 2, mi_rows: 32, mi_cols: 64, sb_size4: 16 };
    let bv = mv(-64, 64);
    assert_eq!(spatial_intrabc_scan(g16, |r, c| (r == 15 && (c == 8 || c == 10)).then_some(bv), |r, c| r == 15 && c == 10).candidates[..], [wbv(bv, 1)]);
    assert!(spatial_intrabc_scan(generic_scan_geom(32, 8, 2), |r, c| (r == 31 && c == 7).then_some(mv(9, -9)), |_, _| false).candidates.is_empty());
    assert!(spatial_intrabc_scan(generic_scan_geom(32, 8, 1), |r, c| (r == 31 && c == 9).then_some(mv(-8, -8)), |_, _| false).candidates.is_empty());
    assert_eq!(spatial_intrabc_scan(generic_scan_geom(32, 8, 1), |r, c| (r == 31 && c == 10).then_some(mv(-8, -8)), |_, _| false).candidates[..], [adj(mv(-8, -8))]);
}
}
