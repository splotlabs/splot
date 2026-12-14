// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::super::warp_sub_mv_at;
use super::tip_field::TIP_AVERAGE_WEIGHTS;
use super::*;
use crate::prediction::inter::MotionFieldHandle;
use splot_parallel::{ThreadCount, WorkerPool};

const fn mv(row: i32, col: i32) -> MotionVector {
    MotionVector { row, col }
}

fn pcell(v: MotionVector, offset: i32) -> ProjectedTemporalMotionCell {
    ProjectedTemporalMotionCell::new(true, v, offset)
}

const fn tip_pair(
    past_ref: i8,
    future_ref: i8,
    past_offset: i32,
    future_offset: i32,
    ref_offset: i32,
) -> TipReferencePair {
    TipReferencePair {
        past_ref,
        future_ref,
        past_offset,
        future_offset,
        ref_offset,
    }
}

const fn proj_cfg(
    frame_size: (usize, usize),
    step: usize,
    unit_size8: usize,
    enable_trajectory: bool,
) -> TemporalProjectionConfig {
    TemporalProjectionConfig {
        frame_size,
        step,
        unit_size8,
        enable_tip: false,
        enable_trajectory,
        reduced: false,
        bru_ref: None,
    }
}

fn tmv_field(mr: usize, mc: usize, hints: &[Option<u32>]) -> TemporalMotionField {
    TemporalMotionField::new_with_metadata(mr, mc, true, (mc * 4, mr * 4), hints).unwrap()
}

fn tmv_block(
    (r, c, w, h): (usize, usize, usize, usize),
    (mr, mc): (usize, usize),
    oh: u32,
    hints: [Option<u32>; 2],
    mvs: [MotionVector; 2],
    warp: [Option<[i32; 6]>; 2],
) -> TemporalMotionBlock {
    TemporalMotionBlock::new(r, c, w, h, mr, mc, oh, hints, mvs, warp)
}

fn set_cell(
    field: &mut TemporalMotionField,
    y: usize,
    x: usize,
    ref_indices: [u8; 2],
    mvs: [CompressedTemporalMv; 2],
) {
    field.set_cell(y, x, TemporalMotionCell { ref_indices, mvs });
}

fn project_field(
    source: &TemporalMotionField,
    (src_oh, cur_oh): (u32, u32),
    (src_ref, side, target_ref): (usize, usize, Option<usize>),
    ref_order_hints: &[Option<u32>],
    trajectories: Option<&mut TrajectoryState>,
    output: &mut ProjectedTemporalMotionField,
) {
    let Some(prepared) = TemporalProjectionSource::new(
        &source.metadata(),
        source.layout(),
        src_oh,
        cur_oh,
        src_ref,
        side,
        target_ref,
        ref_order_hints,
    ) else {
        return;
    };
    let h8 = output.height8;
    let mut band = trajectories.and_then(TrajectoryState::whole_band);
    if let Some(mut rows) = output.bands(h8.max(1)).next() {
        crate::test_support::with_auto_backend!(b => {
            project_temporal_motion_field(
                b, &mut ChunkLanes::default(), &prepared, source, 0..h8, (1, 8),
                band.as_mut().map(|b| (b, true)), &mut rows,
            );
        });
    }
}

fn ready_band(
    layout: MotionFieldLayout,
    meta: &TemporalMotionFieldMetadata,
    idx: usize,
) -> TemporalMotionBand {
    let mut band = TemporalMotionBand::vacant(layout, meta);
    band.reset(layout, meta, idx).unwrap();
    band
}

fn project_empty_band(
    plan: &TemporalBandPlan,
    ctx: &TemporalMvContext,
    idx: usize,
) -> Result<(), crate::DecodeError> {
    crate::test_support::with_auto_backend!(b => plan.project(b, ctx, idx, |_, _| None))
}

fn begin_banded(
    ctx: &mut TemporalMvContext,
    lay: MotionFieldLayout,
    oh: u32,
    traj: bool,
    refs: &[u32],
    state: &splot_core::headers::frame::ReferenceHeaderState,
    (metas, layouts): (
        &[Option<TemporalMotionFieldMetadata>],
        &[Option<MotionFieldLayout>],
    ),
) -> TemporalBandPlan {
    let sz = (lay.width8() * 8, lay.height8() * 8);
    ctx.begin_banded_refresh(
        lay,
        oh,
        proj_cfg(sz, 1, 8, traj),
        refs,
        state,
        metas,
        layouts,
        None,
        false,
        false,
    )
    .unwrap()
}

fn tip_context(
    current_order_hint: u32,
    ref_order_hints: Vec<Option<u32>>,
    mi_rows: usize,
    mi_cols: usize,
) -> TemporalMvContext {
    TemporalMvContext {
        current_order_hint,
        ref_order_hints,
        restricted_refs: 0,
        field: ProjectedTemporalMotionField::new(mi_rows, mi_cols).unwrap(),
        trajectories: None,
        trajectory_scratch: None,
        tip: None,
        banded: None,
        buffers: None,
    }
}

fn ref_state(valid: &[bool], hints: &[u32]) -> splot_core::headers::frame::ReferenceHeaderState {
    let mut state =
        splot_core::headers::frame::ReferenceHeaderState::empty(valid.len().max(hints.len()));
    for i in 0..state.active_len() {
        if valid.get(i).copied().unwrap_or(false) {
            state.slots[i] = splot_core::headers::frame::RefSlotState::Valid(
                splot_core::headers::frame::RefSlotFacts::minimal(
                    0,
                    0,
                    hints.get(i).copied().unwrap_or(0),
                ),
            );
        }
    }
    state
}

fn xorshift(state: &mut u64, bound: u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state % bound
}

fn tile_leaves(
    next: &mut impl FnMut(u32) -> usize,
    leaves: &mut Vec<[usize; 4]>,
    leaf: [usize; 4],
) {
    const SPLITS: [&[usize]; 4] = [&[1, 1], &[1, 1, 1, 1], &[1, 2, 4, 1], &[1, 4, 2, 1]];
    let [row, col, h, w] = leaf;
    let choice = next(11);
    let horizontal = choice & 1 == 0;
    let side = if horizontal { h } else { w };
    let pattern = SPLITS[choice.saturating_sub(3) / 2 % 4];
    let total: usize = pattern.iter().sum();
    if choice < 3 || side < total {
        leaves.push(leaf);
        return;
    }
    let unit = side / total;
    let mut offset = 0;
    for &part in pattern {
        let size = part * unit;
        let child = if horizontal {
            [row + offset, col, size, w]
        } else {
            [row, col + offset, h, size]
        };
        tile_leaves(next, leaves, child);
        offset += size;
    }
}

fn divide_tip_average(value: i32, count: usize) -> i32 {
    splot_recon::math::round2_signed(i64::from(value) * i64::from(TIP_AVERAGE_WEIGHTS[count]), 16)
        as i32
}

