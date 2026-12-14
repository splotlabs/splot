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

#[expect(clippy::too_many_arguments)]
fn project_whole_temporal_motion_field(
    source: &TemporalMotionField,
    source_order_hint: u32,
    current_order_hint: u32,
    (projection_step, tmvp_unit_size8): (usize, usize),
    (source_ref, side, target_ref): (usize, usize, Option<usize>),
    ref_order_hints: &[Option<u32>],
    trajectories: Option<&mut TrajectoryState>,
    output: &mut ProjectedTemporalMotionField,
) {
    let Some(prepared) = TemporalProjectionSource::new(
        &source.metadata(),
        source.layout(),
        source_order_hint,
        current_order_hint,
        source_ref,
        side,
        target_ref,
        ref_order_hints,
    ) else {
        return;
    };
    let height8 = output.height8;
    let mut band = trajectories.and_then(TrajectoryState::whole_band);
    if let Some(mut rows) = output.bands(height8.max(1)).next() {
        crate::test_support::with_auto_backend!(backend => {
            project_temporal_motion_field(
                backend,
                &mut ChunkLanes::default(),
                &prepared,
                source,
                0..height8,
                (projection_step, tmvp_unit_size8),
                band.as_mut().map(|b| (b, true)),
                &mut rows,
            );
        });
    }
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
    let weight = i64::from(TIP_AVERAGE_WEIGHTS[count]);
    splot_recon::math::round2_signed(i64::from(value) * weight, 16) as i32
}

