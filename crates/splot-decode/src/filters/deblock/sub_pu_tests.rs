// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::super::grid::{block_cells, shr_ceil};
use super::super::{DeblockBlock, DeblockPredictionUnit, DeblockSubPuSize};
use super::*;
use splot_core::tables::conversion::{TX_HEIGHT, TX_WIDTH};

/// A record and the largest transform of its block, the § 7.17.2 unit of a record without sub-units.
type Record = (DeblockBlock, u8);
type Pair = (usize, usize);

macro_rules! t_items { ($($i:item)*) => { $($i)* }; }

t_items! {
/// Transform partitions as `[x, y, width, height]` in quarters of the largest transform.
const SPLITS: [&[[usize; 4]]; 8] = [
    &[[0, 0, 4, 4]],
    &[[0, 0, 2, 2], [2, 0, 2, 2], [0, 2, 2, 2], [2, 2, 2, 2]],
    &[[0, 0, 4, 2], [0, 2, 4, 2]],
    &[[0, 0, 2, 4], [2, 0, 2, 4]],
    &[[0, 0, 4, 1], [0, 1, 4, 1], [0, 2, 4, 1], [0, 3, 4, 1]],
    &[[0, 0, 1, 4], [1, 0, 1, 4], [2, 0, 1, 4], [3, 0, 1, 4]],
    &[[0, 0, 2, 1], [2, 0, 2, 1], [0, 1, 4, 2], [0, 3, 2, 1], [2, 3, 2, 1]],
    &[[0, 0, 1, 2], [0, 2, 1, 2], [1, 0, 2, 4], [3, 0, 1, 2], [3, 2, 1, 2]],
];
const UNITS: [Option<Pair>; 8] = [None, None, Some((4, 4)), Some((8, 8)), Some((16, 16)), Some((8, 16)), Some((16, 8)), Some((4, 16))];

fn tx_dim<const PASS: usize>(tx: u8) -> usize { (if PASS == 0 { TX_WIDTH } else { TX_HEIGHT })[usize::from(tx)] as usize }
fn base(block: &DeblockBlock, (sub_x, sub_y): Pair) -> Pair {
    ((usize::from(block.prediction.base_c) * MI_SIZE) >> sub_x, (usize::from(block.prediction.base_r) * MI_SIZE) >> sub_y)
}
fn unit(size: DeblockSubPuSize, (sub_x, sub_y): Pair) -> Pair { ((size.width() >> sub_x).max(1), (size.height() >> sub_y).max(1)) }
fn sub_pu_base(block: &DeblockBlock, (x, y): Pair, sub: Pair) -> Pair {
    let ((bx, by), (w, h)) = (base(block, sub), block.sub_pu_size.map_or((usize::MAX, usize::MAX), |size| unit(size, sub)));
    (bx + x.saturating_sub(bx) / w * w, by + y.saturating_sub(by) / h * h)
}
fn sub_pu_filter_dimension(tx_size: usize, sub_pu_size: usize, is_tx_edge: bool) -> (usize, bool) {
    if tx_size < sub_pu_size { (tx_size, false) }
    else if !is_tx_edge && tx_size == 8 { (4, true) }
    else if !is_tx_edge && tx_size == 16 && sub_pu_size == 16 { (8, true) }
    else { (sub_pu_size, true) }
}

/// The § 7.17.2 decision for one cell, from the records on its two sides.
fn scalar_edge<const PASS: usize>([curr, prev]: [&Record; 2], (r, c): Pair, pass: &PlanePass, geometry: &PassGeometry<'_>, sub_pu: bool, cache: &StrengthCache) -> DeblockEdge {
    let pick = |(x, y): Pair| if PASS == 0 { x } else { y };
    let tile_edge = starts_tile(geometry.tile_starts, pick((c, r)));
    if geometry.disable_loopfilters_across_tiles && tile_edge { return DeblockEdge::NONE; }
    let sub = (pass.plane_sub_x, pass.plane_sub_y);
    let (x, y) = ((c * MI_SIZE) >> sub.0, (r * MI_SIZE) >> sub.1);
    let before = if PASS == 0 { (x - 1, y) } else { (x, y - 1) };
    let units = sub_pu && sub_pu_base(&curr.0, (x, y), sub) != sub_pu_base(&prev.0, before, sub);
    let (block_edge, tx_edge) = (pick((x, y)) == pick(base(&curr.0, sub)), (curr.0.r, curr.0.c) != (prev.0.r, prev.0.c));
    let filter = |(block, largest): &Record| {
        let tx = tx_dim::<PASS>(block.tx);
        if units { sub_pu_filter_dimension(tx, block.sub_pu_size.map_or(tx_dim::<PASS>(*largest), |size| pick(unit(size, sub))), tx_edge) } else { (tx, false) }
    };
    let ((curr_size, on_unit), (prev_size, _)) = (filter(curr), filter(prev));
    let sub_pu_edge = on_unit && !block_edge;
    let strengths = [curr, prev].map(|record| cache.get(record.0.qindex.into()));
    if !((tx_edge || sub_pu_edge) && strengths.iter().any(|&(q_thr, side)| q_thr != 0 && side != 0) && (block_edge || !curr.0.skipped() || sub_pu_edge)) { return DeblockEdge::NONE; }
    let average = |a: i32, b: i32| (if a != 0 && b != 0 { (a + b + 1) >> 1 } else { a.max(b) }) >> if tx_edge { 0 } else { 3 };
    let [(curr_q, curr_side), (prev_q, prev_side)] = strengths;
    let (mut size, reach) = (curr_size.min(prev_size), if pass.plane == 0 { 16 } else { 8 });
    if pick((x, y)) + reach > pick((geometry.width, geometry.height)) { size = size.min(reach); }
    let sb_edge = if PASS == 0 { tile_edge } else { (r * MI_SIZE).is_multiple_of(SB_SIZE) };
    let (neg, pos) = deblock_filter_max_width(size, pass.plane != 0, sb_edge);
    DeblockEdge::new(average(curr_q, prev_q), average(curr_side, prev_side), neg, pos, prev.0.lossless(), curr.0.lossless()).unwrap()
}

/// Random blocks of one size per 128x128 area, each with its own partition, unit, strength and flags.
fn layout(next: &mut impl FnMut(usize) -> usize, (mi_rows, mi_cols): Pair, (sub_x, sub_y): Pair) -> Vec<Record> {
    let tx_of = |w: usize, h: usize| (0..TX_WIDTH.len()).find(|&tx| (TX_WIDTH[tx], TX_HEIGHT[tx]) == (w as i32, h as i32)).unwrap() as u8;
    let mut records = Vec::new();
    for (area_r, area_c) in (0..mi_rows).step_by(32).flat_map(|r| (0..mi_cols).step_by(32).map(move |c| (r, c))) {
        let (block_h, block_w) = (1 << (sub_y + next(6 - sub_y)), 1 << (sub_x + next(6 - sub_x)));
        let (plane_h, plane_w) = ((block_h * MI_SIZE) >> sub_y, (block_w * MI_SIZE) >> sub_x);
        let (tx_h, tx_w) = (plane_h.min(64), plane_w.min(64));
        for (r, c) in (area_r..mi_rows.min(area_r + 32)).step_by(block_h).flat_map(|r| (area_c..mi_cols.min(area_c + 32)).step_by(block_w).map(move |c| (r, c))) {
            let block = DeblockBlock {
                r: r as u16, c: c as u16, n4w: block_w as u8, n4h: block_h as u8, tx: tx_of(tx_w, tx_h),
                flags: DeblockBlock::flags((next(2) != 0).then_some(false), next(4) == 0), qindex: next(256) as u16, prediction: DeblockPredictionUnit::new(r, c),
                sub_pu_size: UNITS[next(8)].map(|(w, h)| {
                    let unit = DeblockSubPuSize::new(w, h);
                    assert_eq!((unit.width(), unit.height()), (w, h));
                    unit
                }),
            };
            if sub_x == 1 { records.push((block, block.tx)); }
            let split = Some(SPLITS[next(8)]).filter(|s| s.iter().all(|&[_, _, w, h]| w * tx_w >= 16 && h * tx_h >= 16)).unwrap_or(SPLITS[0]);
            for (y, x) in (0..plane_h).step_by(tx_h).flat_map(|y| (0..plane_w).step_by(tx_w).map(move |x| (y, x))) {
                for [x, y, w, h] in split.iter().map(|&[left, top, w, h]| [x + left * tx_w / 4, y + top * tx_h / 4, w * tx_w / 4, h * tx_h / 4]) {
                    let (r, c) = (r + ((y / MI_SIZE) << sub_y), c + ((x / MI_SIZE) << sub_x));
                    if r >= mi_rows || c >= mi_cols { continue; }
                    let (n4w, n4h) = ((w / MI_SIZE) << sub_x, (h / MI_SIZE) << sub_y);
                    records.push((DeblockBlock { r: r as u16, c: c as u16, n4w: n4w as u8, n4h: n4h as u8, tx: tx_of(w, h), ..block }, block.tx));
                }
            }
        }
    }
    records
}

fn check_pass<const PASS: usize>(edges: &mut PassEdges, facts: &PlaneFacts, (records, ids): (&[Record], &[usize]), pass: &PlanePass, geometry: &PassGeometry<'_>, sub_pu: bool) -> usize {
    edges.build(crate::test_support::test_backend(), facts, pass, geometry).unwrap();
    let (cache, mut inner) = (StrengthCache::new(pass.quant_delta, pass.df_delta_q, pass.bit_depth), 0);
    for (index, col) in (0..edges.rows).flat_map(|index| (0..edges.cols).map(move |col| (index, col))) {
        let (row, live) = (edges.first_row + index, edges.live[if PASS == 0 { col } else { index }]);
        let got = if PASS == 0 || live { edges.edges[index * edges.stride + col] } else { DeblockEdge::NONE };
        let cell = row * edges.cols + col;
        let want = if PASS == 0 && col == 0 { DeblockEdge::NONE } else {
            let sides = [cell, cell - if PASS == 0 { 1 } else { edges.cols }].map(|cell| &records[ids[cell]]);
            let edge = scalar_edge::<PASS>(sides, (row << pass.plane_sub_y, col << pass.plane_sub_x), pass, geometry, sub_pu, &cache);
            inner += usize::from(!edge.is_none() && core::ptr::eq(sides[0], sides[1]));
            edge
        };
        assert_eq!(got, want, "pass {PASS} cell ({row}, {col})");
        assert!(live || want.is_none());
    }
    inner
}

#[test]
fn painted_sub_pu_edges_match_the_scalar_decision() {
    let mut seed = 0x5eed;
    let mut next = |count: usize| crate::test_support::lcg_next(&mut seed) as usize % count;
    let (mut edges, mut facts, mut inner) = (PassEdges::default(), PlaneFacts::default(), [0; 2]);
    for case in 0..240 {
        let (plane, sub) = [(0, (0, 0)), (1, (1, 1)), (1, (1, 0)), (1, (0, 0))][case % 4];
        let (extent, sub_pu) = ((4 + 2 * next(24), 4 + 2 * next(24)), next(8) != 0);
        let records = layout(&mut next, extent, sub);
        let (rows, cols) = (shr_ceil(extent.0, sub.1), shr_ceil(extent.1, sub.0));
        let mut ids = vec![0; rows * cols];
        for (id, (block, _)) in records.iter().enumerate() {
            let [block_rows, block_cols] = block_cells(block, extent, sub);
            for row in block_rows { ids[row * cols + block_cols.start..row * cols + block_cols.end].fill(id); }
        }
        let blocks: Vec<_> = records.iter().map(|record| record.0).collect();
        facts.reset((rows, cols), splot_recon::PlaneId::Y).unwrap();
        for step in blocks.chunks(1 + next(blocks.len())) { facts.paint_records(step, extent, sub, sub_pu); }
        edges = edges.for_frame();
        let starts = [16, 32];
        let geometry = PassGeometry {
            mi_rows: extent.0, mi_cols: extent.1, tile_starts: starts.get(..next(3)), disable_loopfilters_across_tiles: next(2) == 0,
            width: shr_ceil(extent.1 * MI_SIZE - next(8), sub.0), height: shr_ceil(extent.0 * MI_SIZE - next(8), sub.1),
        };
        let mut pass = PlanePass {
            plane, mi_row_range: (0, 0), pass: 0, plane_sub_x: sub.0, plane_sub_y: sub.1, row_step: 1 << sub.1, df_delta_q: next(5) as i32 - 2,
            quant_delta: next(9) as i32 - 4, bit_depth: [BitDepth::Eight, BitDepth::Ten][next(2)],
        };
        let middle = 2 * next(extent.0 / 2 + 1);
        for range in [(0, middle), (middle, extent.0)] {
            (pass.mi_row_range, pass.pass) = (range, 0);
            inner[0] += check_pass::<0>(&mut edges, &facts, (&records, &ids), &pass, &geometry, sub_pu);
            pass.pass = 1;
            inner[1] += check_pass::<1>(&mut edges, &facts, (&records, &ids), &pass, &geometry, sub_pu);
        }
        let gone = blocks[next(blocks.len())].prediction;
        facts.reset((rows, cols), splot_recon::PlaneId::Y).unwrap();
        for block in blocks.iter().filter(|block| block.prediction != gone) { facts.paint_records(core::slice::from_ref(block), extent, sub, sub_pu); }
        for index in 0..2 {
            (pass.mi_row_range, pass.pass) = ((0, extent.0), index);
            let built = edges.build(crate::test_support::test_backend(), &facts, &pass, &geometry);
            assert!(matches!(built, Err(DeblockError::UncoveredMi { .. })), "pass {index}");
        }
    }
    assert!(inner.iter().all(|&count| count > 0));
}

#[test]
fn mark_sub_pus_fixed_and_odd_widths_match_scalar_oracle() {
    let tx64 = (0..TX_WIDTH.len()).find(|&t| (TX_WIDTH[t], TX_HEIGHT[t]) == (64, 64)).unwrap() as u8;
    let mut facts = PlaneFacts::default();
    for width in [1usize, 2, 3, 4, 5, 7, 8, 9, 15, 16] {
        for &(sw, sh) in &[(4usize, 4usize), (8, 8), (16, 8), (8, 16)] {
            let extent = (width, width);
            facts.reset(extent, splot_recon::PlaneId::Y).unwrap();
            let block = DeblockBlock {
                r: 0, c: 0, n4w: 16, n4h: 16, tx: tx64, flags: DeblockBlock::flags(Some(false), false),
                qindex: 32, prediction: DeblockPredictionUnit::new(0, 0), sub_pu_size: Some(DeblockSubPuSize::new(sw, sh)),
            };
            facts.paint_records(core::slice::from_ref(&block), extent, (0, 0), true);
            let exp_w = sw.ilog2() as u16 - 1;
            let exp_h = sh.ilog2() as u16 - 1;
            for r in 0..width {
                let row = facts.row(r, 0, width).unwrap()[0];
                for (c, &cell) in row.iter().enumerate() {
                    assert_eq!(cell & 0x3f, exp_w | (exp_h << 3), "w={width} sub=({sw},{sh}) ({r},{c})");
                    assert_eq!(cell & SUB_V != 0, c > 0 && (c * MI_SIZE) & (sw - 1) == 0);
                    assert_eq!(cell & SUB_H != 0, r > 0 && (r * MI_SIZE) & (sh - 1) == 0);
                }
            }
        }
    }
}
}