fn for_each_tip_cell(
    (h8, w8): (usize, usize),
    unit: usize,
    step: usize,
    mut f: impl FnMut(usize, &[usize]),
) {
    for by in (0..h8).step_by(unit) {
        let ey = (by + unit).min(h8);
        for bx in (0..w8).step_by(unit) {
            let ex = (bx + unit).min(w8);
            for y8 in (by..ey).step_by(step) {
                for x8 in (bx..ex).step_by(step) {
                    let idx = y8 * w8 + x8;
                    let mut nbs = [0usize; 4];
                    let mut n = 0;
                    for (ok, dst) in [
                        (y8 >= by + step, idx.wrapping_sub(step * w8)),
                        (x8 >= bx + step, idx.wrapping_sub(step)),
                        (y8 + step < ey, idx + step * w8),
                        (x8 + step < ex, idx + step),
                    ] {
                        if ok {
                            nbs[n] = dst;
                            n += 1;
                        }
                    }
                    f(idx, &nbs[..n]);
                }
            }
        }
    }
}

pub(super) fn reference_prepare_tip_field(
    field: &mut ProjectedTemporalMotionField,
    references: TipReferencePair,
    step: usize,
    unit: usize,
    fill_holes: bool,
) {
    let (w8, h8) = (field.width8, field.height8);
    for (index, cell) in field.cells.iter_mut().enumerate() {
        *cell = if (index / w8).is_multiple_of(step) && (index % w8).is_multiple_of(step) {
            let projected = cell.valid.then(|| {
                let v = project_tmvp_mv(cell.mv(), references.ref_offset, cell.ref_offset());
                mv(
                    v.row.clamp(-REFMVS_LIMIT, REFMVS_LIMIT),
                    v.col.clamp(-REFMVS_LIMIT, REFMVS_LIMIT),
                )
            });
            ProjectedTemporalMotionCell::new(
                projected.is_some(),
                projected.unwrap_or(MotionVector::ZERO),
                references.ref_offset,
            )
        } else {
            ProjectedTemporalMotionCell::default()
        };
    }
    if fill_holes {
        for_each_tip_cell((h8, w8), unit, step, |idx, nbs| {
            let src = field.cells[idx];
            for &dst in nbs {
                if !field.cells[dst].valid {
                    field.cells[dst] = src;
                }
            }
        });
        let filled = field.cells.clone();
        for_each_tip_cell((h8, w8), unit, step, |idx, nbs| {
            let valid: Vec<_> = core::iter::once(idx)
                .chain(nbs.iter().copied())
                .map(|i| filled[i])
                .filter(|c| c.valid)
                .collect();
            field.cells[idx] = if valid.is_empty() {
                ProjectedTemporalMotionCell::default()
            } else {
                let sr: i32 = valid.iter().map(|c| c.mv().row).sum();
                let sc: i32 = valid.iter().map(|c| c.mv().col).sum();
                pcell(
                    mv(
                        divide_tip_average(sr, valid.len()),
                        divide_tip_average(sc, valid.len()),
                    ),
                    filled[idx].ref_offset(),
                )
            };
        });
    }
    if step == 2 {
        let anchors = field.cells.clone();
        for (i, dst) in field.cells.iter_mut().enumerate() {
            let ((y, x), (ay, ax)) = ((i / w8, i % w8), ((i / w8) & !1, (i % w8) & !1));
            let anchor = anchors[ay * w8 + ax];
            if (y, x) == (ay, ax) || !anchor.valid {
                continue;
            }
            let (mut sum, mut count) = (anchor.mv(), 1);
            for dy in (0..=2 * (y - ay)).step_by(2) {
                for dx in (0..=2 * (x - ax)).step_by(2) {
                    let (ny, nx) = (ay + dy, ax + dx);
                    if (dy, dx) == (0, 0)
                        || ny >= h8
                        || nx >= w8
                        || ny / unit != ay / unit
                        || nx / unit != ax / unit
                    {
                        continue;
                    }
                    let nb = anchors[ny * w8 + nx];
                    if nb.valid {
                        let v = project_tmvp_mv(nb.mv(), anchor.ref_offset(), nb.ref_offset());
                        sum.row += v.row.clamp(-REFMVS_LIMIT, REFMVS_LIMIT);
                        sum.col += v.col.clamp(-REFMVS_LIMIT, REFMVS_LIMIT);
                        count += 1;
                    }
                }
            }
            let weight = (256 + count / 2) / count;
            let avg = |v: i32| splot_recon::math::round2_signed(i64::from(v * weight), 8) as i32;
            *dst = pcell(mv(avg(sum.row), avg(sum.col)), anchor.ref_offset());
        }
    }
}

#[test]
fn layout_allocation_compression_and_warp_storage() {
    assert_eq!(
        (
            size_of::<TemporalMotionBlock>(),
            size_of::<ProjectedTemporalMotionCell>()
        ),
        (104, 8)
    );
    let max_mi = 2 * (((1_usize << 16) + 7) >> 3);
    let (w8, h8, cells) = allocate_temporal_grid(max_mi, max_mi, (), None).unwrap();
    assert_eq!((w8, h8, cells.len()), (8192, 8192, 8192 * 8192));
    assert!(allocate_temporal_grid(1, usize::MAX, 0u8, None).is_none());
    let mut pf = ProjectedTemporalMotionField::default();
    assert!(matches!(
        pf.reset(2, usize::MAX),
        Err(crate::DecodeError::Reconstruction {
            source: splot_recon::ReconError::WorkspaceAllocationFailed {
                plane: splot_recon::PlaneId::Y,
                context: "inter projected temporal motion field"
            }
        })
    ));

    for value in -(1i32 << 17)..=(1 << 17) {
        let abs = value.unsigned_abs();
        let step_log2 = 31u32.saturating_sub(abs.leading_zeros()).saturating_sub(4);
        let mag = ((abs >> step_log2) + (step_log2 << 4)) as i32;
        assert_eq!(
            compress_tmvp_component(value),
            if value < 0 { -mag } else { mag }
        );
    }

    let mvs = [mv(9, -7), mv(-5, 3)];
    let first = [1 << 16, 0, 2 << 16, 0, 1 << 16, -(1 << 16)];
    let second = [1 << 16, 0, -(3 << 16), 0, 1 << 16, 2 << 16];
    for wp in [
        [None, None],
        [Some(first), None],
        [None, Some(second)],
        [Some(first), Some(second)],
    ] {
        let mut walks = TemporalBlockMotion::new(mvs, wp).cell_walks(4, 6, 2);
        for col in [6, 8, 10] {
            let walked = walks.each_mut().map(CellMvWalk::next);
            for list in 0..2 {
                assert_eq!(
                    walked[list],
                    wp[list].map_or(mvs[list], |p| warp_sub_mv_at(p, 4, 6, 8, col))
                );
            }
        }
    }
    let params = [1 << 16, 0, 2 << 16, 3 << 10, 5 << 10, (1 << 16) - (7 << 10)];
    let mut field = tmv_field(32, 32, &[Some(2)]);
    field.record_block(tmv_block(
        (3, 5, 4, 4),
        (32, 32),
        4,
        [Some(2), None],
        [MotionVector::ZERO; 2],
        [Some(params), None],
    ));
    let mut found = Vec::new();
    for y in 0..16 {
        for x in 0..16 {
            let c = field.cell(y, x).unwrap();
            if c.ref_indices[0] == 0 {
                found.push((y, x, c.mvs[0]));
            }
        }
    }
    let expected: Vec<_> = [(1, 2, 3, 5), (1, 3, 3, 7), (2, 2, 5, 5), (2, 3, 5, 7)]
        .map(|(y8, x8, r, c)| (y8, x8, compress_tmvp_mv(warp_sub_mv_at(params, 3, 5, r, c))))
        .to_vec();
    assert_eq!(found, expected);
    assert_ne!(expected[0].2, expected[2].2);

    let layout = MotionFieldLayout::new(32, 32, 16).unwrap();
    let mut band = ready_band(layout, &field.metadata(), 1);
    band.record_blocks(&[tmv_block(
        (15, 5, 4, 4),
        (32, 32),
        4,
        [Some(2), None],
        [MotionVector::ZERO; 2],
        [Some(params), None],
    )])
    .unwrap();
    for (x8, col) in [(2, 5), (3, 7)] {
        assert_eq!(
            TemporalMotionCell::load(band.row(8).unwrap()[x8]).mvs[0],
            compress_tmvp_mv(warp_sub_mv_at(params, 15, 5, 17, col))
        );
    }
}