pub(super) fn reference_prepare_tip_field(
    field: &mut ProjectedTemporalMotionField,
    references: TipReferencePair,
    step: usize,
    unit: usize,
    fill_holes: bool,
) {
    let (width8, height8) = (field.width8, field.height8);
    for (index, cell) in field.cells.iter_mut().enumerate() {
        *cell = if (index / width8).is_multiple_of(step) && (index % width8).is_multiple_of(step) {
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
        let units = |range: usize| {
            (0..range)
                .step_by(unit)
                .map(move |s| (s, (s + unit).min(range)))
        };
        for (by, ey) in units(height8) {
            for (bx, ex) in units(width8) {
                for y8 in (by..ey).step_by(step) {
                    for x8 in (bx..ex).step_by(step) {
                        let idx = y8 * width8 + x8;
                        let src = field.cells[idx];
                        let mut fill = |dst: usize| {
                            if !field.cells[dst].valid {
                                field.cells[dst] = src;
                            }
                        };
                        if y8 >= by + step {
                            fill(idx - step * width8);
                        }
                        if x8 >= bx + step {
                            fill(idx - step);
                        }
                        if y8 + step < ey {
                            fill(idx + step * width8);
                        }
                        if x8 + step < ex {
                            fill(idx + step);
                        }
                    }
                }
            }
        }
        let filled = field.cells.clone();
        for (by, ey) in units(height8) {
            for (bx, ex) in units(width8) {
                for y8 in (by..ey).step_by(step) {
                    for x8 in (bx..ex).step_by(step) {
                        let idx = y8 * width8 + x8;
                        let mut nbrs = vec![idx];
                        if y8 >= by + step {
                            nbrs.push(idx - step * width8);
                        }
                        if x8 >= bx + step {
                            nbrs.push(idx - step);
                        }
                        if y8 + step < ey {
                            nbrs.push(idx + step * width8);
                        }
                        if x8 + step < ex {
                            nbrs.push(idx + step);
                        }
                        let valid: Vec<_> = nbrs
                            .iter()
                            .map(|&i| filled[i])
                            .filter(|c| c.valid)
                            .collect();
                        field.cells[idx] = if valid.is_empty() {
                            ProjectedTemporalMotionCell::default()
                        } else {
                            let sr: i32 = valid.iter().map(|c| c.mv().row).sum();
                            let sc: i32 = valid.iter().map(|c| c.mv().col).sum();
                            ProjectedTemporalMotionCell::new(
                                true,
                                mv(
                                    divide_tip_average(sr, valid.len()),
                                    divide_tip_average(sc, valid.len()),
                                ),
                                filled[idx].ref_offset(),
                            )
                        };
                    }
                }
            }
        }
    }
    if step == 2 {
        let anchors = field.cells.clone();
        for (i, dst) in field.cells.iter_mut().enumerate() {
            let (y, x) = (i / width8, i % width8);
            let (ay, ax) = (y & !1, x & !1);
            let anchor = anchors[ay * width8 + ax];
            if (y, x) == (ay, ax) || !anchor.valid {
                continue;
            }
            let (mut sum, mut count) = (anchor.mv(), 1);
            for dy in (0..=2 * (y - ay)).step_by(2) {
                for dx in (0..=2 * (x - ax)).step_by(2) {
                    let (ny, nx) = (ay + dy, ax + dx);
                    if (dy, dx) == (0, 0)
                        || ny >= height8
                        || nx >= width8
                        || ny / unit != ay / unit
                        || nx / unit != ax / unit
                    {
                        continue;
                    }
                    let nb = anchors[ny * width8 + nx];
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
            *dst = ProjectedTemporalMotionCell::new(
                true,
                mv(avg(sum.row), avg(sum.col)),
                anchor.ref_offset(),
            );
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
    let mut field =
        TemporalMotionField::new_with_metadata(32, 32, true, (128, 128), &[Some(2)]).unwrap();
    field.record_block(TemporalMotionBlock::new(
        3,
        5,
        4,
        4,
        32,
        32,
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
    let mut band = TemporalMotionBand::vacant(layout, &field.metadata());
    band.reset(layout, &field.metadata(), 1).unwrap();
    band.record_blocks(&[TemporalMotionBlock::new(
        15,
        5,
        4,
        4,
        32,
        32,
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
    let mut field = TemporalMotionField::new(4, 4).unwrap();
    field.set_reference_metadata(true, (16, 16), &[Some(0)]);
    field.set_cell(
        0,
        0,
        TemporalMotionCell {
            ref_indices: [0, INVALID_TEMPORAL_REF],
            mvs: [
                CompressedTemporalMv { row: 1, col: 2 },
                CompressedTemporalMv::ZERO,
            ],
        },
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
    let clear = TemporalMotionBlock::new(
        0,
        0,
        2,
        2,
        4,
        4,
        1,
        [None; 2],
        [MotionVector::ZERO; 2],
        [None; 2],
    );
    first.record_blocks(&[]).unwrap();
    assert!(first.record_blocks(&[clear, clear]).is_err());
    drop(rebuilt);
    let addr = first.row(0).unwrap().as_ptr();
    let marked = TemporalMotionBlock::new(
        0,
        0,
        2,
        2,
        4,
        4,
        1,
        [Some(0), None],
        [mv(8, -12), MotionVector::ZERO],
        [None; 2],
    );
    first.record_blocks(&[clear, marked]).unwrap();
    assert_eq!(
        TemporalMotionCell::load(first.row(0).unwrap()[0])
            .mvs
            .map(uncompress_tmvp_mv),
        [mv(8, -12); 2]
    );
    first.record_blocks(&[marked, clear]).unwrap();
    assert_eq!(first.row(0).unwrap().as_ptr(), addr);

    let l40 = MotionFieldLayout::new(40, 8, 16).unwrap();
    let empty_meta = TemporalMotionField::empty().metadata();
    let mut b40 = TemporalMotionBand::vacant(l40, &empty_meta);
    b40.reset(l40, &empty_meta, 0).unwrap();
    b40 = b40.into_shared();
    let a40 = b40.row(0).unwrap().as_ptr();
    for _ in 0..64 {
        let reader = b40.clone();
        assert!(b40.reset(l40, &empty_meta, 0).is_err());
        drop(reader);
        b40.reset(l40, &empty_meta, 0).unwrap();
        assert_eq!(b40.row(0).unwrap().as_ptr(), a40);
    }
    let l16 = MotionFieldLayout::new(16, 16, 16).unwrap();
    let m16 = TemporalMotionField::new_with_metadata(16, 16, true, (64, 64), &[Some(2)])
        .unwrap()
        .metadata();
    let mut b16 = TemporalMotionBand::vacant(l16, &m16);
    b16.reset(l16, &m16, 0).unwrap();
    b16.record_blocks(&[TemporalMotionBlock::new(
        0,
        0,
        16,
        16,
        16,
        16,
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
        let mut f =
            TemporalMotionField::new_with_metadata(2, 2, true, (8, 8), &[Some(1), None, Some(3)])
                .unwrap();
        f.record_block(TemporalMotionBlock::new(
            0,
            0,
            2,
            2,
            2,
            2,
            4,
            block_hints,
            [mv(8, 16), mv(24, 32)],
            [None; 2],
        ));
        assert_eq!(f.cell(0, 0).unwrap().ref_indices, exp);
    }
    for src_list in 0..2 {
        let mut f = TemporalMotionField::new_with_metadata(2, 2, true, (8, 8), &[Some(7)]).unwrap();
        let (mut hints, mut mvs) = ([None; 2], [MotionVector::ZERO; 2]);
        hints[src_list] = Some(7);
        mvs[src_list] = mv(8, -12);
        f.record_block(TemporalMotionBlock::new(
            0, 0, 2, 2, 2, 2, 8, hints, mvs, [None; 2],
        ));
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
        let mut f = TemporalMotionField::new_with_metadata(
            2,
            2,
            true,
            (8, 8),
            &[Some(1), Some(3), Some(5), Some(6)],
        )
        .unwrap();
        f.record_block(TemporalMotionBlock::new(
            0,
            0,
            2,
            2,
            2,
            2,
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
        let swapped = input != exp;
        assert_eq!(
            (
                uncompress_tmvp_mv(c.mvs[0]).row,
                uncompress_tmvp_mv(c.mvs[1]).row
            ),
            if swapped { (24, 8) } else { (8, 24) }
        );
    }
    let f_hints = [Some(1), None, Some(3), Some(1), Some(6), None, Some(9)];
    let raw = [1, 5, 3, 1, 6, 2, 9];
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
            TemporalMotionBlock::new(0, i * 2, 2, 2, 2, mi_cols, 4, [h0, h1], mvs, [None; 2])
        })
        .collect();
    let mk_f = || {
        TemporalMotionField::new_with_metadata(2, mi_cols, true, (mi_cols * 4, 8), &f_hints)
            .unwrap()
    };
    let (mut per, mut carried) = (mk_f(), mk_f());
    for &b in &blocks {
        per.record_block(b);
    }
    carried.record_blocks(&blocks);
    assert_eq!(carried, per);

    let hints = [Some(2), Some(6)];
    let rec = |c, w, mvs| TemporalMotionBlock::new(0, c, w, 2, 4, 11, 4, hints, mvs, [None; 2]);
    let seq = [
        rec(0, 2, [mv(8, -12), MotionVector::ZERO]),
        rec(2, 2, [mv(8, -12), MotionVector::ZERO]),
        rec(4, 2, [MotionVector::ZERO, mv(8, -12)]),
        rec(6, 2, [MotionVector::ZERO, mv(8, -12)]),
        rec(8, 2, [MotionVector::ZERO, mv(8, -12)]),
        rec(10, 1, [MotionVector::ZERO, mv(8, -12)]),
    ];
    let mut merged = Vec::new();
    for b in seq {
        TemporalMotionBlock::push_merged(&mut merged, 0, b);
    }
    assert_eq!(merged.len(), 2);
    let mut kept = vec![rec(0, 2, [mv(8, -12), MotionVector::ZERO])];
    TemporalMotionBlock::push_merged(&mut kept, 1, rec(2, 2, [mv(8, -12), MotionVector::ZERO]));
    TemporalMotionBlock::push_merged(&mut kept, 0, rec(4, 1, [mv(8, -12), MotionVector::ZERO]));
    TemporalMotionBlock::push_merged(&mut kept, 0, rec(5, 2, [mv(8, -12), MotionVector::ZERO]));
    assert_eq!(kept.len(), 3);
    let mk_m = |recs: &[TemporalMotionBlock]| {
        let mut f = TemporalMotionField::new_with_metadata(4, 11, true, (44, 16), &hints).unwrap();
        f.record_blocks(recs);
        f
    };
    assert_eq!(mk_m(&merged), mk_m(&seq));

    let mk_w = || {
        TemporalMotionField::new_with_metadata(11, 13, true, (52, 44), &[Some(1), Some(6)]).unwrap()
    };
    let wb = |r, c, w, h| {
        TemporalMotionBlock::new(
            r,
            c,
            w,
            h,
            11,
            13,
            4,
            [Some(1), Some(6)],
            [mv(8, -16), mv(-24, 40)],
            [None; 2],
        )
    };
    for (r, c, w, h) in [(1, 3, 4, 6), (5, 7, 8, 8), (8, 10, 6, 4), (0, 0, 2, 2)] {
        let (mut whole, mut split) = (mk_w(), mk_w());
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
    let nf = || TemporalMotionField::new_with_metadata(mr, mc, true, (128, 128), &hints).unwrap();
    let lay = MotionFieldLayout::new(mr, mc, 16).unwrap();
    let m32 = nf().metadata();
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
                let blk = if inter {
                    let rmv =
                        |n: &mut dyn FnMut(u32) -> usize| mv(1 + n(255) as i32, -1 - n(255) as i32);
                    let sec = next(2) == 0;
                    TemporalMotionBlock::new(
                        r,
                        c,
                        w,
                        h,
                        mr,
                        mc,
                        4,
                        [hints[0], hints[1].filter(|_| sec)],
                        [rmv(&mut next), rmv(&mut next)],
                        [None; 2],
                    )
                } else {
                    TemporalMotionBlock::new(
                        r,
                        c,
                        w,
                        h,
                        mr,
                        mc,
                        4,
                        [None; 2],
                        [MotionVector::ZERO; 2],
                        [None; 2],
                    )
                };
                (blk, inter || (r | c | w | h) & 1 != 0)
            })
            .collect();
        if seed % 2 == 0 {
            for i in (1..recs.len()).rev() {
                recs.swap(i, next(i as u32 + 1));
            }
        }
        let every: Vec<_> = recs.iter().map(|&(b, _)| b).collect();
        let kept: Vec<_> = recs.iter().filter_map(|&(b, k)| k.then_some(b)).collect();
        assert!(kept.len() < every.len());
        let (mut f1, mut f2) = (nf(), nf());
        f1.record_blocks(&every);
        f2.record_blocks(&kept);
        assert_eq!(f1.contiguous_cells(), f2.contiguous_cells());
        for bi in 0..lay.band_count() {
            let (mut ba, mut bb) = (
                TemporalMotionBand::vacant(lay, &m32),
                TemporalMotionBand::vacant(lay, &m32),
            );
            ba.reset(lay, &m32, bi).unwrap();
            bb.reset(lay, &m32, bi).unwrap();
            ba.record_blocks(&every).unwrap();
            bb.record_blocks(&kept).unwrap();
            assert_eq!(ba.cells.cells(), bb.cells.cells());
        }
    }
}

#[test]
fn spatial_derivation_tip_pairs_and_projection_rules() {
    let mut cand = TrajectoryMotionField::new(2, 2).unwrap();
    cand.set(0, 0, mv(-10, -192));
    let mut dst0 = TrajectoryMotionField::new(2, 2).unwrap();
    dst0.set(0, 0, mv(12, 240));
    let mut dst1 = TrajectoryMotionField::new(2, 2).unwrap();
    dst1.set(0, 0, mv(-8, 100));
    let mut ctx = tip_context(4, vec![Some(0), Some(9), Some(6)], 2, 2);
    ctx.trajectories = Some(TrajectoryState::from_fields(&[cand, dst0, dst1]));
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
    let hints = reference_order_hints(&[0, 1, 2], &st);
    let restricted = restricted_reference_mask(&[0, 1, 2], &st);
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

    let tip_cases: &[(u32, &[Option<u32>], TipReferencePair)] = &[
        (
            10,
            &[Some(6), Some(9), Some(12), Some(15)],
            TipReferencePair {
                past_ref: 1,
                future_ref: 2,
                past_offset: 1,
                future_offset: -2,
                ref_offset: 3,
            },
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
            TipReferencePair {
                past_ref: 1,
                future_ref: 3,
                past_offset: 1,
                future_offset: -2,
                ref_offset: 3,
            },
        ),
        (
            10,
            &[Some(2), Some(6), Some(9)],
            TipReferencePair {
                past_ref: 2,
                future_ref: 1,
                past_offset: 1,
                future_offset: 4,
                ref_offset: 3,
            },
        ),
        (
            1,
            &[Some(0), Some(3), Some(1)],
            TipReferencePair {
                past_ref: 0,
                future_ref: 2,
                past_offset: 1,
                future_offset: 0,
                ref_offset: 1,
            },
        ),
    ];
    for &(cur, rh, exp) in tip_cases {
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

    let mut s_bwd =
        TemporalMotionField::new_with_metadata(4, 4, true, (16, 16), &[Some(1)]).unwrap();
    for (x8, r) in [0, RESTRICTED_TEMPORAL_REF].into_iter().enumerate() {
        s_bwd.set_cell(
            0,
            x8,
            TemporalMotionCell {
                ref_indices: [INVALID_TEMPORAL_REF, r],
                mvs: [CompressedTemporalMv::ZERO, compress_tmvp_mv(mv(16, -8))],
            },
        );
    }
    let mut out = ProjectedTemporalMotionField::new(4, 4).unwrap();
    project_whole_temporal_motion_field(
        &s_bwd,
        1,
        2,
        (1, 8),
        (0, 1, None),
        &[Some(1)],
        None,
        &mut out,
    );
    for x8 in 0..2 {
        assert_eq!(
            out.cell(0, x8),
            Some(ProjectedTemporalMotionCell::new(true, mv(-16, 8), 0))
        );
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
                src.set_cell(
                    8,
                    26,
                    TemporalMotionCell {
                        ref_indices: [INVALID_TEMPORAL_REF, 0],
                        mvs: [CompressedTemporalMv::ZERO, compress_tmvp_mv(mv(10, 232))],
                    },
                );
                let mut o = ProjectedTemporalMotionField::new(18, 56).unwrap();
                project_whole_temporal_motion_field(
                    &src,
                    4,
                    2,
                    (1, 8),
                    (0, 1, None),
                    &[],
                    None,
                    &mut o,
                );
                o
            })
    };
    let o1 = proj_dir(1);
    assert_eq!(
        o1.cell(8, 25),
        Some(ProjectedTemporalMotionCell::new(true, mv(-10, -232), 5))
    );
    assert!(!o1.cell(8, 27).unwrap().valid && o1 == proj_dir(4));

    let mut s_z = TemporalMotionField::new_with_metadata(4, 4, true, (16, 16), &[Some(4)]).unwrap();
    s_z.set_cell(
        0,
        0,
        TemporalMotionCell {
            ref_indices: [0, INVALID_TEMPORAL_REF],
            mvs: [CompressedTemporalMv::ZERO; 2],
        },
    );
    let mut o_z = ProjectedTemporalMotionField::new(4, 4).unwrap();
    project_whole_temporal_motion_field(
        &s_z,
        4,
        2,
        (1, 8),
        (0, 0, None),
        &[Some(4)],
        None,
        &mut o_z,
    );
    assert_eq!(
        o_z.cell(0, 0),
        Some(ProjectedTemporalMotionCell::new(
            true,
            MotionVector::ZERO,
            0
        ))
    );

    let r_hints = reference_order_hints(&[0, 1], &ref_state(&[true, true], &[2, u32::MAX]));
    let mut s_r = TemporalMotionField::new_with_metadata(4, 4, true, (16, 16), &r_hints).unwrap();
    s_r.record_block(TemporalMotionBlock::new(
        0,
        0,
        4,
        4,
        4,
        4,
        8,
        [Some(u32::MAX), None],
        [mv(8, -16), MotionVector::ZERO],
        [None; 2],
    ));
    let mut o_r = ProjectedTemporalMotionField::new(4, 4).unwrap();
    project_whole_temporal_motion_field(
        &s_r,
        8,
        6,
        (1, 8),
        (0, 0, None),
        &[Some(2), Some(8)],
        None,
        &mut o_r,
    );
    for (y8, x8) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
        assert_eq!(
            o_r.cell(y8, x8),
            Some(ProjectedTemporalMotionCell::new(true, mv(8, -16), 0))
        );
    }

    let mk_src = |h| {
        let mut s =
            TemporalMotionField::new_with_metadata(4, 4, true, (16, 16), &[Some(h)]).unwrap();
        s.set_cell(
            0,
            0,
            TemporalMotionCell {
                ref_indices: [0, INVALID_TEMPORAL_REF],
                mvs: [CompressedTemporalMv::ZERO; 2],
            },
        );
        s
    };
    let rh = [Some(6), Some(6), Some(7), Some(4)];
    let repl = |target| {
        let mut tr = TrajectoryState::new((4, 4), 4, 1, 8).unwrap();
        let mut o = ProjectedTemporalMotionField::new(4, 4).unwrap();
        project_whole_temporal_motion_field(
            &mk_src(0),
            4,
            8,
            (1, 8),
            (3, 0, None),
            &rh,
            Some(&mut tr),
            &mut o,
        );
        project_whole_temporal_motion_field(
            &mk_src(6),
            7,
            8,
            (1, 8),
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
    let mut s_rej =
        TemporalMotionField::new_with_metadata(112, 252, true, (1008, 448), &[Some(0)]).unwrap();
    s_rej.record_block(TemporalMotionBlock::new(
        110,
        242,
        2,
        2,
        112,
        252,
        4,
        [Some(0), None],
        [mv(36, -160), MotionVector::ZERO],
        [None; 2],
    ));
    let mut o_rej = ProjectedTemporalMotionField::new(112, 252).unwrap();
    project_whole_temporal_motion_field(
        &s_rej,
        4,
        5,
        (1, 8),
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
    let mut src = TemporalMotionField::new_with_metadata(8, 8, true, (32, 32), &[Some(0)]).unwrap();
    for x8 in 0..src.width8 {
        src.set_cell(
            0,
            x8,
            TemporalMotionCell {
                ref_indices: [0, INVALID_TEMPORAL_REF],
                mvs: [compress_tmvp_mv(mv(0, -64)), CompressedTemporalMv::ZERO],
            },
        );
    }
    let other = TemporalMotionField::new_with_metadata(8, 8, true, (32, 32), &[]).unwrap();
    let mut c2 = TemporalMvContext::from_references(
        (8, 8),
        2,
        proj_cfg((32, 32), 2, 8, false),
        &[0, 1],
        &[true, true],
        &[1, 3],
        &[Some(Arc::new(src)), Some(Arc::new(other))],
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
        assert_eq!(
            g_avg.field.cell(y, x),
            Some(ProjectedTemporalMotionCell::new(true, mv(r, c), o))
        );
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
    t_abs.tip = Some(tip_projection(TipReferencePair {
        past_ref: 0,
        future_ref: 1,
        past_offset: 2,
        future_offset: -2,
        ref_offset: 4,
    }));
    assert_eq!(t_abs.tip_candidate(0, 0, mv(3, -5)), Some([mv(3, -5); 2]));
    t_abs.field = ProjectedTemporalMotionField::default();
    assert_eq!(t_abs.tip_candidate(0, 0, mv(3, -5)), None);

    let t_clamp = TemporalMvContext::with_tip_sample(
        4,
        4,
        TipReferencePair {
            past_ref: 0,
            future_ref: 1,
            past_offset: -1,
            future_offset: 1,
            ref_offset: 1,
        },
        1,
        1,
        mv(16, 32),
    )
    .unwrap();
    assert_eq!(
        t_clamp.tip_candidate(usize::MAX, usize::MAX, MotionVector::ZERO),
        t_clamp.tip_candidate(1, 1, MotionVector::ZERO)
    );

    let mut t_fill = tip_context(10, vec![Some(8), Some(12)], 4, 4);
    t_fill.field.set(0, 0, mv(8, -16), 4, true);
    let r_fill = t_fill.tip_reference_pair().unwrap();
    crate::test_support::with_auto_backend!(b => t_fill.prepare_tip(b, r_fill, 2, 2, false))
        .unwrap();
    assert_eq!(t_fill.tip_references(), Some(r_fill));
    for y8 in 0..2 {
        for x8 in 0..2 {
            assert_eq!(
                t_fill.tip_candidate(y8, x8, mv(1, 2)),
                Some([mv(5, -6), mv(-3, 10)])
            );
        }
    }

    let mut t_sc = tip_context(10, vec![Some(6), Some(15)], 2, 2);
    t_sc.field.set(0, 0, mv(-256, 256), 1, true);
    let r_sc = t_sc.tip_reference_pair().unwrap();
    crate::test_support::with_auto_backend!(b => t_sc.prepare_tip(b, r_sc, 1, 8, false)).unwrap();
    assert_eq!(
        t_sc.field.cell(0, 0),
        Some(ProjectedTemporalMotionCell::new(
            true,
            mv(-REFMVS_LIMIT, REFMVS_LIMIT),
            9
        ))
    );

    let mut t_hf = tip_context(10, vec![Some(8), Some(12)], 2, 32);
    t_hf.field.set(0, 7, mv(8, -16), 4, true);
    let r_hf = t_hf.tip_reference_pair().unwrap();
    crate::test_support::with_auto_backend!(b => t_hf.prepare_tip(b, r_hf, 1, 8, true)).unwrap();
    assert_eq!(
        t_hf.tip_candidate(0, 8, MotionVector::ZERO),
        Some([MotionVector::ZERO; 2])
    );

    let mut t_off = tip_context(10, vec![Some(6), Some(15)], 2, 32);
    t_off.field.set(0, 14, mv(18, -36), 9, true);
    let r_off = t_off.tip_reference_pair().unwrap();
    crate::test_support::with_auto_backend!(b => t_off.prepare_tip(b, r_off, 2, 16, true)).unwrap();
    assert_eq!(
        t_off.field.cell(0, 11),
        Some(ProjectedTemporalMotionCell::new(true, mv(18, -36), 9))
    );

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
        let (step, unit) = units[case % units.len()];
        let fill_holes = case % 3 != 0;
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
            let col = if shape == 2 {
                [2047, -2047][xorshift(&mut state, 2) as usize]
            } else if shape == 3 {
                xorshift(&mut state, 65_535) as i32 - 32_767
            } else {
                xorshift(&mut state, 4095) as i32 - 2047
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
        let refs = TipReferencePair {
            past_ref: 0,
            future_ref: 1,
            past_offset: -1,
            future_offset: 1,
            ref_offset: [
                xorshift(&mut state, 33) as i32 - 1,
                31,
                -31,
                xorshift(&mut state, 80) as i32 - 40,
            ][(case / 11) % 4],
        };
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
    let (fptr, tptr, pptr) = (
        ctx.field.cells.as_ptr(),
        ctx.trajectories.as_ref().unwrap().cells.as_ptr(),
        ctx.trajectories
            .as_ref()
            .unwrap()
            .scratch
            .positions
            .as_ptr(),
    );
    let parked = TemporalProjectionConfig {
        enable_trajectory: false,
        ..cfg
    };
    let st = ref_state(&[false], &[u32::MAX]);
    for c in [parked, parked, cfg] {
        crate::test_support::with_auto_backend!(b => ctx.refresh_from_references(b, (16, 16), 1, c, &[0], &st, &[None])).unwrap();
        assert!(ctx.trajectories.is_some() || ctx.trajectory_scratch.is_some());
    }
    let tr = ctx.trajectories.as_ref().unwrap();
    assert_eq!(
        (
            ctx.field.cells.as_ptr(),
            tr.cells.as_ptr(),
            tr.scratch.positions.as_ptr()
        ),
        (fptr, tptr, pptr)
    );

    let run_tr = |en| {
        let mut s =
            TemporalMotionField::new_with_metadata(8, 8, true, (32, 32), &[Some(1)]).unwrap();
        for x8 in 0..s.width8 {
            s.set_cell(
                1,
                x8,
                TemporalMotionCell {
                    ref_indices: [0, INVALID_TEMPORAL_REF],
                    mvs: [compress_tmvp_mv(mv(12, -40)), CompressedTemporalMv::ZERO],
                },
            );
        }
        let o = TemporalMotionField::new_with_metadata(8, 8, true, (32, 32), &[]).unwrap();
        TemporalMvContext::from_references(
            (8, 8),
            2,
            proj_cfg((32, 32), 1, 8, en),
            &[0, 1],
            &[true, true],
            &[3, 1],
            &[Some(Arc::new(s)), Some(Arc::new(o))],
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

    let mut bc = TemporalMvContext::empty();
    let lay = MotionFieldLayout::new(64, 64, 16).unwrap();
    let mut addrs = Vec::new();
    for it in 0..32 {
        let plan = bc
            .begin_banded_refresh(
                lay,
                1,
                proj_cfg((256, 256), 1, 8, it % 2 == 0),
                &[0],
                &ref_state(&[true], &[0]),
                &[None],
                &[None],
                None,
                false,
                false,
            )
            .unwrap();
        for idx in 0..plan.len() {
            assert!(
                bc.banded.as_ref().unwrap().bands[idx]
                    .published
                    .get()
                    .is_none()
            );
            crate::test_support::with_auto_backend!(b => plan.project(b, &bc, idx, |_, _| None))
                .unwrap();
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
    let gplan = gc
        .begin_banded_refresh(
            l_gate,
            2,
            proj_cfg((64, 256), 1, 8, false),
            &[0, 1],
            &ref_state(&[true, true], &[3, 1]),
            &metas,
            &[Some(l_gate), Some(l_gate)],
            None,
            false,
            false,
        )
        .unwrap();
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
    let f1 = TemporalMotionField::new_with_metadata_in(
        32,
        32,
        true,
        (128, 128),
        &[Some(1)],
        Some(Arc::clone(&pool)),
    )
    .unwrap();
    let p_cross = f1.contiguous_cells().as_ptr();
    std::thread::spawn(move || drop(f1)).join().unwrap();
    let f2 = TemporalMotionField::new_with_metadata_in(
        32,
        32,
        true,
        (128, 128),
        &[Some(2)],
        Some(Arc::clone(&pool)),
    )
    .unwrap();
    assert_eq!(f2.contiguous_cells().as_ptr(), p_cross);
    drop(f2);
    pool.lock().clear();

    let mut fields: Vec<_> = (0..8)
        .map(|_| {
            TemporalMotionField::new_with_metadata_in(
                32,
                32,
                true,
                (128, 128),
                &[Some(1)],
                Some(Arc::clone(&pool)),
            )
            .unwrap()
        })
        .collect();
    let f_addrs: Vec<_> = fields
        .iter()
        .map(|f| f.contiguous_cells().as_ptr())
        .collect();
    for f in &mut fields {
        f.retire_bands();
    }
    for a in f_addrs.into_iter().rev() {
        let recycled = pool.lock().pop().unwrap();
        assert_eq!(recycled.as_ptr(), a);
    }
    drop(fields);
    assert!(pool.lock().is_empty());

    let l32 = MotionFieldLayout::new(32, 32, 16).unwrap();
    let mut rc = TemporalMvContext::empty();
    rc.set_decode_buffers(&buffers);
    let rplan = rc
        .begin_banded_refresh(
            l32,
            1,
            proj_cfg((128, 128), 1, 8, true),
            &[0],
            &ref_state(&[true], &[0]),
            &[None],
            &[None],
            None,
            false,
            false,
        )
        .unwrap();
    crate::test_support::with_auto_backend!(b => rplan.project(b, &rc, 0, |_, _| None)).unwrap();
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
    crate::test_support::with_auto_backend!(b => rplan.project(b, &rc, 1, |_, _| None)).unwrap();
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
    let eplan = ec
        .begin_banded_refresh(
            l32,
            2,
            proj_cfg((128, 128), 1, 8, true),
            &[0, 1],
            &ref_state(&[true, true], &[3, 1]),
            &[Some(e0.metadata()), Some(e1.metadata())],
            &[Some(l32), Some(l32)],
            None,
            false,
            false,
        )
        .unwrap();
    assert!(
        crate::test_support::with_auto_backend!(b => eplan.project(b, &ec, 0, |_, _| None))
            .is_err()
    );
    assert!(
        err_bufs.take_trajectory_fields().is_some()
            && err_bufs.take_trajectory_scratch().positions.capacity() > 0
    );

    let mut nc = TemporalMvContext::empty();
    let nplan = nc
        .begin_banded_refresh(
            l32,
            1,
            proj_cfg((128, 128), 1, 8, false),
            &[0],
            &ref_state(&[true], &[0]),
            &[None],
            &[None],
            None,
            false,
            false,
        )
        .unwrap();
    crate::test_support::with_auto_backend!(b => nplan.project(b, &nc, 0, |_, _| None)).unwrap();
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
    scratch.reset(8, 2).unwrap();
    assert_eq!(
        (scratch.positions.len(), scratch.positions.capacity()),
        (fl, fc)
    );
    scratch.reset(32, 2).unwrap();
    assert_eq!(
        (scratch.positions.len(), scratch.positions.capacity()),
        (fl, fc)
    );
    let mut ob = OwnedTrajectoryBand::new(8, 2, 1, 1, 1, 1, 8, None, &mut scratch).unwrap();
    let bv = ob.as_band();
    assert!(bv.position_slots_len() == 8 && bv.slot(1, 0) >= bv.position_slots_len());
}