#[test]
fn bands_recycling_merging_and_slot_resolution() {
    let mut field = tmv_field(4, 4, &[Some(0)]);
    set_cell(
        &mut field,
        0,
        0,
        [0, INVALID_TEMPORAL_REF],
        [
            CompressedTemporalMv { row: 1, col: 2 },
            CompressedTemporalMv::ZERO,
        ],
    );
    let (layout, meta, expected) = (field.layout(), field.metadata(), field.cell(0, 0));
    let bands: Vec<_> = field
        .into_bands()
        .into_iter()
        .map(TemporalMotionBand::into_shared)
        .collect();
    let mut first = bands[0].clone();
    let rebuilt = TemporalMotionField::from_bands(layout, &meta, bands).unwrap();
    assert_eq!(
        (rebuilt.row(0).unwrap().as_ptr(), rebuilt.cell(0, 0)),
        (first.row(0).unwrap().as_ptr(), expected)
    );
    let clear = tmv_block(
        (0, 0, 2, 2),
        (4, 4),
        1,
        [None; 2],
        [MotionVector::ZERO; 2],
        [None; 2],
    );
    let marked = tmv_block(
        (0, 0, 2, 2),
        (4, 4),
        1,
        [Some(0), None],
        [mv(8, -12), MotionVector::ZERO],
        [None; 2],
    );
    first.record_blocks(&[]).unwrap();
    assert!(first.record_blocks(&[clear, clear]).is_err());
    drop(rebuilt);
    let addr = first.row(0).unwrap().as_ptr();
    first.record_blocks(&[clear, marked]).unwrap();
    assert_eq!(
        TemporalMotionCell::load(first.row(0).unwrap()[0])
            .mvs
            .map(uncompress_tmvp_mv),
        [mv(8, -12); 2]
    );
    first.record_blocks(&[marked, clear]).unwrap();
    assert_eq!(first.row(0).unwrap().as_ptr(), addr);

    let (l40, empty_meta) = (
        MotionFieldLayout::new(40, 8, 16).unwrap(),
        TemporalMotionField::empty().metadata(),
    );
    let mut b40 = ready_band(l40, &empty_meta, 0).into_shared();
    let a40 = b40.row(0).unwrap().as_ptr();
    for _ in 0..64 {
        let reader = b40.clone();
        assert!(b40.reset(l40, &empty_meta, 0).is_err());
        drop(reader);
        b40.reset(l40, &empty_meta, 0).unwrap();
        assert_eq!(b40.row(0).unwrap().as_ptr(), a40);
    }

    let (l16, m16) = (
        MotionFieldLayout::new(16, 16, 16).unwrap(),
        tmv_field(16, 16, &[Some(2)]).metadata(),
    );
    let mut b16 = ready_band(l16, &m16, 0);
    b16.record_blocks(&[tmv_block(
        (0, 0, 16, 16),
        (16, 16),
        4,
        [Some(2), None],
        [mv(8, -12), MotionVector::ZERO],
        [None; 2],
    )])
    .unwrap();
    assert!(
        b16.cells
            .cells()
            .iter()
            .all(|&c| c != TemporalMotionCell::STORED_EMPTY)
    );
    b16 = b16.into_shared();
    b16.reset(l16, &m16, 0).unwrap();
    assert!(
        b16.cells.cells().len() == 64
            && b16
                .cells
                .cells()
                .iter()
                .all(|&c| c == TemporalMotionCell::STORED_EMPTY)
    );

    assert_eq!(
        *reference_order_hints(
            &[0, 1, 2, 3],
            &ref_state(&[true, false, true, true], &[8, 9, 12, u32::MAX])
        ),
        [Some(8), None, Some(12), None]
    );
    for (block_hints, exp) in [
        ([Some(3), Some(1)], [2, 0]),
        ([Some(u32::MAX), Some(1)], [0, RESTRICTED_TEMPORAL_REF]),
    ] {
        let mut f = tmv_field(2, 2, &[Some(1), None, Some(3)]);
        f.record_block(tmv_block(
            (0, 0, 2, 2),
            (2, 2),
            4,
            block_hints,
            [mv(8, 16), mv(24, 32)],
            [None; 2],
        ));
        assert_eq!(f.cell(0, 0).unwrap().ref_indices, exp);
    }
    for src_list in 0..2 {
        let mut f = tmv_field(2, 2, &[Some(7)]);
        let (mut hints, mut mvs) = ([None; 2], [MotionVector::ZERO; 2]);
        (hints[src_list], mvs[src_list]) = (Some(7), mv(8, -12));
        f.record_block(tmv_block((0, 0, 2, 2), (2, 2), 8, hints, mvs, [None; 2]));
        let c = f.cell(0, 0).unwrap();
        assert_eq!(
            (c.ref_indices, c.mvs.map(uncompress_tmvp_mv)),
            ([0; 2], [mv(8, -12); 2])
        );
    }
    for (input, exp) in [
        ([Some(1), Some(3)], [Some(3), Some(1)]),
        ([Some(5), Some(6)], [Some(6), Some(5)]),
        ([Some(6), Some(3)], [Some(3), Some(6)]),
        ([Some(3), Some(6)], [Some(3), Some(6)]),
    ] {
        let mut f = tmv_field(2, 2, &[Some(1), Some(3), Some(5), Some(6)]);
        f.record_block(tmv_block(
            (0, 0, 2, 2),
            (2, 2),
            4,
            input,
            [mv(8, 16), mv(24, 32)],
            [None; 2],
        ));
        let c = f.cell(0, 0).unwrap();
        assert_eq!(
            c.ref_indices.map(|i| f.ref_order_hints[usize::from(i)]),
            exp
        );
        assert_eq!(
            (
                uncompress_tmvp_mv(c.mvs[0]).row,
                uncompress_tmvp_mv(c.mvs[1]).row
            ),
            if input != exp { (24, 8) } else { (8, 24) }
        );
    }

    let (f_hints, raw) = (
        [Some(1), None, Some(3), Some(1), Some(6), None, Some(9)],
        [1, 5, 3, 1, 6, 2, 9],
    );
    let lists = || (0..raw.len()).map(Some).chain([None]);
    let (near, far) = (mv(8, -24), mv(4096, 8));
    let mut specs = Vec::new();
    for r0 in lists() {
        for r1 in lists() {
            for mvs in [[near, mv(-40, 16)], [far, near], [near, far]] {
                specs.push((r0.map(|r| raw[r]), r1.map(|r| raw[r]), mvs));
            }
        }
    }
    let mi_cols = specs.len() * 2;
    let blocks: Vec<_> = specs
        .into_iter()
        .enumerate()
        .map(|(i, (h0, h1, mvs))| {
            tmv_block((0, i * 2, 2, 2), (2, mi_cols), 4, [h0, h1], mvs, [None; 2])
        })
        .collect();
    let (mut per, mut carried) = (
        tmv_field(2, mi_cols, &f_hints),
        tmv_field(2, mi_cols, &f_hints),
    );
    for &b in &blocks {
        per.record_block(b);
    }
    carried.record_blocks(&blocks);
    assert_eq!(carried, per);

    let hints = [Some(2), Some(6)];
    let rec = |c, w, mvs| tmv_block((0, c, w, 2), (4, 11), 4, hints, mvs, [None; 2]);
    let (m_a, m_b) = (
        [mv(8, -12), MotionVector::ZERO],
        [MotionVector::ZERO, mv(8, -12)],
    );
    let seq = [
        rec(0, 2, m_a),
        rec(2, 2, m_a),
        rec(4, 2, m_b),
        rec(6, 2, m_b),
        rec(8, 2, m_b),
        rec(10, 1, m_b),
    ];
    let mut merged = Vec::new();
    for b in seq {
        TemporalMotionBlock::push_merged(&mut merged, 0, b);
    }
    assert_eq!(merged.len(), 2);
    let mut kept = vec![rec(0, 2, m_a)];
    for (p, c, w) in [(1, 2, 2), (0, 4, 1), (0, 5, 2)] {
        TemporalMotionBlock::push_merged(&mut kept, p, rec(c, w, m_a));
    }
    assert_eq!(kept.len(), 3);
    let mk_m = |recs: &[TemporalMotionBlock]| {
        let mut f = tmv_field(4, 11, &hints);
        f.record_blocks(recs);
        f
    };
    assert_eq!(mk_m(&merged), mk_m(&seq));

    let wb = |r, c, w, h| {
        tmv_block(
            (r, c, w, h),
            (11, 13),
            4,
            [Some(1), Some(6)],
            [mv(8, -16), mv(-24, 40)],
            [None; 2],
        )
    };
    for (r, c, w, h) in [(1, 3, 4, 6), (5, 7, 8, 8), (8, 10, 6, 4), (0, 0, 2, 2)] {
        let (mut whole, mut split) = (
            tmv_field(11, 13, &[Some(1), Some(6)]),
            tmv_field(11, 13, &[Some(1), Some(6)]),
        );
        whole.record_block(wb(r, c, w, h));
        let subs: Vec<_> = (0..h)
            .step_by(2)
            .flat_map(|y| {
                (0..w)
                    .step_by(2)
                    .map(move |x| wb(r + y, c + x, (w - x).min(2), (h - y).min(2)))
            })
            .collect();
        split.record_blocks(&subs);
        assert_eq!(whole, split);
    }

    let (mr, mc) = (32, 32);
    let (lay, m32) = (
        MotionFieldLayout::new(mr, mc, 16).unwrap(),
        tmv_field(mr, mc, &hints).metadata(),
    );
    for seed in 1..=6u64 {
        let mut st = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let mut next = |b: u32| xorshift(&mut st, u64::from(b)) as usize;
        let mut leaves = Vec::new();
        for sr in (0..mr).step_by(16) {
            for sc in (0..mc).step_by(16) {
                tile_leaves(&mut next, &mut leaves, [sr, sc, 16, 16]);
            }
        }
        let mut recs: Vec<_> = leaves
            .into_iter()
            .map(|[r, c, h, w]| {
                let inter = next(2) == 0;
                let (bh, mvs) = if inter {
                    let rmv =
                        |n: &mut dyn FnMut(u32) -> usize| mv(1 + n(255) as i32, -1 - n(255) as i32);
                    let sec = next(2) == 0;
                    (
                        [hints[0], hints[1].filter(|_| sec)],
                        [rmv(&mut next), rmv(&mut next)],
                    )
                } else {
                    ([None; 2], [MotionVector::ZERO; 2])
                };
                (
                    tmv_block((r, c, w, h), (mr, mc), 4, bh, mvs, [None; 2]),
                    inter || (r | c | w | h) & 1 != 0,
                )
            })
            .collect();
        if seed.is_multiple_of(2) {
            for i in (1..recs.len()).rev() {
                recs.swap(i, next(i as u32 + 1));
            }
        }
        let every: Vec<_> = recs.iter().map(|&(b, _)| b).collect();
        let kept: Vec<_> = recs.iter().filter_map(|&(b, k)| k.then_some(b)).collect();
        assert!(kept.len() < every.len());
        let (mut f1, mut f2) = (tmv_field(mr, mc, &hints), tmv_field(mr, mc, &hints));
        f1.record_blocks(&every);
        f2.record_blocks(&kept);
        assert_eq!(f1.contiguous_cells(), f2.contiguous_cells());
        for bi in 0..lay.band_count() {
            let (mut band_a, mut bb) = (ready_band(lay, &m32, bi), ready_band(lay, &m32, bi));
            band_a.record_blocks(&every).unwrap();
            bb.record_blocks(&kept).unwrap();
            assert_eq!(band_a.cells.cells(), bb.cells.cells());
        }
    }
}

#[test]
fn spatial_derivation_tip_pairs_and_projection_rules() {
    let mk_traj = |v| {
        let mut f = TrajectoryMotionField::new(2, 2).unwrap();
        f.set(0, 0, v);
        f
    };
    let mut ctx = tip_context(4, vec![Some(0), Some(9), Some(6)], 2, 2);
    ctx.trajectories = Some(TrajectoryState::from_fields(&[
        mk_traj(mv(-10, -192)),
        mk_traj(mv(12, 240)),
        mk_traj(mv(-8, 100)),
    ]));
    assert_eq!(
        ctx.derive_spatial_mv(1, 0, mv(-12, -67), 0, 0),
        Some(mv(10, 365))
    );
    assert_eq!(
        ctx.derive_compound_spatial_mvs([1, 2], 0, mv(-12, -67), 0, 0),
        Some([mv(10, 365), mv(-10, 225)])
    );
    assert_eq!(
        tip_context(10, vec![Some(8), Some(6)], 2, 2).derive_spatial_mv(0, 1, mv(8, 12), 0, 0),
        Some(mv(4, 6))
    );

    let st = ref_state(&[true; 3], &[3, u32::MAX, u32::MAX]);
    let (hints, restricted) = (
        reference_order_hints(&[0, 1, 2], &st),
        restricted_reference_mask(&[0, 1, 2], &st),
    );
    assert_eq!(restricted, 0b110);
    assert_eq!(
        OrderHintMvContext::new(4, &hints, restricted).derive_spatial_mv(0, 2, mv(-80, 32)),
        Some(mv(-3, 1))
    );
    assert_eq!(
        derive_mv_from_trajectories(
            mv(MV_LIMIT, -MV_LIMIT),
            mv(MV_LIMIT, -MV_LIMIT),
            mv(-MV_LIMIT, MV_LIMIT)
        ),
        mv(MV_LIMIT, -MV_LIMIT)
    );

    for &(cur, rh, exp) in &[
        (
            10,
            &[Some(6), Some(9), Some(12), Some(15)][..],
            tip_pair(1, 2, 1, -2, 3),
        ),
        (
            8,
            &[
                Some(10),
                Some(7),
                Some(6),
                Some(10),
                Some(5),
                Some(4),
                Some(3),
            ],
            tip_pair(1, 3, 1, -2, 3),
        ),
        (10, &[Some(2), Some(6), Some(9)], tip_pair(2, 1, 1, 4, 3)),
        (1, &[Some(0), Some(3), Some(1)], tip_pair(0, 2, 1, 0, 1)),
    ] {
        assert_eq!(
            tip_context(cur, rh.to_vec(), 4, 4).tip_reference_pair(),
            Some(exp)
        );
    }

    assert_eq!(project_mv(mv(24, -40), 3, 0), MotionVector::ZERO);
    for num in [
        i32::MIN,
        -MAX_FRAME_DISTANCE,
        0,
        MAX_FRAME_DISTANCE,
        i32::MAX,
    ] {
        for den in [i32::MIN, -1, 0, MAX_FRAME_DISTANCE, i32::MAX] {
            let p = project_mv(mv(i32::MIN, i32::MAX), num, den);
            assert!(p.row.abs() <= MV_LIMIT && p.col.abs() <= MV_LIMIT);
        }
    }
    for c in [-REFMVS_LIMIT, -1024, -1, 0, 1, 1024, REFMVS_LIMIT] {
        let v = mv(c, -c);
        for num in -MAX_FRAME_DISTANCE..=MAX_FRAME_DISTANCE {
            for den in 0..=MAX_FRAME_DISTANCE {
                assert_eq!(project_tmvp_mv(v, num, den), project_mv(v, num, den));
            }
        }
    }
    let wide = mv(REFMVS_LIMIT + 1, -(REFMVS_LIMIT + 1));
    assert_eq!(project_tmvp_mv(wide, 31, 1), project_mv(wide, 31, 1));

    let mut s_bwd = tmv_field(4, 4, &[Some(1)]);
    for (x8, r) in [0, RESTRICTED_TEMPORAL_REF].into_iter().enumerate() {
        set_cell(
            &mut s_bwd,
            0,
            x8,
            [INVALID_TEMPORAL_REF, r],
            [CompressedTemporalMv::ZERO, compress_tmvp_mv(mv(16, -8))],
        );
    }
    let mut out = ProjectedTemporalMotionField::new(4, 4).unwrap();
    project_field(&s_bwd, (1, 2), (0, 1, None), &[Some(1)], None, &mut out);
    for x8 in 0..2 {
        assert_eq!(out.cell(0, x8), Some(pcell(mv(-16, 8), 0)));
    }

    let proj_dir = |threads| {
        WorkerPool::new(ThreadCount::from(threads))
            .unwrap()
            .install(|| {
                let mut src = TemporalMotionField::new_with_metadata(
                    18,
                    56,
                    true,
                    (56 * 8, 18 * 8),
                    &[Some(9)],
                )
                .unwrap();
                set_cell(
                    &mut src,
                    8,
                    26,
                    [INVALID_TEMPORAL_REF, 0],
                    [CompressedTemporalMv::ZERO, compress_tmvp_mv(mv(10, 232))],
                );
                let mut o = ProjectedTemporalMotionField::new(18, 56).unwrap();
                project_field(&src, (4, 2), (0, 1, None), &[], None, &mut o);
                o
            })
    };
    let o1 = proj_dir(1);
    assert_eq!(o1.cell(8, 25), Some(pcell(mv(-10, -232), 5)));
    assert!(!o1.cell(8, 27).unwrap().valid && o1 == proj_dir(4));

    let mk_zero_src = |h| {
        let mut s = tmv_field(4, 4, &[Some(h)]);
        set_cell(
            &mut s,
            0,
            0,
            [0, INVALID_TEMPORAL_REF],
            [CompressedTemporalMv::ZERO; 2],
        );
        s
    };
    let mut o_z = ProjectedTemporalMotionField::new(4, 4).unwrap();
    project_field(
        &mk_zero_src(4),
        (4, 2),
        (0, 0, None),
        &[Some(4)],
        None,
        &mut o_z,
    );
    assert_eq!(o_z.cell(0, 0), Some(pcell(MotionVector::ZERO, 0)));

    let r_hints = reference_order_hints(&[0, 1], &ref_state(&[true, true], &[2, u32::MAX]));
    let mut s_r = tmv_field(4, 4, &r_hints);
    s_r.record_block(tmv_block(
        (0, 0, 4, 4),
        (4, 4),
        8,
        [Some(u32::MAX), None],
        [mv(8, -16), MotionVector::ZERO],
        [None; 2],
    ));
    let mut o_r = ProjectedTemporalMotionField::new(4, 4).unwrap();
    project_field(
        &s_r,
        (8, 6),
        (0, 0, None),
        &[Some(2), Some(8)],
        None,
        &mut o_r,
    );
    for (y8, x8) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
        assert_eq!(o_r.cell(y8, x8), Some(pcell(mv(8, -16), 0)));
    }

    let rh = [Some(6), Some(6), Some(7), Some(4)];
    let repl = |target| {
        let mut tr = TrajectoryState::new((4, 4), 4, 1, 8).unwrap();
        let mut o = ProjectedTemporalMotionField::new(4, 4).unwrap();
        project_field(
            &mk_zero_src(0),
            (4, 8),
            (3, 0, None),
            &rh,
            Some(&mut tr),
            &mut o,
        );
        project_field(
            &mk_zero_src(6),
            (7, 8),
            (2, 0, target),
            &rh,
            Some(&mut tr),
            &mut o,
        );
        (
            o.cell(0, 0).unwrap().ref_offset(),
            tr.trajectory_cell(2, 0, 0),
        )
    };
    assert_eq!(
        (repl(Some(1)), repl(Some(0))),
        ((4, None), (1, Some(MotionVector::ZERO)))
    );

    let mut tr = TrajectoryState::new((112, 252), 6, 1, 8).unwrap();
    tr.whole_band()
        .unwrap()
        .observe_projection(0, Some(1), 54, 125, mv(64, -256), 1, 2, false);
    let mut s_rej = tmv_field(112, 252, &[Some(0)]);
    s_rej.record_block(tmv_block(
        (110, 242, 2, 2),
        (112, 252),
        4,
        [Some(0), None],
        [mv(36, -160), MotionVector::ZERO],
        [None; 2],
    ));
    let mut o_rej = ProjectedTemporalMotionField::new(112, 252).unwrap();
    project_field(
        &s_rej,
        (4, 5),
        (1, 1, None),
        &[Some(6), Some(4), None, None, None, Some(0)],
        Some(&mut tr),
        &mut o_rej,
    );
    assert_eq!(tr.into_fields()[5].cell(54, 123), Some(mv(68, -288)));
    assert!(o_rej.cells.iter().all(|c| !c.valid));
}

#[test]
fn sampling_gaps_unit_bounds_and_tip_edge_cases() {
    let mut src = tmv_field(8, 8, &[Some(0)]);
    for x8 in 0..src.width8 {
        set_cell(
            &mut src,
            0,
            x8,
            [0, INVALID_TEMPORAL_REF],
            [compress_tmvp_mv(mv(0, -64)), CompressedTemporalMv::ZERO],
        );
    }
    let mut c2 = TemporalMvContext::from_references(
        (8, 8),
        2,
        proj_cfg((32, 32), 2, 8, false),
        &[0, 1],
        &[true, true],
        &[1, 3],
        &[Some(Arc::new(src)), Some(Arc::new(tmv_field(8, 8, &[])))],
    )
    .unwrap();
    assert!(c2.field.cell(0, 0).unwrap().valid && !c2.field.cell(0, 1).unwrap().valid);
    c2.fill_sampling_gaps(2, 16);
    assert_eq!(
        (c2.field.cell(0, 1), c2.field.cell(0, 3)),
        (c2.field.cell(0, 0), c2.field.cell(0, 2))
    );

    let mut g_iso = tip_context(2, vec![Some(0)], 2, 36);
    g_iso.field.set(0, 14, mv(8, 16), 2, true);
    g_iso.field.set(0, 16, mv(24, 80), 4, true);
    g_iso.fill_sampling_gaps(2, 16);
    assert_eq!(
        (g_iso.field.cell(0, 15), g_iso.field.cell(0, 17)),
        (g_iso.field.cell(0, 14), g_iso.field.cell(0, 16))
    );

    let mut g_avg = tip_context(2, vec![Some(0)], 6, 10);
    for (y, x, r, c, o) in [
        (0, 0, 32, -6, 4),
        (0, 2, 9, 11, 2),
        (2, 0, -33, 23, 8),
        (2, 2, 12, -18, 4),
        (0, 4, -2048, 2047, 0),
    ] {
        g_avg.field.set(y, x, mv(r, c), o, true);
    }
    g_avg.fill_sampling_gaps(2, 8);
    for (y, x, r, c, o) in [
        (0, 1, 25, 8, 4),
        (1, 0, 8, 3, 4),
        (1, 1, 11, 3, 4),
        (0, 3, 5, 6, 2),
        (1, 3, 5, 1, 2),
        (1, 4, -2048, 2047, 0),
    ] {
        assert_eq!(g_avg.field.cell(y, x), Some(pcell(mv(r, c), o)));
    }
    assert!(!g_avg.field.cell(2, 4).unwrap().valid);

    for &(y, x, sy, sx, step, unit, exp) in &[
        (52, 107, 47, 107, 2, 16, false),
        (47, 107, 47, 107, 2, 16, true),
        (52, 107, 47, 107, 1, 8, false),
        (47, 107, 47, 107, 1, 8, true),
        (47, 100, 47, 107, 1, 8, true),
        (47, 99, 47, 107, 1, 8, false),
        (47, 115, 47, 107, 1, 8, true),
        (47, 116, 47, 107, 1, 8, false),
    ] {
        assert_eq!(tmvp_position_is_near(y, x, sy, sx, step, unit), exp);
    }

    let mut t_abs = tip_context(4, vec![Some(2), Some(6)], 2, 2);
    t_abs.tip = Some(tip_projection(tip_pair(0, 1, 2, -2, 4)));
    assert_eq!(t_abs.tip_candidate(0, 0, mv(3, -5)), Some([mv(3, -5); 2]));
    t_abs.field = ProjectedTemporalMotionField::default();
    assert_eq!(t_abs.tip_candidate(0, 0, mv(3, -5)), None);

    let t_clamp =
        TemporalMvContext::with_tip_sample(4, 4, tip_pair(0, 1, -1, 1, 1), 1, 1, mv(16, 32))
            .unwrap();
    assert_eq!(
        t_clamp.tip_candidate(usize::MAX, usize::MAX, MotionVector::ZERO),
        t_clamp.tip_candidate(1, 1, MotionVector::ZERO)
    );

    let prep = |rh: [u32; 2], (mr, mc), (y, x, v, off), (step, unit, holes)| {
        let mut t = tip_context(10, vec![Some(rh[0]), Some(rh[1])], mr, mc);
        t.field.set(y, x, v, off, true);
        let r = t.tip_reference_pair().unwrap();
        crate::test_support::with_auto_backend!(b => t.prepare_tip(b, r, step, unit, holes))
            .unwrap();
        (t, r)
    };
    let (t_fill, r_fill) = prep([8, 12], (4, 4), (0, 0, mv(8, -16), 4), (2, 2, false));
    assert_eq!(t_fill.tip_references(), Some(r_fill));
    for y8 in 0..2 {
        for x8 in 0..2 {
            assert_eq!(
                t_fill.tip_candidate(y8, x8, mv(1, 2)),
                Some([mv(5, -6), mv(-3, 10)])
            );
        }
    }
    let (t_sc, _) = prep([6, 15], (2, 2), (0, 0, mv(-256, 256), 1), (1, 8, false));
    assert_eq!(
        t_sc.field.cell(0, 0),
        Some(pcell(mv(-REFMVS_LIMIT, REFMVS_LIMIT), 9))
    );
    let (t_hf, _) = prep([8, 12], (2, 32), (0, 7, mv(8, -16), 4), (1, 8, true));
    assert_eq!(
        t_hf.tip_candidate(0, 8, MotionVector::ZERO),
        Some([MotionVector::ZERO; 2])
    );
    let (t_off, _) = prep([6, 15], (2, 32), (0, 14, mv(18, -36), 9), (2, 16, true));
    assert_eq!(t_off.field.cell(0, 11), Some(pcell(mv(18, -36), 9)));

    let mut t_rst = tip_context(10, vec![Some(6), Some(15)], 4, 8);
    for y8 in 0..2 {
        for x8 in 0..4 {
            t_rst.field.set(y8, x8, mv(18, -36), 9, true);
        }
    }
    let r_rst = t_rst.tip_reference_pair().unwrap();
    crate::test_support::with_auto_backend!(b => t_rst.prepare_tip(b, r_rst, 1, 8, true)).unwrap();
    t_rst.field.reset(4, 8).unwrap();
    crate::test_support::with_auto_backend!(b => t_rst.prepare_tip(b, r_rst, 2, 16, true)).unwrap();
    assert!(
        t_rst
            .field
            .cells
            .iter()
            .all(|&c| c == ProjectedTemporalMotionCell::default())
    );
}

#[test]
fn tip_preparation_matches_reference_across_wide_and_narrow_cases() {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let units = [
        (1, 8),
        (1, 2),
        (1, 4),
        (1, 16),
        (1, 12),
        (1, 1),
        (2, 8),
        (2, 16),
        (2, 2),
        (2, 4),
    ];
    for case in 0..1200 {
        let ((step, unit), fill_holes) = (units[case % units.len()], !case.is_multiple_of(3));
        let density = [0, 100, 50, 90, 97][(case / 5) % 5];
        let (h8, w8) = (
            1 + xorshift(&mut state, 40) as usize,
            1 + xorshift(&mut state, 40) as usize,
        );
        let mut field = ProjectedTemporalMotionField::new(h8 * 2, w8 * 2).unwrap();
        let shape = (case / 25) % 5;
        for cell in &mut field.cells {
            let row = match shape {
                0 => xorshift(&mut state, 4095) as i32 - 2047,
                1 => xorshift(&mut state, 4097) as i32 - 2048,
                2 => [2047, -2047][xorshift(&mut state, 2) as usize],
                3 => xorshift(&mut state, 5000) as i32 - 2500,
                _ => xorshift(&mut state, 65_535) as i32 - 32_767,
            };
            let col = match shape {
                2 => [2047, -2047][xorshift(&mut state, 2) as usize],
                3 => xorshift(&mut state, 65_535) as i32 - 32_767,
                _ => xorshift(&mut state, 4095) as i32 - 2047,
            };
            let offset = if (case / 7).is_multiple_of(2) {
                xorshift(&mut state, 40) as i32 - 4
            } else {
                [1, 31][xorshift(&mut state, 2) as usize]
            };
            *cell = ProjectedTemporalMotionCell::new(
                xorshift(&mut state, 100) < density,
                mv(row, col),
                offset,
            );
        }
        let ref_offset = [
            xorshift(&mut state, 33) as i32 - 1,
            31,
            -31,
            xorshift(&mut state, 80) as i32 - 40,
        ][(case / 11) % 4];
        let refs = tip_pair(0, 1, -1, 1, ref_offset);
        let mut expected = field.clone();
        reference_prepare_tip_field(&mut expected, refs, step, unit, fill_holes);
        crate::test_support::with_auto_backend!(b => prepare_tip_field(b, &mut field, refs, step, unit, fill_holes)).unwrap();
        assert_eq!(
            field, expected,
            "case {case}: step {step} unit {unit} holes {fill_holes}"
        );
    }
}

#[test]
fn refresh_banded_projection_and_pool_recycling() {
    let cfg = proj_cfg((64, 64), 1, 8, true);
    let mut ctx =
        TemporalMvContext::from_references((16, 16), 0, cfg, &[0], &[false], &[u32::MAX], &[None])
            .unwrap();
    let ptrs = |c: &TemporalMvContext| {
        let tr = c.trajectories.as_ref().unwrap();
        (
            c.field.cells.as_ptr(),
            tr.cells.as_ptr(),
            tr.scratch.positions.as_ptr(),
        )
    };
    let orig_ptrs = ptrs(&ctx);
    let (parked, st) = (
        TemporalProjectionConfig {
            enable_trajectory: false,
            ..cfg
        },
        ref_state(&[false], &[u32::MAX]),
    );
    for c in [parked, parked, cfg] {
        crate::test_support::with_auto_backend!(b => ctx.refresh_from_references(b, (16, 16), 1, c, &[0], &st, &[None])).unwrap();
        assert!(ctx.trajectories.is_some() || ctx.trajectory_scratch.is_some());
    }
    assert_eq!(ptrs(&ctx), orig_ptrs);

    let run_tr = |en| {
        let mut s = tmv_field(8, 8, &[Some(1)]);
        for x8 in 0..s.width8 {
            set_cell(
                &mut s,
                1,
                x8,
                [0, INVALID_TEMPORAL_REF],
                [compress_tmvp_mv(mv(12, -40)), CompressedTemporalMv::ZERO],
            );
        }
        TemporalMvContext::from_references(
            (8, 8),
            2,
            proj_cfg((32, 32), 1, 8, en),
            &[0, 1],
            &[true, true],
            &[3, 1],
            &[Some(Arc::new(s)), Some(Arc::new(tmv_field(8, 8, &[])))],
        )
        .unwrap()
    };
    let (traced, untraced) = (run_tr(true), run_tr(false));
    assert!(
        (0..2)
            .any(|r| (0..4)
                .any(|y| (0..4).any(|x| traced.view().trajectory_cell(r, y, x).is_some())))
    );
    assert!(untraced.trajectories.is_none() && traced.field == untraced.field);

    let (mut p0, mut p1) = (TemporalMotionField::empty(), TemporalMotionField::empty());
    p0.set_reference_metadata(true, (0, 0), &[Some(12)]);
    p1.set_reference_metadata(true, (0, 0), &[Some(8)]);
    let mut bad = TemporalMvContext::empty();
    let bad_st = ref_state(&[true, true], &[8, 12]);
    let err = crate::test_support::with_auto_backend!(b => bad.refresh_from_references(b, (0, 0), 10, proj_cfg((0, 0), 1, 8, false), &[0, 1], &bad_st, &[Some(Arc::new(p0)), Some(Arc::new(p1))])).unwrap_err();
    assert!(matches!(
        err,
        crate::DecodeError::HeaderState {
            source: crate::DecodeHeaderStateError::InvalidInterTemporalMotionState
        }
    ));
    assert!(crate::DecodeDiagnosticReport::from_decode_error(&err).is_none());

    let (mut bc, lay, s_true0) = (
        TemporalMvContext::empty(),
        MotionFieldLayout::new(64, 64, 16).unwrap(),
        ref_state(&[true], &[0]),
    );
    let mut addrs = Vec::new();
    for it in 0..32usize {
        let plan = begin_banded(
            &mut bc,
            lay,
            1,
            it.is_multiple_of(2),
            &[0],
            &s_true0,
            (&[None], &[None]),
        );
        for idx in 0..plan.len() {
            assert!(
                bc.banded.as_ref().unwrap().bands[idx]
                    .published
                    .get()
                    .is_none()
            );
            project_empty_band(&plan, &bc, idx).unwrap();
            let res = bc.banded.as_ref().unwrap().bands[idx]
                .published
                .get()
                .unwrap()
                .as_ref()
                .unwrap();
            assert!(res.field.iter().all(|c| !c.valid));
            assert_eq!(
                bc.acquire_band_trajectories(idx)
                    .view()
                    .trajectory_cell(0, res.row_base8, 0),
                None
            );
            if it == 0 {
                addrs.push(res.field.as_ptr());
            } else {
                assert_eq!(res.field.as_ptr(), addrs[idx]);
            }
        }
    }

    let l_gate = MotionFieldLayout::new(64, 16, 16).unwrap();
    let s0 = TemporalMotionField::metadata_only(l_gate, true, (64, 256), &[Some(1)]);
    let s1 = TemporalMotionField::metadata_only(l_gate, true, (64, 256), &[Some(3)]);
    let metas = [Some(s0.metadata()), Some(s1.metadata())];
    let mut gc = TemporalMvContext::empty();
    let gplan = begin_banded(
        &mut gc,
        l_gate,
        2,
        false,
        &[0, 1],
        &ref_state(&[true, true], &[3, 1]),
        (&metas, &[Some(l_gate), Some(l_gate)]),
    );
    let handles = [s0, s1].map(|f| {
        let h = MotionFieldHandle::pending_with_layout(l_gate);
        h.begin_bands(&f.metadata()).unwrap();
        Some(h)
    });
    let reads: Vec<_> = gplan.requirements(1).collect();
    assert!(!reads.is_empty() && reads.iter().all(|&(_, r)| r == 1));
    for nb in [0, 2, 3] {
        for h in handles.iter().flatten() {
            h.publish_builder_band(nb);
        }
    }
    assert!(!gplan.sources_settled(1, &handles));
    let (last, rest) = reads.split_last().unwrap();
    for &(slot, r) in rest {
        handles[slot].as_ref().unwrap().publish_builder_band(r);
    }
    assert!(!gplan.sources_settled(1, &handles));
    handles[last.0]
        .as_ref()
        .unwrap()
        .publish_builder_band(last.1);
    assert!(gplan.sources_settled(1, &handles));

    let buffers = crate::support::decode_buffers::DecodeBuffers::new();
    let pool = Arc::clone(buffers.temporal_cells());
    let mk_pooled = |h| {
        TemporalMotionField::new_with_metadata_in(
            32,
            32,
            true,
            (128, 128),
            &[Some(h)],
            Some(Arc::clone(&pool)),
        )
        .unwrap()
    };
    let f1 = mk_pooled(1);
    let p_cross = f1.contiguous_cells().as_ptr();
    std::thread::spawn(move || drop(f1)).join().unwrap();
    let f2 = mk_pooled(2);
    assert_eq!(f2.contiguous_cells().as_ptr(), p_cross);
    drop(f2);
    pool.lock().clear();

    let mut fields: Vec<_> = (0..8).map(|_| mk_pooled(1)).collect();
    let f_addrs: Vec<_> = fields
        .iter()
        .map(|f| f.contiguous_cells().as_ptr())
        .collect();
    for f in &mut fields {
        f.retire_bands();
    }
    for a in f_addrs.into_iter().rev() {
        let popped = pool.lock().pop().unwrap();
        assert_eq!(popped.as_ptr(), a);
    }
    drop(fields);
    assert!(pool.lock().is_empty());

    let l32 = MotionFieldLayout::new(32, 32, 16).unwrap();
    let mut rc = TemporalMvContext::empty();
    rc.set_decode_buffers(&buffers);
    let rplan = begin_banded(&mut rc, l32, 1, true, &[0], &s_true0, (&[None], &[None]));
    project_empty_band(&rplan, &rc, 0).unwrap();
    let g = rc.acquire_band_trajectories(0);
    assert!(g.view().band_trajectories().is_some());
    g.retain();
    let g = rc.acquire_band_trajectories(0);
    let tfields_ptr = g.view().band_trajectories().unwrap().cells_ptr();
    drop(g);
    assert!(
        rc.acquire_band_trajectories(0)
            .view()
            .band_trajectories()
            .is_none()
    );
    project_empty_band(&rplan, &rc, 1).unwrap();
    assert_eq!(
        rc.acquire_band_trajectories(1)
            .view()
            .band_trajectories()
            .unwrap()
            .cells_ptr(),
        tfields_ptr
    );

    let err_bufs = crate::support::decode_buffers::DecodeBuffers::new();
    let mut ec = TemporalMvContext::empty();
    ec.set_decode_buffers(&err_bufs);
    let e0 = TemporalMotionField::metadata_only(l32, true, (128, 128), &[Some(1)]);
    let e1 = TemporalMotionField::metadata_only(l32, true, (128, 128), &[Some(3)]);
    let eplan = begin_banded(
        &mut ec,
        l32,
        2,
        true,
        &[0, 1],
        &ref_state(&[true, true], &[3, 1]),
        (
            &[Some(e0.metadata()), Some(e1.metadata())],
            &[Some(l32), Some(l32)],
        ),
    );
    assert!(project_empty_band(&eplan, &ec, 0).is_err());
    assert!(
        err_bufs.take_trajectory_fields().is_some()
            && err_bufs.take_trajectory_scratch().positions.capacity() > 0
    );

    let mut nc = TemporalMvContext::empty();
    let nplan = begin_banded(&mut nc, l32, 1, false, &[0], &s_true0, (&[None], &[None]));
    project_empty_band(&nplan, &nc, 0).unwrap();
    let ng = nc.acquire_band_trajectories(0);
    assert!(
        matches!(ng.view().trajectories, TrajectoryView::None)
            && ng.view().band_trajectories().is_none()
            && ng.view().trajectory_cell(0, 0, 0).is_none()
    );

    let mut scratch = OwnedTrajectoryScratch::default();
    scratch.reset(32, 2).unwrap();
    let (fl, fc) = (scratch.positions.len(), scratch.positions.capacity());
    assert_eq!(fl, 64);
    for len in [8, 32] {
        scratch.reset(len, 2).unwrap();
        assert_eq!(
            (scratch.positions.len(), scratch.positions.capacity()),
            (fl, fc)
        );
    }
    let mut ob = OwnedTrajectoryBand::new(8, 2, 1, 1, 1, 1, 8, None, &mut scratch).unwrap();
    let bv = ob.as_band();
    assert!(bv.position_slots_len() == 8 && bv.slot(1, 0) >= bv.position_slots_len());
}
